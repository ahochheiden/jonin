pub mod plan;

use std::path::PathBuf;

pub use jonin_exec::{ActionResult, ActionSpec, Executor, TaskHandle};
pub use jonin_fs::{
    from_cached, manifests_fresh, stat_path, to_cached, Digest, FileState, FsView, HashFs,
    SyncReport, WatchmanDelta, WatchmanMode,
};
pub use jonin_graph::{
    decode_snapshot, encode_snapshot, read_snapshot, write_snapshot, EdgeId, Graph, NodeId, PoolId,
    RuleId, ScopeId, SnapshotError,
};
pub use jonin_parse::{parse_file, parse_str, ParseError};
pub use jonin_sched::{
    compute_critical_path_weights, connect_from_auth, create_local_client_from_pool,
    edge_weight_heuristic, parse_makeflags, Bucket, JobSlot, JobserverAuth, JobserverClient,
    JobserverError, JobserverPool, MemoryPressure, ReadyScheduler,
};
pub use jonin_state::{
    compute_build_hash, hash_command, BuildDb, BuildHash, BuildRecord, CachedFileState, DbError,
    DepsLogError, LogLoadStatus, NinjaDepsLog, NinjaLog, NinjaLogEntry,
};
pub use plan::{compute_plan, BuildPlan, DirtyReason, PlanError};

/// Ninja compatible version reported by `--version`.
pub const COMPAT_NINJA_VERSION: &str = "1.14.0";

#[derive(Debug, Clone)]
pub struct BuildOptions {
    pub chdir: Option<PathBuf>,
    pub manifest: PathBuf,
    pub jobs: Option<usize>,
    pub dry_run: bool,
    pub keep_going: usize,
    pub watchman: WatchmanMode,
    pub use_digests: bool,
}

impl Default for BuildOptions {
    fn default() -> Self {
        Self {
            chdir: None,
            manifest: PathBuf::from("build.ninja"),
            jobs: None,
            dry_run: false,
            keep_going: 1,
            watchman: WatchmanMode::Auto,
            use_digests: false,
        }
    }
}
