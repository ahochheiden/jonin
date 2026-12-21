pub mod builder;
pub mod events;
pub mod interrupt;
pub mod plan;
pub mod status;

pub use builder::{
    check_manifest_needs_rebuild, guess_parallelism, resolve_state_dir, run_build,
    run_build_with_executor, BuildError, BuildSummary, RunOptions, DEFAULT_CHECKPOINT_INTERVAL,
};
pub use events::{
    format_done_event, format_finish_event, format_plan_event, format_start_event, EventEmitter,
    EventFormat, FinishEvent, StartEvent,
};
pub use jonin_exec::{ActionResult, ActionSpec, DepMode, Executor, LocalExecutor, TaskHandle};
pub use jonin_fs::{
    from_cached, manifests_fresh, query_watchman, stat_path, to_cached, Digest, FileState, FsView,
    HashFs, SyncReport, WatchmanDelta, WatchmanMode,
};
pub use jonin_graph::{
    decode_snapshot, edge_flags, encode_snapshot, read_snapshot, write_snapshot, EdgeId, Graph,
    NodeId, PoolId, RuleId, ScopeId, SnapshotError,
};
pub use jonin_parse::{
    parse_dyndep_bytes, parse_dyndep_file, parse_file, parse_str, DyndepEntry, ParseError,
};
pub use jonin_sched::{
    bucket_for_edge, classify_pressure, compute_critical_path_weights, connect_from_auth,
    create_local_client_from_pool, edge_weight_heuristic, parse_makeflags, sample_system_memory,
    Bucket, EdgeWeighting, JobSlot, JobserverAuth, JobserverClient, JobserverError, JobserverPool,
    MemoryMonitor, MemoryPressure, ReadyScheduler, SystemMemory,
};
pub use jonin_state::{
    compute_build_hash, hash_command, ninja_command_hash, unix_nanos_to_ninja_mtime, BuildDb,
    BuildHash, BuildRecord, CachedFileState, DbError, DbPathId, DepsLogError, LogLoadStatus,
    NinjaDepsLog, NinjaLog, NinjaLogEntry,
};
pub use plan::{compute_plan, BuildPlan, DirtyReason, PlanError};
pub use status::{
    format_status_prefix, render_multiline_frame, ActiveTaskDisplay, ProgressSnapshot,
    StatusPrinter, DEFAULT_NINJA_STATUS, MAX_ACTIVE_LINES,
};

/// Ninja compatible version reported by `--version`.
pub const COMPAT_NINJA_VERSION: &str = "1.14.0";
