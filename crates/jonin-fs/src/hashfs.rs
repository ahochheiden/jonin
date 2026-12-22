use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, PoisonError, RwLock};

use hashbrown::HashMap;
use jonin_graph::{canonicalize_path, Graph, NodeId, PathStyle};
use jonin_state::{file_fingerprint, BuildDb, CachedFileState, DbPathId};
use rayon::prelude::*;

use crate::stat::{digest_path, stat_batch, stat_path};
use crate::watchman::{
    join_root_rel, normalize_root_path, paths_equal, query_watchman_roots, WatchmanDelta,
    WatchmanError, WatchmanMode,
};
use crate::{Digest, FileState, FsView};

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SyncReport {
    pub used_watchman_delta: bool,
    pub watchman_root: Option<String>,
    pub pre_build_clock: Option<String>,
    pub watchman_clocks: Vec<(String, String)>,
    pub stat_count: usize,
    pub watchman_changed_count: usize,
    pub state_changed_count: usize,
    pub invalidated_db_paths: Vec<DbPathId>,
}

/// Restricts `HashFs::sync_scoped` to the nodes and discovered deps needed for a target subgraph.
pub struct SyncScope<'a> {
    pub wanted_nodes: &'a [NodeId],
    pub wanted_db_paths: &'a [DbPathId],
}

const UNKNOWN_NODE: u32 = u32::MAX;
const NOT_A_NODE: u32 = u32::MAX - 1;
const NOT_IN_DB: DbPathId = NOT_A_NODE;

fn cached_node_state(
    node_db_paths: &[DbPathId],
    db: &BuildDb,
    node: NodeId,
    path: &str,
) -> Option<CachedFileState> {
    match node_db_paths.get(node.0 as usize) {
        Some(&NOT_IN_DB) => None,
        Some(&id) if id < NOT_IN_DB => db.get_file_state_by_id(id),
        _ => db.get_file_state(path),
    }
}

fn node_under_base(graph: &Graph, base_prefix: &str, path: &str) -> Option<NodeId> {
    let style = graph.path_style;
    if !is_absolute_canonical(path, style) {
        return None;
    }
    let abs = normalize_abs_str(path, style);
    graph.find_node(strip_root_prefix(&abs, base_prefix, style)?)
}

fn linked_node(db_path_nodes: &[u32], graph: &Graph, id: DbPathId, path: &str) -> Option<NodeId> {
    match db_path_nodes.get(id as usize) {
        Some(&NOT_A_NODE) => None,
        Some(&node) if node < NOT_A_NODE => Some(NodeId(node)),
        _ => graph.find_node(path),
    }
}

#[derive(Debug)]
pub struct ExtraStates {
    base_dir: PathBuf,
    use_digests: bool,
    states: RwLock<HashMap<String, (FileState, u64)>>,
}

impl ExtraStates {
    pub fn get(&self, path: &str) -> Option<(FileState, u64)> {
        self.states
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(path)
            .copied()
    }

    pub fn get_or_stat(&self, path: &str) -> io::Result<(FileState, u64)> {
        if let Some(entry) = self.get(path) {
            return Ok(entry);
        }
        let full = resolve_path(&self.base_dir, path);
        let mut st = stat_path(&full)?;
        if self.use_digests && st.exists {
            st.digest = digest_path(&full)?;
        }
        let entry = (st, file_fingerprint(path, to_cached(st)));
        Ok(*self
            .states
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .entry(path.to_owned())
            .or_insert(entry))
    }
}

/// Flat `NodeId` and `DbPathId` indexed HashFS backed by optional Watchman deltas and parallel `stat`.
pub struct HashFs {
    base_dir: PathBuf,
    node_states: Vec<Option<FileState>>,
    db_path_states: Vec<Option<FileState>>,
    node_fingerprints: Vec<u64>,
    db_path_fingerprints: Vec<u64>,
    db_path_nodes: Vec<u32>,
    node_db_paths: Vec<DbPathId>,
    invalidations_exported: bool,
    extra_states: Arc<ExtraStates>,
    use_digests: bool,
    base_prefix: Option<String>,
}

impl HashFs {
    pub fn new(base_dir: PathBuf, node_count: usize, use_digests: bool) -> Self {
        Self {
            extra_states: Arc::new(ExtraStates {
                base_dir: base_dir.clone(),
                use_digests,
                states: RwLock::new(HashMap::new()),
            }),
            base_dir,
            node_states: vec![None; node_count],
            db_path_states: Vec::new(),
            node_fingerprints: Vec::new(),
            db_path_fingerprints: Vec::new(),
            db_path_nodes: Vec::new(),
            node_db_paths: Vec::new(),
            invalidations_exported: false,
            use_digests,
            base_prefix: None,
        }
    }

    pub fn node_state(&self, id: NodeId) -> Option<FileState> {
        self.node_states.get(id.0 as usize).copied().flatten()
    }

    pub fn db_path_state(&self, id: DbPathId) -> Option<FileState> {
        self.db_path_states.get(id as usize).copied().flatten()
    }

    pub fn update_node_state(&mut self, id: NodeId, path: &str, mut st: FileState) -> FileState {
        let idx = id.0 as usize;
        if idx >= self.node_states.len() {
            self.node_states.resize(idx + 1, None);
        }
        self.preserve_or_compute_digest(path, self.node_states[idx], &mut st);
        self.node_states[idx] = Some(st);
        if let Some(fingerprint) = self.node_fingerprints.get_mut(idx) {
            *fingerprint = file_fingerprint(path, to_cached(st));
        }
        st
    }

    pub fn link_paths(&mut self, graph: &Graph, db: &mut BuildDb) {
        let found: Vec<DbPathId> = (0..graph.node_count() as u32)
            .into_par_iter()
            .map(|node| {
                db.find_path(graph.node_path(NodeId(node)))
                    .unwrap_or(NOT_IN_DB)
            })
            .collect();
        self.node_db_paths = found;
        for (node, id) in self.node_db_paths.iter_mut().enumerate() {
            if *id == NOT_IN_DB {
                *id = db.intern_path(graph.node_path(NodeId(node as u32)));
            }
        }
        self.db_path_nodes = vec![NOT_A_NODE; db.path_count()];
        for (node, &id) in self.node_db_paths.iter().enumerate() {
            self.db_path_nodes[id as usize] = node as u32;
        }
        let base_prefix = normalize_root_path(&self.base_dir, graph.path_style);
        let under_base: Vec<(DbPathId, NodeId)> = (0..db.path_count() as DbPathId)
            .into_par_iter()
            .filter_map(|id| {
                node_under_base(graph, &base_prefix, db.path_str(id)).map(|node| (id, node))
            })
            .collect();
        for (id, node) in under_base {
            self.db_path_nodes[id as usize] = node.0;
        }
    }

    pub fn node_db_path(&self, graph: &Graph, db: &BuildDb, node: NodeId) -> Option<DbPathId> {
        match self.node_db_paths.get(node.0 as usize) {
            Some(&id) if id < NOT_IN_DB => Some(id),
            _ => db.find_path(graph.node_path(node)),
        }
    }

