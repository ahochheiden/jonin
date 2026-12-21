use std::io;
use std::path::{Path, PathBuf};

use hashbrown::HashMap;
use jonin_graph::{canonicalize_path, Graph, NodeId, PathStyle};
use jonin_state::{BuildDb, CachedFileState};

use crate::stat::{digest_path, stat_batch, stat_path};
use crate::watchman::{
    join_root_rel, normalize_root_path, paths_equal, query_watchman_roots, WatchmanDelta,
    WatchmanMode,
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
}

/// Flat `NodeId` indexed HashFS backed by optional Watchman deltas and rayon parallel `stat`.
pub struct HashFs {
    base_dir: PathBuf,
    node_states: Vec<Option<FileState>>,
    extra_states: HashMap<String, FileState>,
    use_digests: bool,
}

impl HashFs {
    pub fn new(base_dir: PathBuf, node_count: usize, use_digests: bool) -> Self {
        Self {
            base_dir,
            node_states: vec![None; node_count],
            extra_states: HashMap::new(),
            use_digests,
        }
    }

    pub fn node_state(&self, id: NodeId) -> Option<FileState> {
        self.node_states.get(id.0 as usize).copied().flatten()
    }

    pub fn update_node_state(&mut self, id: NodeId, path: &str, mut st: FileState) -> FileState {
        let idx = id.0 as usize;
        if idx >= self.node_states.len() {
            self.node_states.resize(idx + 1, None);
        }
        self.preserve_or_compute_digest(path, self.node_states[idx], &mut st);
        self.node_states[idx] = Some(st);
        st
    }

    pub fn path_state(&self, graph: &Graph, path: &str) -> Option<FileState> {
        if let Some(id) = graph.find_node(path) {
            return self.node_state(id);
        }
        self.extra_states.get(path).copied()
    }

    pub fn stat_extra(&mut self, path: &str) -> io::Result<FileState> {
        if let Some(&st) = self.extra_states.get(path) {
            return Ok(st);
        }
        let full = resolve_path(&self.base_dir, path);
        let mut st = stat_path(&full)?;
        if self.use_digests && st.exists {
            st.digest = digest_path(&full)?;
        }
        self.extra_states.insert(path.to_owned(), st);
        Ok(st)
    }

    /// Synchronize node states against disk using Watchman deltas across the build dir and
    /// discovered source roots when valid, falling back to rayon parallel `stat`.
    pub fn sync(
        &mut self,
        graph: &Graph,
        db: &BuildDb,
        mode: WatchmanMode,
    ) -> Result<SyncReport, watchman_rs_client::Error> {
        let extra_dirs = discover_source_roots(&self.base_dir, graph);
        let saved_clocks = db.all_watchman_clocks();
        let deltas = query_watchman_roots(
            &self.base_dir,
            &extra_dirs,
            &saved_clocks,
            graph.path_style,
            mode,
        )?;
        Ok(self.apply_sync_roots(graph, db, &deltas))
    }

    /// Apply a single pre fetched Watchman delta (directly unit testable without a daemon).
    pub fn apply_sync(
        &mut self,
        graph: &Graph,
        db: &BuildDb,
        delta: Option<&WatchmanDelta>,
    ) -> SyncReport {
        match delta {
            Some(d) => self.apply_sync_roots(graph, db, std::slice::from_ref(d)),
            None => self.apply_sync_roots(graph, db, &[]),
        }
    }

