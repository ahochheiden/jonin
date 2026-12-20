pub mod depfile;
pub mod ninja_deps;
pub mod ninja_log;

use jonin_graph::NodeId;

pub use depfile::{
    parse_depfile, parse_msvc_show_includes, ParsedDepfile, DEFAULT_MSVC_DEPS_PREFIX,
};
pub use ninja_deps::{DepsLogError, DepsRecord, NinjaDepsLog};
pub use ninja_log::{LogLoadStatus, NinjaLog, NinjaLogEntry};

/// Hash of `(expanded_command, input_states, discovered_dep_states)` (`n2` style verification).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct BuildHash(pub u64);

#[derive(Debug, Clone, Default)]
pub struct BuildRecord {
    pub hash: BuildHash,
    pub discovered_deps: Vec<NodeId>,
    pub duration_ms: u32,
    pub peak_rss_bytes: u64,
}

#[derive(Debug, Default)]
pub struct BuildDb {
    pub watchman_clock: Option<String>,
}

impl BuildDb {
    pub fn new() -> Self {
        Self::default()
    }
}