    pub fn compute_fingerprints(&mut self, graph: &Graph, db: &BuildDb) {
        self.db_path_nodes.resize(db.path_count(), UNKNOWN_NODE);
        self.node_fingerprints = self
            .node_states
            .par_iter()
            .enumerate()
            .map(|(i, state)| {
                state.map_or(0, |st| {
                    file_fingerprint(graph.node_path(NodeId(i as u32)), to_cached(st))
                })
            })
            .collect();
        self.db_path_fingerprints = self
            .db_path_states
            .par_iter()
            .enumerate()
            .map(|(i, state)| {
                state.map_or(0, |st| {
                    file_fingerprint(db.path_str(i as DbPathId), to_cached(st))
                })
            })
            .collect();
    }

    pub fn node_fingerprint(&self, graph: &Graph, id: NodeId) -> u64 {
        match self.node_fingerprints.get(id.0 as usize) {
            Some(&fingerprint) if fingerprint != 0 => fingerprint,
            _ => file_fingerprint(
                graph.node_path(id),
                to_cached(self.node_state(id).unwrap_or_default()),
            ),
        }
    }

    pub fn dep_node(&self, id: DbPathId) -> Option<NodeId> {
        let node = *self.db_path_nodes.get(id as usize)?;
        (node < NOT_A_NODE).then_some(NodeId(node))
    }

    pub fn dep_state(&self, graph: &Graph, db: &BuildDb, id: DbPathId) -> FileState {
        self.dep_node(id)
            .and_then(|node| self.node_state(node))
            .or_else(|| self.db_path_state(id))
            .or_else(|| self.path_state(graph, db.path_str(id)))
            .unwrap_or_default()
    }

    pub fn db_path_fingerprint(&self, graph: &Graph, db: &BuildDb, id: DbPathId) -> u64 {
        if let Some(node) = self.dep_node(id) {
            if self.node_state(node).is_some() {
                return self.node_fingerprint(graph, node);
            }
        }
        match self.db_path_fingerprints.get(id as usize) {
            Some(&fingerprint) if fingerprint != 0 => fingerprint,
            _ => {
                let path = db.path_str(id);
                let st = self
                    .db_path_state(id)
                    .or_else(|| self.path_state(graph, path))
                    .unwrap_or_default();
                file_fingerprint(path, to_cached(st))
            }
        }
    }

    pub fn adopt_dep_state(&mut self, id: DbPathId, path: &str, fingerprint: u64) {
        let idx = id as usize;
        if idx >= self.db_path_fingerprints.len() {
            self.db_path_fingerprints.resize(idx + 1, 0);
        }
        if idx >= self.db_path_states.len() {
            self.db_path_states.resize(idx + 1, None);
        }
        if self.db_path_fingerprints[idx] == fingerprint {
            return;
        }
        if let Some((st, fingerprint)) = self.extra_states.get(path) {
            self.db_path_states[idx] = Some(st);
            self.db_path_fingerprints[idx] = fingerprint;
        }
    }

    pub fn node_for_db_path(
        &mut self,
        graph: &Graph,
        db: &BuildDb,
        id: DbPathId,
    ) -> Option<NodeId> {
        let idx = id as usize;
        if idx >= self.db_path_nodes.len() {
            self.db_path_nodes.resize(idx + 1, UNKNOWN_NODE);
        }
        if self.db_path_nodes[idx] == UNKNOWN_NODE {
            let path = db.path_str(id);
            let base_prefix = self
                .base_prefix
                .get_or_insert_with(|| normalize_root_path(&self.base_dir, graph.path_style));
            let node = node_under_base(graph, base_prefix, path).or_else(|| graph.find_node(path));
            self.db_path_nodes[idx] = node.map_or(NOT_A_NODE, |node| node.0);
        }
        self.dep_node(id)
    }

    pub fn path_state(&self, graph: &Graph, path: &str) -> Option<FileState> {
        if let Some(id) = graph.find_node(path) {
            return self.node_state(id);
        }
        self.extra_states.get(path).map(|(st, _)| st)
    }

    pub fn extra_states(&self) -> Arc<ExtraStates> {
        Arc::clone(&self.extra_states)
    }

    pub fn stat_extra(&mut self, path: &str) -> io::Result<(FileState, u64)> {
        self.extra_states.get_or_stat(path)
    }

    /// Synchronize node states against disk using Watchman deltas across the build dir and
    /// discovered source roots when valid, falling back to parallel `stat`.
    pub fn sync(
        &mut self,
        graph: &Graph,
        db: &BuildDb,
        mode: WatchmanMode,
    ) -> Result<SyncReport, WatchmanError> {
        self.sync_scoped(graph, db, mode, None)
    }

    /// Synchronize only the requested target subgraph when `scope` is `Some`, or the full graph
    /// when `scope` is `None`.
    pub fn sync_scoped(
        &mut self,
        graph: &Graph,
        db: &BuildDb,
        mode: WatchmanMode,
        scope: Option<&SyncScope<'_>>,
    ) -> Result<SyncReport, WatchmanError> {
        let extra_dirs = discover_source_roots(&self.base_dir, graph);
        let saved_clocks = db.all_watchman_clocks();
        let deltas = query_watchman_roots(
            &self.base_dir,
            &extra_dirs,
            &saved_clocks,
            graph.path_style,
            mode,
        )?;
        Ok(self.apply_sync_roots_scoped(graph, db, &deltas, scope))
    }

    /// Apply a single pre fetched Watchman delta (directly unit testable without a daemon).
    pub fn apply_sync(
        &mut self,
        graph: &Graph,
        db: &BuildDb,
        delta: Option<&WatchmanDelta>,
    ) -> SyncReport {
        match delta {
            Some(d) => self.apply_sync_roots_scoped(graph, db, std::slice::from_ref(d), None),
            None => self.apply_sync_roots_scoped(graph, db, &[], None),
        }
    }

    /// Apply one or more Watchman root deltas covering in tree and out of tree paths.
    pub fn apply_sync_roots(
        &mut self,
        graph: &Graph,
        db: &BuildDb,
        deltas: &[WatchmanDelta],
    ) -> SyncReport {
        self.apply_sync_roots_scoped(graph, db, deltas, None)
    }

