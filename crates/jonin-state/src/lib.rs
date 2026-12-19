use jonin_graph::NodeId;

/// Hash of `(expanded_command, input_states, discovered_dep_states)` (`n2`-style verification).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct BuildHash(pub u64);

/// Recorded metadata for a previously executed build edge.
#[derive(Debug, Clone, Default)]
pub struct BuildRecord {
    pub hash: BuildHash,
    pub discovered_deps: Vec<NodeId>,
    pub duration_ms: u32,
    pub peak_rss_bytes: u64,
}

/// Persistent build state (build hashes, discovered deps, and Watchman clock).
#[derive(Debug, Default)]
pub struct BuildDb {
    pub watchman_clock: Option<String>,
}

impl BuildDb {
    pub fn new() -> Self {
        Self::default()
    }
}