    /// Apply one or more Watchman root deltas covering in tree and out of tree paths.
    pub fn apply_sync_roots(
        &mut self,
        graph: &Graph,
        db: &BuildDb,
        deltas: &[WatchmanDelta],
    ) -> SyncReport {
        self.node_states.resize(graph.node_count(), None);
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
            deltas
                .iter()
                .filter(|d| {
                    !d.is_fresh_instance
                        && db
                            .all_watchman_clocks()
                            .iter()
                            .any(|(r, _)| paths_equal(r, &d.root, style))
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
            let mut matched_in_graph = 0usize;
            let mut has_parent_rel_nodes = false;

            for (n, slot) in self
                .node_states
                .iter_mut()
                .enumerate()
                .take(graph.node_count())
            {
                let nid = NodeId(n as u32);
                let path = graph.node_path(nid);
                let covered = if is_external_path(path) {
                    if path.starts_with("../") || path == ".." {
                        has_parent_rel_nodes = true;
                    }
                    let abs = resolve_canonical_abs(&base_prefix, path, style);
                    valid_roots
                        .iter()
                        .any(|d| is_under_root(&abs, &d.root, style))
                } else {
                    base_covered
                };

                if covered {
                    if let Some(cached) = db.get_file_state(path) {
                        *slot = Some(from_cached(cached));
                        matched_in_graph += 1;
                    } else {
                        to_stat_nodes.push((nid, path));
                    }
                } else {
                    to_stat_nodes.push((nid, path));
                }
            }

            let mut to_stat_extra: Vec<String> = Vec::new();
            let mut has_parent_rel_extra = false;
            if matched_in_graph < db.file_state_count() {
                for (path, cached) in db.iter_file_states() {
                    if graph.find_node(path).is_some() {
                        continue;
                    }
                    let covered = if is_external_path(path) {
                        if path.starts_with("../") || path == ".." {
                            has_parent_rel_extra = true;
                        }
                        let abs = resolve_canonical_abs(&base_prefix, path, style);
                        valid_roots
                            .iter()
                            .any(|d| is_under_root(&abs, &d.root, style))
                    } else {
                        base_covered
                    };
                    if covered {
                        self.extra_states
                            .insert(path.to_owned(), from_cached(cached));
                    } else {
                        to_stat_extra.push(path.to_owned());
                    }
                }
            }

            if report.watchman_changed_count > 0 {
                let parent_node_index: HashMap<String, NodeId> = if has_parent_rel_nodes {
                    let mut map = HashMap::new();
                    for n in 0..graph.node_count() {
                        let nid = NodeId(n as u32);
                        let p = graph.node_path(nid);
                        if p.starts_with("../") || p == ".." {
                            let abs = resolve_canonical_abs(&base_prefix, p, style);
                            map.insert(lookup_key(&abs, style), nid);
                        }
                    }
                    map
                } else {
                    HashMap::new()
                };

                let parent_extra_index: HashMap<String, String> = if has_parent_rel_extra {
                    let mut map = HashMap::new();
                    for p in self.extra_states.keys() {
                        if p.starts_with("../") || p == ".." {
                            let abs = resolve_canonical_abs(&base_prefix, p, style);
                            map.insert(lookup_key(&abs, style), p.clone());
                        }
                    }
                    map
                } else {
                    HashMap::new()
                };

                for delta in &valid_roots {
                    for changed in &delta.changed_paths {
                        let changed_abs = if is_absolute_canonical(changed, style) {
                            normalize_abs_str(changed, style)
                        } else {
                            normalize_abs_str(&join_root_rel(&delta.root, changed), style)
                        };

                        let mut matched_node = None;
                        if let Some(rel) = strip_root_prefix(&changed_abs, &base_prefix, style) {
                            if let Some(nid) = graph.find_node(rel) {
                                matched_node = Some(nid);
                            } else if self.extra_states.contains_key(rel) {
                                to_stat_extra.push(rel.to_owned());
                            }
                        }
                        if matched_node.is_none() {
                            if let Some(nid) = graph.find_node(&changed_abs) {
                                matched_node = Some(nid);
                            } else if self.extra_states.contains_key(&changed_abs) {
                                to_stat_extra.push(changed_abs.clone());
                            }
                        }
                        if matched_node.is_none() && !parent_node_index.is_empty() {
                            let key = lookup_key(&changed_abs, style);
                            if let Some(&nid) = parent_node_index.get(&key) {
                                matched_node = Some(nid);
                            }
                        }
                        if !parent_extra_index.is_empty() {
                            let key = lookup_key(&changed_abs, style);
                            if let Some(orig_key) = parent_extra_index.get(&key) {
                                to_stat_extra.push(orig_key.clone());
                            }
                        }
                        if let Some(nid) = matched_node {
                            to_stat_nodes.push((nid, graph.node_path(nid)));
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
                for ((nid, path), mut st) in to_stat_nodes.into_iter().zip(stats) {
                    self.preserve_or_compute_digest(
                        path,
                        self.node_states[nid.0 as usize],
                        &mut st,
                    );
                    self.node_states[nid.0 as usize] = Some(st);
                }
            }

            if !to_stat_extra.is_empty() {
                to_stat_extra.sort_unstable();
                to_stat_extra.dedup();
                let refs: Vec<&str> = to_stat_extra.iter().map(String::as_str).collect();
                let stats = stat_batch(&self.base_dir, &refs);
                report.stat_count += stats.len();
                for (path, mut st) in to_stat_extra.into_iter().zip(stats) {
                    let prev = self.extra_states.get(&path).copied();
                    self.preserve_or_compute_digest(&path, prev, &mut st);
                    self.extra_states.insert(path, st);
                }
            }

            return report;
        }

        let node_paths: Vec<&str> = (0..graph.node_count())
            .map(|i| graph.node_path(NodeId(i as u32)))
            .collect();
        let node_stats = stat_batch(&self.base_dir, &node_paths);
        report.stat_count += node_stats.len();
        for (i, mut st) in node_stats.into_iter().enumerate() {
            let path = node_paths[i];
            let prev = db.get_file_state(path).map(from_cached);
            self.preserve_or_compute_digest(path, prev, &mut st);
            self.node_states[i] = Some(st);
        }

        let mut extra_paths: Vec<&str> = Vec::new();
        for dep in db.iter_all_discovered_deps() {
            if graph.find_node(dep).is_none() && !self.extra_states.contains_key(dep) {
                extra_paths.push(dep);
            }
        }
        extra_paths.sort_unstable();
        extra_paths.dedup();
        if !extra_paths.is_empty() {
            let extra_stats = stat_batch(&self.base_dir, &extra_paths);
            report.stat_count += extra_stats.len();
            for (path, mut st) in extra_paths.into_iter().zip(extra_stats) {
                let prev = db.get_file_state(path).map(from_cached);
                self.preserve_or_compute_digest(path, prev, &mut st);
                self.extra_states.insert(path.to_owned(), st);
            }
        }

        report
    }

    pub fn export_to_db(&self, graph: &Graph, db: &mut BuildDb, report: &SyncReport) {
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
        for (i, state) in self.node_states.iter().enumerate() {
            if let Some(st) = *state {
                let path = graph.node_path(NodeId(i as u32));
                db.set_file_state(path, to_cached(st));
            }
        }
        for (path, &st) in &self.extra_states {
            db.set_file_state(path, to_cached(st));
        }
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
}