    /// Apply one or more Watchman root deltas, optionally restricted to `scope`.
    pub fn apply_sync_roots_scoped(
        &mut self,
        graph: &Graph,
        db: &BuildDb,
        deltas: &[WatchmanDelta],
        scope: Option<&SyncScope<'_>>,
    ) -> SyncReport {
        self.node_states.resize(graph.node_count(), None);
        self.db_path_states.resize(db.path_count(), None);
        let style = graph.path_style;

        let watchman_clocks: Vec<(String, String)> = deltas
            .iter()
            .map(|d| (d.root.clone(), d.clock.clone()))
            .collect();
        let mut report = SyncReport {
            watchman_root: deltas.first().map(|d| d.root.clone()),
            pre_build_clock: deltas.first().map(|d| d.clock.clone()),
            watchman_clocks,
            ..SyncReport::default()
        };

        let valid_roots: Vec<&WatchmanDelta> = if db.has_file_states() {
            let saved = db.all_watchman_clocks();
            deltas
                .iter()
                .filter(|d| {
                    !d.is_fresh_instance
                        && saved.iter().any(|(r, _)| paths_equal(r, &d.root, style))
                })
                .collect()
        } else {
            Vec::new()
        };

        if !valid_roots.is_empty() {
            report.used_watchman_delta = true;
            report.watchman_changed_count = valid_roots.iter().map(|d| d.changed_paths.len()).sum();

            let base_prefix = normalize_root_path(&self.base_dir, style);
            let base_covered = valid_roots
                .iter()
                .any(|d| is_under_root(&base_prefix, &d.root, style));

            let mut to_stat_nodes: Vec<(NodeId, &str)> = Vec::new();
            let mut to_stat_db_paths: Vec<(DbPathId, &str)> = Vec::new();
            let mut dep_to_node: Vec<(DbPathId, NodeId)> = Vec::new();
            let mut has_parent_rel_nodes = false;
            let mut has_parent_rel_db = false;

            if let Some(sc) = scope {
                let mut wanted_node_mask =
                    if !sc.wanted_db_paths.is_empty() || report.watchman_changed_count > 0 {
                        let mut mask = vec![false; graph.node_count()];
                        for &nid in sc.wanted_nodes {
                            mask[nid.0 as usize] = true;
                        }
                        mask
                    } else {
                        Vec::new()
                    };

                for &nid in sc.wanted_nodes {
                    let path = graph.node_path(nid);
                    let covered = is_path_covered(
                        path,
                        &base_prefix,
                        base_covered,
                        &valid_roots,
                        style,
                        &mut has_parent_rel_nodes,
                    );
                    if covered {
                        if let Some(cached) = cached_node_state(&self.node_db_paths, db, nid, path)
                        {
                            self.node_states[nid.0 as usize] = Some(from_cached(cached));
                        } else {
                            to_stat_nodes.push((nid, path));
                        }
                    } else {
                        to_stat_nodes.push((nid, path));
                    }
                }

                for &dep_id in sc.wanted_db_paths {
                    let path = db.path_str(dep_id);
                    if let Some(nid) = linked_node(&self.db_path_nodes, graph, dep_id, path) {
                        if wanted_node_mask[nid.0 as usize] {
                            dep_to_node.push((dep_id, nid));
                            continue;
                        }
                    }
                    let covered = is_path_covered(
                        path,
                        &base_prefix,
                        base_covered,
                        &valid_roots,
                        style,
                        &mut has_parent_rel_db,
                    );
                    if covered {
                        if let Some(cached) = db.get_file_state_by_id(dep_id) {
                            self.db_path_states[dep_id as usize] = Some(from_cached(cached));
                        } else {
                            to_stat_db_paths.push((dep_id, path));
                        }
                    } else {
                        to_stat_db_paths.push((dep_id, path));
                    }
                }

                if report.watchman_changed_count > 0 {
                    if wanted_node_mask.is_empty() {
                        wanted_node_mask = vec![false; graph.node_count()];
                        for &nid in sc.wanted_nodes {
                            wanted_node_mask[nid.0 as usize] = true;
                        }
                    }
                    let mut wanted_db_mask = vec![false; db.path_count()];
                    for &dep_id in sc.wanted_db_paths {
                        wanted_db_mask[dep_id as usize] = true;
                    }
                    let parent_node_index = if has_parent_rel_nodes {
                        build_parent_node_index_subset(graph, sc.wanted_nodes, &base_prefix, style)
                    } else {
                        HashMap::new()
                    };
                    let parent_db_index = if has_parent_rel_db {
                        build_parent_db_index_subset(db, sc.wanted_db_paths, &base_prefix, style)
                    } else {
                        HashMap::new()
                    };

                    let mut folded_db_index: Option<HashMap<String, DbPathId>> = None;
                    for delta in &valid_roots {
                        for changed in &delta.changed_paths {
                            let changed_abs = if is_absolute_canonical(changed, style) {
                                normalize_abs_str(changed, style)
                            } else {
                                normalize_abs_str(&join_root_rel(&delta.root, changed), style)
                            };
                            let rel = strip_root_prefix(&changed_abs, &base_prefix, style);

                            let mut matched_node = None;
                            if let Some(r) = rel {
                                matched_node = graph.find_node(r);
                            }
                            if matched_node.is_none() {
                                matched_node = graph.find_node(&changed_abs);
                            }
                            if matched_node.is_none() && !parent_node_index.is_empty() {
                                let key = lookup_key(&changed_abs, style);
                                matched_node = parent_node_index.get(&key).copied();
                            }
                            if let Some(nid) = matched_node {
                                let np = graph.node_path(nid);
                                if wanted_node_mask[nid.0 as usize] {
                                    to_stat_nodes.push((nid, np));
                                } else if let Some(db_id) = db.find_path(np) {
                                    if db.get_file_state_by_id(db_id).is_some() {
                                        report.invalidated_db_paths.push(db_id);
                                    }
                                }
                            }

                            let mut matched_db = rel.and_then(|r| db.find_path(r));
                            if matched_db.is_none() {
                                matched_db = db.find_path(&changed_abs);
                            }
                            if matched_db.is_none() && !parent_db_index.is_empty() {
                                let key = lookup_key(&changed_abs, style);
                                matched_db = parent_db_index.get(&key).copied();
                            }
                            if matched_db.is_none() && style == PathStyle::Windows {
                                let index = folded_db_index.get_or_insert_with(|| {
                                    build_folded_db_index(db, &base_prefix, style)
                                });
                                matched_db = index.get(&lookup_key(&changed_abs, style)).copied();
                            }
                            if let Some(db_id) = matched_db {
                                if wanted_db_mask[db_id as usize] {
                                    to_stat_db_paths.push((db_id, db.path_str(db_id)));
                                } else if db.get_file_state_by_id(db_id).is_some() {
                                    report.invalidated_db_paths.push(db_id);
                                }
                            }
                        }
                    }
                    report.invalidated_db_paths.sort_unstable();
                    report.invalidated_db_paths.dedup();
                }
            } else {
                let mut matched_in_graph = 0usize;
                let node_db_paths = &self.node_db_paths;
                for (n, slot) in self
                    .node_states
                    .iter_mut()
                    .enumerate()
                    .take(graph.node_count())
                {
                    let nid = NodeId(n as u32);
                    let path = graph.node_path(nid);
                    let covered = is_path_covered(
                        path,
                        &base_prefix,
                        base_covered,
                        &valid_roots,
                        style,
                        &mut has_parent_rel_nodes,
                    );
                    if covered {
                        if let Some(cached) = cached_node_state(node_db_paths, db, nid, path) {
                            *slot = Some(from_cached(cached));
                            matched_in_graph += 1;
                        } else {
                            to_stat_nodes.push((nid, path));
                        }
                    } else {
                        to_stat_nodes.push((nid, path));
                    }
                }

                if matched_in_graph < db.file_state_count() {
                    for (db_id, path, cached) in db.iter_file_states_with_ids() {
                        if let Some(nid) = linked_node(&self.db_path_nodes, graph, db_id, path) {
                            dep_to_node.push((db_id, nid));
                            continue;
                        }
                        let covered = is_path_covered(
                            path,
                            &base_prefix,
                            base_covered,
                            &valid_roots,
                            style,
                            &mut has_parent_rel_db,
                        );
                        if covered {
                            self.db_path_states[db_id as usize] = Some(from_cached(cached));
                        } else {
                            to_stat_db_paths.push((db_id, path));
                        }
                    }
                }

                if report.watchman_changed_count > 0 {
                    let parent_node_index = if has_parent_rel_nodes {
                        let all: Vec<NodeId> =
                            (0..graph.node_count()).map(|i| NodeId(i as u32)).collect();
                        build_parent_node_index_subset(graph, &all, &base_prefix, style)
                    } else {
                        HashMap::new()
                    };
                    let parent_db_index = if has_parent_rel_db {
                        let all_ids: Vec<DbPathId> = self
                            .db_path_states
                            .iter()
                            .enumerate()
                            .filter_map(|(i, st)| st.map(|_| i as DbPathId))
                            .collect();
                        build_parent_db_index_subset(db, &all_ids, &base_prefix, style)
                    } else {
                        HashMap::new()
                    };

                    let mut folded_db_index: Option<HashMap<String, DbPathId>> = None;
                    for delta in &valid_roots {
                        for changed in &delta.changed_paths {
                            let changed_abs = if is_absolute_canonical(changed, style) {
                                normalize_abs_str(changed, style)
                            } else {
                                normalize_abs_str(&join_root_rel(&delta.root, changed), style)
                            };
                            let rel = strip_root_prefix(&changed_abs, &base_prefix, style);

                            let mut matched_node = None;
                            if let Some(r) = rel {
                                matched_node = graph.find_node(r);
                            }
                            if matched_node.is_none() {
                                matched_node = graph.find_node(&changed_abs);
                            }
                            if matched_node.is_none() && !parent_node_index.is_empty() {
                                let key = lookup_key(&changed_abs, style);
                                matched_node = parent_node_index.get(&key).copied();
                            }
                            if let Some(nid) = matched_node {
                                to_stat_nodes.push((nid, graph.node_path(nid)));
                            } else {
                                let mut matched_db = rel.and_then(|r| db.find_path(r));
                                if matched_db.is_none() {
                                    matched_db = db.find_path(&changed_abs);
                                }
                                if matched_db.is_none() && !parent_db_index.is_empty() {
                                    let key = lookup_key(&changed_abs, style);
                                    matched_db = parent_db_index.get(&key).copied();
                                }
                                if matched_db.is_none() && style == PathStyle::Windows {
                                    let index = folded_db_index.get_or_insert_with(|| {
                                        build_folded_db_index(db, &base_prefix, style)
                                    });
                                    matched_db =
                                        index.get(&lookup_key(&changed_abs, style)).copied();
                                }
                                if let Some(db_id) = matched_db {
                                    if self.db_path_states[db_id as usize].is_some() {
                                        to_stat_db_paths.push((db_id, db.path_str(db_id)));
                                    }
                                }
                            }
                        }
                    }
                }
            }

            if !to_stat_nodes.is_empty() {
                to_stat_nodes.sort_unstable_by_key(|&(nid, _)| nid.0);
                to_stat_nodes.dedup_by_key(|(nid, _)| nid.0);
                let paths: Vec<&str> = to_stat_nodes.iter().map(|&(_, p)| p).collect();
                let stats = stat_batch(&self.base_dir, &paths);
                report.stat_count += stats.len();
                let entries = to_stat_nodes.into_iter().map(|(nid, path)| {
                    let cached = cached_node_state(&self.node_db_paths, db, nid, path);
                    (nid, path, cached)
                });
                for (nid, st) in self.settle_states(entries, stats, &mut report) {
                    self.node_states[nid.0 as usize] = Some(st);
                }
            }

            if !to_stat_db_paths.is_empty() {
                to_stat_db_paths.sort_unstable_by_key(|&(id, _)| id);
                to_stat_db_paths.dedup_by_key(|(id, _)| *id);
                let refs: Vec<&str> = to_stat_db_paths.iter().map(|&(_, p)| p).collect();
                let stats = stat_batch(&self.base_dir, &refs);
                report.stat_count += stats.len();
                let entries = to_stat_db_paths
                    .into_iter()
                    .map(|(db_id, path)| (db_id, path, db.get_file_state_by_id(db_id)));
                for (db_id, st) in self.settle_states(entries, stats, &mut report) {
                    self.db_path_states[db_id as usize] = Some(st);
                }
            }

            for (dep_id, nid) in dep_to_node {
                self.db_path_states[dep_id as usize] = self.node_states[nid.0 as usize];
            }

            return report;
        }

        if let Some(sc) = scope {
            if !sc.wanted_nodes.is_empty() {
                let node_paths: Vec<&str> = sc
                    .wanted_nodes
                    .iter()
                    .map(|&nid| graph.node_path(nid))
                    .collect();
                let node_stats = stat_batch(&self.base_dir, &node_paths);
                report.stat_count += node_stats.len();
                let entries = sc
                    .wanted_nodes
                    .iter()
                    .zip(node_paths.iter())
                    .map(|(&nid, &path)| {
                        let cached = cached_node_state(&self.node_db_paths, db, nid, path);
                        (nid, path, cached)
                    });
                for (nid, st) in self.settle_states(entries, node_stats, &mut report) {
                    self.node_states[nid.0 as usize] = Some(st);
                }
            }

            if !sc.wanted_db_paths.is_empty() {
                let mut extra_db: Vec<(DbPathId, &str)> = Vec::new();
                for &dep_id in sc.wanted_db_paths {
                    let path = db.path_str(dep_id);
                    if let Some(nid) = linked_node(&self.db_path_nodes, graph, dep_id, path) {
                        if let Some(st) = self.node_states[nid.0 as usize] {
                            self.db_path_states[dep_id as usize] = Some(st);
                            continue;
                        }
                    }
                    extra_db.push((dep_id, path));
                }
                if !extra_db.is_empty() {
                    let refs: Vec<&str> = extra_db.iter().map(|&(_, p)| p).collect();
                    let extra_stats = stat_batch(&self.base_dir, &refs);
                    report.stat_count += extra_stats.len();
                    let entries = extra_db
                        .into_iter()
                        .map(|(dep_id, path)| (dep_id, path, db.get_file_state_by_id(dep_id)));
                    for (dep_id, st) in self.settle_states(entries, extra_stats, &mut report) {
                        self.db_path_states[dep_id as usize] = Some(st);
                    }
                }
            }
            return report;
        }

        let node_paths: Vec<&str> = (0..graph.node_count())
            .map(|i| graph.node_path(NodeId(i as u32)))
            .collect();
        let node_stats = stat_batch(&self.base_dir, &node_paths);
        report.stat_count += node_stats.len();
        let entries = node_paths.iter().enumerate().map(|(i, &path)| {
            let node = NodeId(i as u32);
            let cached = cached_node_state(&self.node_db_paths, db, node, path);
            (i, path, cached)
        });
        for (i, st) in self.settle_states(entries, node_stats, &mut report) {
            self.node_states[i] = Some(st);
        }

        let mut extra_db_ids: Vec<DbPathId> = Vec::new();
        for dep_id in db.iter_all_discovered_dep_ids() {
            let path = db.path_str(dep_id);
            if let Some(nid) = linked_node(&self.db_path_nodes, graph, dep_id, path) {
                self.db_path_states[dep_id as usize] = self.node_states[nid.0 as usize];
            } else {
                extra_db_ids.push(dep_id);
            }
        }
        extra_db_ids.sort_unstable();
        extra_db_ids.dedup();
        if !extra_db_ids.is_empty() {
            let extra_paths: Vec<&str> = extra_db_ids.iter().map(|&id| db.path_str(id)).collect();
            let extra_stats = stat_batch(&self.base_dir, &extra_paths);
            report.stat_count += extra_stats.len();
            let entries = extra_db_ids
                .into_iter()
                .zip(extra_paths)
                .map(|(dep_id, path)| (dep_id, path, db.get_file_state_by_id(dep_id)));
            for (dep_id, st) in self.settle_states(entries, extra_stats, &mut report) {
                self.db_path_states[dep_id as usize] = Some(st);
            }
        }

        report
    }

