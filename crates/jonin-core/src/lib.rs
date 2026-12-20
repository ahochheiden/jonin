use std::path::PathBuf;

pub use jonin_exec::{ActionResult, ActionSpec, Executor, TaskHandle};
pub use jonin_fs::{Digest, FileState, FsView};
pub use jonin_graph::{
    decode_snapshot, encode_snapshot, read_snapshot, write_snapshot, EdgeId, Graph, NodeId, PoolId,
    RuleId, ScopeId, SnapshotError,
};
pub use jonin_parse::{parse_file, parse_str, ParseError};
pub use jonin_sched::{Bucket, MemoryPressure, Scheduler};
pub use jonin_state::{BuildDb, BuildHash, BuildRecord};

/// Ninja compatible version reported by `--version`.
pub const COMPAT_NINJA_VERSION: &str = "1.14.0";

#[derive(Debug, Clone)]
pub struct BuildOptions {
    pub chdir: Option<PathBuf>,
    pub manifest: PathBuf,
    pub jobs: Option<usize>,
    pub dry_run: bool,
    pub keep_going: usize,
}

impl Default for BuildOptions {
    fn default() -> Self {
        Self {
            chdir: None,
            manifest: PathBuf::from("build.ninja"),
            jobs: None,
            dry_run: false,
            keep_going: 1,
        }
    }
}
