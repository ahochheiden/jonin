use std::io;
use std::path::{Path, PathBuf};

use hashbrown::HashMap;
use jonin_graph::{Graph, NodeId};
use jonin_state::{BuildDb, CachedFileState};

use crate::stat::{digest_path, stat_batch, stat_path};
use crate::watchman::{query_watchman, WatchmanDelta, WatchmanMode};
use crate::{Digest, FileState, FsView};

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SyncReport {
    pub used_watchman_delta: bool,
    pub watchman_root: Option<String>,
    pub pre_build_clock: Option<String>,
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

    /// Synchronize node states against disk using Watchman deltas when valid,
    /// falling back to rayon parallel `stat`.
    pub fn sync(
        &mut self,
        graph: &Graph,
        db: &BuildDb,
        mode: WatchmanMode,
    ) -> Result<SyncReport, watchman_rs_client::Error> {
        let delta = query_watchman(
            &self.base_dir,
            db.watchman_root.as_deref(),
            db.watchman_clock.as_deref(),
            graph.path_style,
            mode,
        )?;
        Ok(self.apply_sync(graph, db, delta.as_ref()))
    }

    /// Apply a pre-fetched Watchman delta (also directly unit-testable without a daemon).
    pub fn apply_sync(
        &mut self,
        graph: &Graph,
        db: &BuildDb,
        delta: Option<&WatchmanDelta>,
    ) -> SyncReport {
        self.node_states.resize(graph.node_count(), None);

        let mut report = SyncReport {
            watchman_root: delta.map(|d| d.root.clone()),
            pre_build_clock: delta.map(|d| d.clock.clone()),
            ..SyncReport::default()
        };

        let can_use_delta = delta.is_some_and(|d| {
            !d.is_fresh_instance
                && db.watchman_root.as_deref() == Some(d.root.as_str())
                && db.watchman_clock.is_some()
                && db.has_file_states()
        });

        if can_use_delta {
            let delta = delta.expect("checked is_some");
            report.used_watchman_delta = true;
            report.watchman_changed_count = delta.changed_paths.len();

            let mut to_stat_nodes: Vec<(NodeId, &str)> = Vec::new();
            let mut matched_in_graph = 0usize;
            for (n, slot) in self
                .node_states
                .iter_mut()
                .enumerate()
                .take(graph.node_count())
            {
                let nid = NodeId(n as u32);
                let path = graph.node_path(nid);
                if is_external_path(path) {
                    to_stat_nodes.push((nid, path));
                } else if let Some(cached) = db.get_file_state(path) {
                    *slot = Some(from_cached(cached));
                    matched_in_graph += 1;
                } else {
                    to_stat_nodes.push((nid, path));
                }
            }

            if matched_in_graph < db.file_state_count() {
                for (path, cached) in db.iter_file_states() {
                    if graph.find_node(path).is_none() && !is_external_path(path) {
                        self.extra_states
                            .insert(path.to_owned(), from_cached(cached));
                    }
                }
            }

            let mut to_stat_extra: Vec<String> = Vec::new();
            for changed in &delta.changed_paths {
                if let Some(nid) = graph.find_node(changed) {
                    to_stat_nodes.push((nid, graph.node_path(nid)));
                } else if db.get_file_state(changed).is_some() {
                    to_stat_extra.push(changed.clone());
                }
            }

            if !to_stat_nodes.is_empty() {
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
        if let Some(root) = &report.watchman_root {
            db.watchman_root = Some(root.clone());
        }
        if let Some(clock) = &report.pre_build_clock {
            db.watchman_clock = Some(clock.clone());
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

fn is_external_path(path: &str) -> bool {
    path.starts_with('/')
        || path.starts_with("../")
        || path == ".."
        || (path.len() >= 2
            && path.as_bytes()[0].is_ascii_alphabetic()
            && path.as_bytes()[1] == b':')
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

        let mut db = BuildDb::new();
        let initial_delta = WatchmanDelta {
            root: dir.to_string_lossy().into_owned(),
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
            root: dir.to_string_lossy().into_owned(),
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
}