    pub fn export_to_db(&mut self, graph: &Graph, db: &mut BuildDb, report: &SyncReport) {
        if report.watchman_clocks.is_empty() {
            if let Some(root) = &report.watchman_root {
                db.watchman_root = Some(root.clone());
            }
            if let Some(clock) = &report.pre_build_clock {
                db.watchman_clock = Some(clock.clone());
            }
        } else {
            db.set_watchman_clocks(&report.watchman_clocks);
        }
        if !self.invalidations_exported {
            self.invalidations_exported = true;
            for &id in &report.invalidated_db_paths {
                db.remove_file_state_by_id(id);
            }
        }
        self.node_db_paths
            .resize(self.node_states.len(), UNKNOWN_NODE);
        for (i, state) in self.node_states.iter().enumerate() {
            if let Some(st) = *state {
                if self.node_db_paths[i] >= NOT_IN_DB {
                    self.node_db_paths[i] = db.intern_path(graph.node_path(NodeId(i as u32)));
                }
                db.set_file_state_by_id(self.node_db_paths[i], to_cached(st));
            }
        }
        for (i, state) in self.db_path_states.iter().enumerate() {
            if let Some(st) = *state {
                db.set_file_state_by_id(i as DbPathId, to_cached(st));
            }
        }
    }

    fn settle_states<'a, K: Send>(
        &self,
        entries: impl Iterator<Item = (K, &'a str, Option<CachedFileState>)>,
        stats: Vec<FileState>,
        report: &mut SyncReport,
    ) -> Vec<(K, FileState)> {
        let mut items: Vec<(K, &str, Option<CachedFileState>, FileState)> = entries
            .zip(stats)
            .map(|((key, path, prev), st)| (key, path, prev, st))
            .collect();
        let fill = |(_, path, prev, st): &mut (K, &str, Option<CachedFileState>, FileState)| {
            self.preserve_or_compute_digest(path, prev.map(from_cached), st);
        };
        if self.use_digests {
            items.par_iter_mut().for_each(fill);
        } else {
            items.iter_mut().for_each(fill);
        }
        items
            .into_iter()
            .map(|(key, _, prev, st)| {
                if prev != Some(to_cached(st)) {
                    report.state_changed_count += 1;
                }
                (key, st)
            })
            .collect()
    }

    fn preserve_or_compute_digest(&self, path: &str, prev: Option<FileState>, st: &mut FileState) {
        if !st.exists {
            st.digest = None;
            return;
        }
        if let Some(old) = prev {
            if old.exists && old.mtime_nanos == st.mtime_nanos && old.size == st.size {
                st.digest = old.digest;
            }
        }
        if self.use_digests && st.digest.is_none() {
            let full = resolve_path(&self.base_dir, path);
            if let Ok(d) = digest_path(&full) {
                st.digest = d;
            }
        }
    }
}

impl FsView for HashFs {
    fn stat(&mut self, node: NodeId, path: &str) -> io::Result<FileState> {
        let idx = node.0 as usize;
        if let Some(st) = self.node_states.get(idx).copied().flatten() {
            return Ok(st);
        }
        let full = resolve_path(&self.base_dir, path);
        let mut st = stat_path(&full)?;
        if self.use_digests && st.exists {
            st.digest = digest_path(&full)?;
        }
        if idx >= self.node_states.len() {
            self.node_states.resize(idx + 1, None);
        }
        self.node_states[idx] = Some(st);
        Ok(st)
    }

    fn digest(&mut self, node: NodeId, path: &str) -> io::Result<Option<Digest>> {
        let idx = node.0 as usize;
        if let Some(Some(st)) = self.node_states.get(idx) {
            if let Some(d) = st.digest {
                return Ok(Some(d));
            }
            if !st.exists {
                return Ok(None);
            }
        }
        let full = resolve_path(&self.base_dir, path);
        let dig = digest_path(&full)?;
        if let Some(Some(st)) = self.node_states.get_mut(idx) {
            st.digest = dig;
            if let Some(fingerprint) = self.node_fingerprints.get_mut(idx) {
                *fingerprint = 0;
            }
        }
        Ok(dig)
    }
}

pub fn manifests_fresh(base_dir: &Path, manifest_files: &[String], db: &BuildDb) -> bool {
    if manifest_files.is_empty() {
        return false;
    }
    for mf in manifest_files {
        let Some(cached) = db.get_file_state(mf) else {
            return false;
        };
        let full = resolve_path(base_dir, mf);
        let Ok(live) = stat_path(&full) else {
            return false;
        };
        if !live.exists || live.mtime_nanos != cached.mtime_nanos || live.size != cached.size {
            return false;
        }
    }
    true
}

fn discover_source_roots(base_dir: &Path, graph: &Graph) -> Vec<PathBuf> {
    const SOURCE_VARS: &[&str] = &["topsrcdir", "srcdir", "CMAKE_SOURCE_DIR"];
    let mut dirs = Vec::new();
    for &var in SOURCE_VARS {
        if let Some(val) = graph.lookup_top_level_var(var) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                let p = resolve_path(base_dir, trimmed);
                if p.is_dir() && !dirs.contains(&p) {
                    dirs.push(p);
                }
            }
        }
    }
    dirs
}

fn is_path_covered(
    path: &str,
    base_prefix: &str,
    base_covered: bool,
    valid_roots: &[&WatchmanDelta],
    style: PathStyle,
    has_parent_rel: &mut bool,
) -> bool {
    if !is_external_path(path) {
        return base_covered;
    }
    if is_absolute_canonical(path, style)
        && !path.contains('\\')
        && !path.contains("/./")
        && !path.contains("/../")
    {
        return valid_roots
            .iter()
            .any(|d| is_under_root(path, &d.root, style));
    }
    if path.starts_with("../") || path == ".." {
        *has_parent_rel = true;
    }
    let abs = resolve_canonical_abs(base_prefix, path, style);
    valid_roots
        .iter()
        .any(|d| is_under_root(&abs, &d.root, style))
}

fn build_parent_node_index_subset(
    graph: &Graph,
    nodes: &[NodeId],
    base_prefix: &str,
    style: PathStyle,
) -> HashMap<String, NodeId> {
    let mut map = HashMap::new();
    for &nid in nodes {
        let p = graph.node_path(nid);
        if p.starts_with("../") || p == ".." {
            let abs = resolve_canonical_abs(base_prefix, p, style);
            map.insert(lookup_key(&abs, style), nid);
        }
    }
    map
}

fn build_parent_db_index_subset(
    db: &BuildDb,
    ids: &[DbPathId],
    base_prefix: &str,
    style: PathStyle,
) -> HashMap<String, DbPathId> {
    let mut map = HashMap::new();
    for &id in ids {
        let p = db.path_str(id);
        if p.starts_with("../") || p == ".." {
            let abs = resolve_canonical_abs(base_prefix, p, style);
            map.insert(lookup_key(&abs, style), id);
        }
    }
    map
}

fn build_folded_db_index(
    db: &BuildDb,
    base_prefix: &str,
    style: PathStyle,
) -> HashMap<String, DbPathId> {
    (0..db.path_count())
        .map(|i| {
            let p = db.path_str(i as DbPathId);
            let key = if is_absolute_canonical(p, style) {
                lookup_key(p, style)
            } else {
                lookup_key(&resolve_canonical_abs(base_prefix, p, style), style)
            };
            (key, i as DbPathId)
        })
        .collect()
}

fn is_external_path(path: &str) -> bool {
    path.starts_with('/')
        || path.starts_with("../")
        || path == ".."
        || (path.len() >= 2
            && path.as_bytes()[0].is_ascii_alphabetic()
            && path.as_bytes()[1] == b':')
}

fn is_absolute_canonical(path: &str, style: PathStyle) -> bool {
    path.starts_with('/')
        || (style == PathStyle::Windows
            && path.len() >= 2
            && path.as_bytes()[0].is_ascii_alphabetic()
            && path.as_bytes()[1] == b':')
}

fn normalize_abs_str(path: &str, style: PathStyle) -> String {
    let mut canon = canonicalize_path(path, style).into_owned();
    if style == PathStyle::Windows && canon.len() >= 2 && canon.as_bytes()[1] == b':' {
        canon[..1].make_ascii_uppercase();
    }
    canon
}

fn resolve_canonical_abs(base_prefix: &str, path: &str, style: PathStyle) -> String {
    if is_absolute_canonical(path, style) {
        return normalize_abs_str(path, style);
    }
    let joined = join_root_rel(base_prefix, path);
    normalize_abs_str(&joined, style)
}

fn is_under_root(abs_path: &str, root: &str, style: PathStyle) -> bool {
    if abs_path.len() < root.len() {
        return false;
    }
    let prefix = &abs_path[..root.len()];
    if !paths_equal(prefix, root, style) {
        return false;
    }
    if abs_path.len() == root.len() {
        return true;
    }
    root.ends_with('/') || abs_path.as_bytes()[root.len()] == b'/'
}

fn strip_root_prefix<'a>(abs_path: &'a str, root: &str, style: PathStyle) -> Option<&'a str> {
    if !is_under_root(abs_path, root, style) || abs_path.len() <= root.len() {
        return None;
    }
    let rest = &abs_path[root.len()..];
    Some(rest.strip_prefix('/').unwrap_or(rest))
}

fn lookup_key(path: &str, style: PathStyle) -> String {
    if style == PathStyle::Windows {
        path.to_ascii_lowercase()
    } else {
        path.to_owned()
    }
}

fn resolve_path(base_dir: &Path, path: &str) -> PathBuf {
    let p = Path::new(path);
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        base_dir.join(p)
    }
}

pub fn from_cached(c: CachedFileState) -> FileState {
    FileState {
        exists: c.exists,
        mtime_nanos: c.mtime_nanos,
        size: c.size,
        digest: c.digest.map(Digest),
    }
}

pub fn to_cached(st: FileState) -> CachedFileState {
    CachedFileState {
        exists: st.exists,
        mtime_nanos: st.mtime_nanos,
        size: st.size,
        digest: st.digest.map(|d| d.0),
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use jonin_graph::{BindingRange, EdgeSpec, GraphBuilder, PathStyle, PoolId, RuleId, ScopeId};

    use super::*;

    #[test]
    fn hashfs_repeated_export_keeps_earlier_state_and_adds_new() {
        let dir = std::env::temp_dir().join(format!("jonin-hashfs-export-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("mkdir");
        for name in ["a.c", "x.h", "y.h"] {
            fs::write(dir.join(name), name).expect("write");
        }

        let mut b = GraphBuilder::new(PathStyle::NATIVE);
        let a = b.intern_node("a.c");
        let graph = b.finish();
        let mut db = BuildDb::new();
        let mut hfs = HashFs::new(dir.clone(), graph.node_count(), false);
        let report = hfs.apply_sync_roots_scoped(&graph, &db, &[], None);

        let (_, x_fingerprint) = hfs.stat_extra("x.h").expect("stat x.h");
        let x = db.intern_path("x.h");
        hfs.adopt_dep_state(x, "x.h", x_fingerprint);
        hfs.export_to_db(&graph, &mut db, &report);
        let first = db.get_file_state("a.c").expect("a.c state");
        assert!(db.get_file_state("x.h").is_some_and(|st| st.exists));

        let changed = FileState {
            exists: true,
            mtime_nanos: first.mtime_nanos + 1,
            size: 99,
            digest: None,
        };
        hfs.update_node_state(a, "a.c", changed);
        let (_, y_fingerprint) = hfs.stat_extra("y.h").expect("stat y.h");
        let y = db.intern_path("y.h");
        hfs.adopt_dep_state(y, "y.h", y_fingerprint);
        hfs.export_to_db(&graph, &mut db, &report);
        assert_eq!(db.get_file_state("a.c"), Some(to_cached(changed)));
        assert!(db.get_file_state("x.h").is_some_and(|st| st.exists));
        assert!(db.get_file_state("y.h").is_some_and(|st| st.exists));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn hashfs_linked_paths_match_lookups_by_path() {
        let dir = std::env::temp_dir().join(format!("jonin-hashfs-link-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("mkdir");
        fs::write(dir.join("a.c"), b"a").expect("write a.c");
        fs::write(dir.join("b.c"), b"b").expect("write b.c");

        let mut b = GraphBuilder::new(PathStyle::NATIVE);
        let a = b.intern_node("a.c");
        let other = b.intern_node("b.c");
        let graph = b.finish();

        let mut db = BuildDb::new();
        let mut seed = HashFs::new(dir.clone(), graph.node_count(), false);
        let report = seed.apply_sync_roots_scoped(&graph, &db, &[], None);
        seed.export_to_db(&graph, &mut db, &report);
        let header = db.intern_path("x.h");
        db.remove_file_state("b.c");

        let mut linked = HashFs::new(dir.clone(), graph.node_count(), false);
        linked.link_paths(&graph, &mut db);
        assert_eq!(linked.node_db_path(&graph, &db, a), db.find_path("a.c"));
        assert_eq!(
            linked.dep_node(db.find_path("a.c").expect("a.c id")),
            Some(a)
        );
        assert_eq!(linked.dep_node(header), None);

        let mut plain = HashFs::new(dir.clone(), graph.node_count(), false);
        let linked_report = linked.apply_sync_roots_scoped(&graph, &db, &[], None);
        let plain_report = plain.apply_sync_roots_scoped(&graph, &db, &[], None);
        assert_eq!(linked_report, plain_report);
        for node in [a, other] {
            assert_eq!(linked.node_state(node), plain.node_state(node));
            assert!(linked.node_state(node).is_some_and(|st| st.exists));
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn hashfs_exports_dep_state_seen_after_sync() {
        let dir = std::env::temp_dir().join(format!("jonin-hashfs-adopt-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("mkdir");
        fs::write(dir.join("dep.h"), b"v1").expect("write dep.h");

        let graph = GraphBuilder::new(PathStyle::NATIVE).finish();
        let mut db = BuildDb::new();
        let dep = db.intern_path("dep.h");
        let scope = SyncScope {
            wanted_nodes: &[],
            wanted_db_paths: &[dep],
        };
        let mut hfs = HashFs::new(dir.clone(), graph.node_count(), false);
        hfs.link_paths(&graph, &mut db);
        let report = hfs.apply_sync_roots_scoped(&graph, &db, &[], Some(&scope));
        hfs.compute_fingerprints(&graph, &db);
        hfs.export_to_db(&graph, &mut db, &report);
        assert_eq!(db.get_file_state("dep.h").map(|st| st.size), Some(2));

        fs::write(dir.join("dep.h"), b"v2 longer").expect("rewrite dep.h");
        let (_, fingerprint) = hfs.stat_extra("dep.h").expect("stat dep.h");
        hfs.adopt_dep_state(dep, "dep.h", fingerprint);
        assert_eq!(hfs.db_path_fingerprint(&graph, &db, dep), fingerprint);
        hfs.export_to_db(&graph, &mut db, &report);
        hfs.export_to_db(&graph, &mut db, &report);
        assert_eq!(db.get_file_state("dep.h").map(|st| st.size), Some(9));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn hashfs_sync_digests_every_existing_node() {
        let dir = std::env::temp_dir().join(format!("jonin-hashfs-digest-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("mkdir");

        let mut b = GraphBuilder::new(PathStyle::NATIVE);
        let mut nodes = Vec::new();
        for i in 0..64 {
            let name = format!("f{i}.c");
            fs::write(dir.join(&name), format!("content {i}")).expect("write");
            nodes.push((b.intern_node(&name), Some(format!("content {i}"))));
        }
        nodes.push((b.intern_node("missing.c"), None));
        let graph = b.finish();

        let mut hfs = HashFs::new(dir.clone(), graph.node_count(), true);
        let report = hfs.apply_sync_roots_scoped(&graph, &BuildDb::new(), &[], None);
        assert_eq!(report.state_changed_count, nodes.len());
        for (nid, content) in nodes {
            let expected = content.map(|c| Digest(*blake3::hash(c.as_bytes()).as_bytes()));
            assert_eq!(hfs.node_state(nid).expect("state").digest, expected);
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn hashfs_watchman_delta_only_stats_changed_nodes() {
        let dir = std::env::temp_dir().join(format!("jonin-hashfs-delta-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("mkdir");
        fs::write(dir.join("a.c"), b"int a = 1;").expect("write a.c");
        fs::write(dir.join("b.c"), b"int b = 2;").expect("write b.c");

        let mut b = GraphBuilder::new(PathStyle::NATIVE);
        let a = b.intern_node("a.c");
        let c = b.intern_node("b.c");
        let out = b.intern_node("out");
        b.add_edge(EdgeSpec {
            rule: RuleId::PHONY,
            scope: ScopeId::ROOT,
            pool: PoolId::DEFAULT,
            flags: 0,
            bindings: BindingRange::EMPTY,
            explicit_inputs: &[a, c],
            implicit_inputs: &[],
            order_only_inputs: &[],
            explicit_outputs: &[out],
            implicit_outputs: &[],
            validations: &[],
        })
        .expect("add edge");
        let graph = b.finish();

        let root_str = normalize_root_path(&dir, PathStyle::NATIVE);
        let mut db = BuildDb::new();
        let initial_delta = WatchmanDelta {
            root: root_str.clone(),
            clock: String::from("c:1:1"),
            is_fresh_instance: true,
            changed_paths: Vec::new(),
        };
        let mut fs1 = HashFs::new(dir.clone(), graph.node_count(), false);
        let r1 = fs1.apply_sync(&graph, &db, Some(&initial_delta));
        assert!(!r1.used_watchman_delta);
        assert_eq!(r1.stat_count, 3);
        fs1.export_to_db(&graph, &mut db, &r1);

        fs::write(dir.join("a.c"), b"int a = 99999;").expect("edit a.c");
        let next_delta = WatchmanDelta {
            root: root_str,
            clock: String::from("c:1:2"),
            is_fresh_instance: false,
            changed_paths: vec![String::from("a.c")],
        };
        let mut fs2 = HashFs::new(dir.clone(), graph.node_count(), false);
        let r2 = fs2.apply_sync(&graph, &db, Some(&next_delta));
        assert!(r2.used_watchman_delta);
        assert_eq!(r2.stat_count, 1);
        assert_eq!(fs2.node_state(a).expect("a").size, 14);
        assert_eq!(fs2.node_state(c).expect("b").size, 10);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn hashfs_watchman_multi_root_covers_out_of_tree_sources() {
        let parent = std::env::temp_dir().join(format!("jonin-hashfs-oot-{}", std::process::id()));
        let src_dir = parent.join("src");
        let obj_dir = parent.join("obj");
        let _ = fs::remove_dir_all(&parent);
        fs::create_dir_all(&src_dir).expect("mkdir src");
        fs::create_dir_all(&obj_dir).expect("mkdir obj");

        fs::write(src_dir.join("rel.c"), b"int r = 1;").expect("write rel.c");
        fs::write(src_dir.join("abs.c"), b"int a = 1;").expect("write abs.c");
        fs::write(obj_dir.join("out.o"), b"obj").expect("write out.o");

        let abs_src = normalize_root_path(&src_dir.join("abs.c"), PathStyle::NATIVE);
        let mut b = GraphBuilder::new(PathStyle::NATIVE);
        let rel_node = b.intern_node("../src/rel.c");
        let abs_node = b.intern_node(&abs_src);
        let out_node = b.intern_node("out.o");
        b.add_edge(EdgeSpec {
            rule: RuleId::PHONY,
            scope: ScopeId::ROOT,
            pool: PoolId::DEFAULT,
            flags: 0,
            bindings: BindingRange::EMPTY,
            explicit_inputs: &[rel_node, abs_node],
            implicit_inputs: &[],
            order_only_inputs: &[],
            explicit_outputs: &[out_node],
            implicit_outputs: &[],
            validations: &[],
        })
        .expect("add edge");
        let graph = b.finish();

        let src_root = normalize_root_path(&src_dir, PathStyle::NATIVE);
        let obj_root = normalize_root_path(&obj_dir, PathStyle::NATIVE);
        let mut db = BuildDb::new();
        let initial = vec![
            WatchmanDelta {
                root: obj_root.clone(),
                clock: String::from("c:obj:1"),
                is_fresh_instance: true,
                changed_paths: Vec::new(),
            },
            WatchmanDelta {
                root: src_root.clone(),
                clock: String::from("c:src:1"),
                is_fresh_instance: true,
                changed_paths: Vec::new(),
            },
        ];
        let mut fs1 = HashFs::new(obj_dir.clone(), graph.node_count(), false);
        let r1 = fs1.apply_sync_roots(&graph, &db, &initial);
        assert_eq!(r1.stat_count, 3);
        fs1.export_to_db(&graph, &mut db, &r1);

        // Edit only ../src/rel.c; abs.c and out.o must not be re-statted.
        fs::write(src_dir.join("rel.c"), b"int r = 12345;").expect("edit rel.c");
        let next = vec![
            WatchmanDelta {
                root: obj_root,
                clock: String::from("c:obj:2"),
                is_fresh_instance: false,
                changed_paths: Vec::new(),
            },
            WatchmanDelta {
                root: src_root.clone(),
                clock: String::from("c:src:2"),
                is_fresh_instance: false,
                changed_paths: vec![join_root_rel(&src_root, "rel.c")],
            },
        ];
        let mut fs2 = HashFs::new(obj_dir.clone(), graph.node_count(), false);
        let r2 = fs2.apply_sync_roots(&graph, &db, &next);
        assert!(r2.used_watchman_delta);
        assert_eq!(r2.stat_count, 1);
        assert_eq!(fs2.node_state(rel_node).expect("rel").size, 14);
        assert_eq!(fs2.node_state(abs_node).expect("abs").size, 10);
        assert_eq!(fs2.node_state(out_node).expect("out").size, 3);

        let _ = fs::remove_dir_all(&parent);
    }

    #[test]
    fn hashfs_scoped_sync_limits_stats_and_invalidates_out_of_scope_changes() {
        let dir = std::env::temp_dir().join(format!("jonin-hashfs-scope-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("mkdir");
        fs::write(dir.join("a.c"), b"v1").expect("write a.c");
        fs::write(dir.join("b.c"), b"v1").expect("write b.c");

        let mut b = GraphBuilder::new(PathStyle::NATIVE);
        let a = b.intern_node("a.c");
        let c = b.intern_node("b.c");
        let out_a = b.intern_node("a.o");
        let out_b = b.intern_node("b.o");
        b.add_edge(EdgeSpec {
            rule: RuleId::PHONY,
            scope: ScopeId::ROOT,
            pool: PoolId::DEFAULT,
            flags: 0,
            bindings: BindingRange::EMPTY,
            explicit_inputs: &[a],
            implicit_inputs: &[],
            order_only_inputs: &[],
            explicit_outputs: &[out_a],
            implicit_outputs: &[],
            validations: &[],
        })
        .expect("edge a");
        b.add_edge(EdgeSpec {
            rule: RuleId::PHONY,
            scope: ScopeId::ROOT,
            pool: PoolId::DEFAULT,
            flags: 0,
            bindings: BindingRange::EMPTY,
            explicit_inputs: &[c],
            implicit_inputs: &[],
            order_only_inputs: &[],
            explicit_outputs: &[out_b],
            implicit_outputs: &[],
            validations: &[],
        })
        .expect("edge b");
        let graph = b.finish();

        // Scoped cold sync only stats the wanted nodes, not unrelated graph nodes.
        let mut db = BuildDb::new();
        let scope_a = SyncScope {
            wanted_nodes: &[a, out_a],
            wanted_db_paths: &[],
        };
        let mut fs_cold = HashFs::new(dir.clone(), graph.node_count(), false);
        let r_cold = fs_cold.apply_sync_roots_scoped(&graph, &db, &[], Some(&scope_a));
        assert_eq!(r_cold.stat_count, 2);
        assert_eq!(r_cold.state_changed_count, 2);

        // Full Watchman seed caches all 4 nodes.
        let root_str = normalize_root_path(&dir, PathStyle::NATIVE);
        let seed = WatchmanDelta {
            root: root_str.clone(),
            clock: String::from("c:1:1"),
            is_fresh_instance: true,
            changed_paths: Vec::new(),
        };
        let mut fs_seed = HashFs::new(dir.clone(), graph.node_count(), false);
        let r_seed = fs_seed.apply_sync(&graph, &db, Some(&seed));
        fs_seed.export_to_db(&graph, &mut db, &r_seed);

        // Unchanged rerun produces state_changed_count == 0 even when re-statting.
        let mut fs_unchanged = HashFs::new(dir.clone(), graph.node_count(), false);
        let r_unchanged = fs_unchanged.apply_sync_roots_scoped(&graph, &db, &[], Some(&scope_a));
        assert_eq!(r_unchanged.stat_count, 2);
        assert_eq!(r_unchanged.state_changed_count, 0);

        // Watchman change to out-of-scope b.c during scoped sync of a.o invalidates b.c in db.
        let delta_b = WatchmanDelta {
            root: root_str,
            clock: String::from("c:1:2"),
            is_fresh_instance: false,
            changed_paths: vec![String::from("b.c")],
        };
        let mut fs_scoped = HashFs::new(dir.clone(), graph.node_count(), false);
        let r_scoped = fs_scoped.apply_sync_roots_scoped(
            &graph,
            &db,
            std::slice::from_ref(&delta_b),
            Some(&scope_a),
        );
        assert_eq!(r_scoped.stat_count, 0);
        assert_eq!(r_scoped.invalidated_db_paths.len(), 1);
        fs_scoped.export_to_db(&graph, &mut db, &r_scoped);
        assert!(db.get_file_state("b.c").is_none());
        assert!(db.get_file_state("a.c").is_some());

        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[test]
    fn hashfs_watchman_delta_refreshes_a_dep_recorded_with_a_lowercase_drive() {
        let dir = std::env::temp_dir().join(format!("jonin-hashfs-drive-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("mkdir");
        fs::write(dir.join("dep.h"), b"v1").expect("write dep.h");

        let root = normalize_root_path(&dir, PathStyle::NATIVE);
        let mut dep_path = join_root_rel(&root, "dep.h");
        dep_path[..1].make_ascii_lowercase();

        let graph = GraphBuilder::new(PathStyle::NATIVE).finish();
        let mut db = BuildDb::new();
        let dep = db.intern_path(&dep_path);
        let scope = SyncScope {
            wanted_nodes: &[],
            wanted_db_paths: &[dep],
        };
        let delta = |clock: &str, fresh: bool, changed: Vec<String>| WatchmanDelta {
            root: root.clone(),
            clock: clock.to_owned(),
            is_fresh_instance: fresh,
            changed_paths: changed,
        };

        let mut fs1 = HashFs::new(dir.clone(), graph.node_count(), false);
        let initial = [delta("c:1", true, Vec::new())];
        let r1 = fs1.apply_sync_roots_scoped(&graph, &db, &initial, Some(&scope));
        fs1.export_to_db(&graph, &mut db, &r1);
        assert_eq!(db.get_file_state(&dep_path).map(|st| st.size), Some(2));

        fs::write(dir.join("dep.h"), b"v2 longer").expect("rewrite dep.h");
        let next = [delta("c:2", false, vec![join_root_rel(&root, "dep.h")])];
        for scoped in [true, false] {
            let mut fs2 = HashFs::new(dir.clone(), graph.node_count(), false);
            let r2 = fs2.apply_sync_roots_scoped(&graph, &db, &next, scoped.then_some(&scope));
            assert!(r2.used_watchman_delta);
            assert_eq!(
                fs2.db_path_state(dep).map(|st| st.size),
                Some(9),
                "scoped: {scoped}"
            );
        }

        let _ = fs::remove_dir_all(&dir);
    }
}
