use std::num::NonZeroU32;

/// Dense identifier for a file or phony node in [`Graph`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct NodeId(pub u32);

/// Dense identifier for a build edge in [`Graph`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct EdgeId(pub u32);

/// Dense identifier for a rule definition in [`Graph`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RuleId(pub u16);

/// Dense identifier for a pool definition in [`Graph`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PoolId(pub u16);

/// Compact 4-byte optional [`EdgeId`] stored as `edge_id + 1`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct OptionalEdgeId(Option<NonZeroU32>);

impl OptionalEdgeId {
    pub const NONE: Self = Self(None);

    pub fn some(edge: EdgeId) -> Self {
        let shifted = edge
            .0
            .checked_add(1)
            .expect("edge count exceeds u32::MAX - 1");
        Self(NonZeroU32::new(shifted))
    }

    pub fn get(self) -> Option<EdgeId> {
        self.0.map(|id| EdgeId(id.get() - 1))
    }
}

/// Bitflags stored per node in [`Graph::node_flags`].
pub mod node_flags {
    pub const DIRTY: u8 = 1 << 0;
    pub const WANTED: u8 = 1 << 1;
    pub const STAT_DONE: u8 = 1 << 2;
    pub const WATCHED: u8 = 1 << 3;
    pub const MISSING: u8 = 1 << 4;
    pub const PHONY: u8 = 1 << 5;
}

/// Bitflags stored per edge in [`Graph::edge_flags`].
pub mod edge_flags {
    pub const DIRTY: u8 = 1 << 0;
    pub const WANTED: u8 = 1 << 1;
    pub const RESTAT: u8 = 1 << 2;
    pub const GENERATOR: u8 = 1 << 3;
    pub const CONSOLE: u8 = 1 << 4;
    pub const PHONY: u8 = 1 << 5;
    pub const HAS_DYNDEP: u8 = 1 << 6;
}

/// Flat Structure-of-Arrays (SoA) and Compressed Sparse Row (CSR) build graph.
#[derive(Debug, Default)]
pub struct Graph {
    // Flat string arena for normalized node paths (`watchman-rs` FileTable pattern).
    path_bytes: Vec<u8>,
    path_ends: Vec<u32>,

    // Hot node columns indexed by `NodeId`.
    pub node_in_edge: Vec<OptionalEdgeId>,
    pub node_flags: Vec<u8>,
    pub node_out_offsets: Vec<u32>,
    pub node_out_edges: Vec<EdgeId>,

    // Hot edge columns indexed by `EdgeId`.
    pub edge_weight: Vec<i64>,
    pub edge_remaining_deps: Vec<u32>,
    pub edge_pool: Vec<PoolId>,
    pub edge_flags: Vec<u8>,
    pub edge_in_offsets: Vec<u32>,
    pub edge_inputs: Vec<NodeId>,
    pub edge_out_offsets: Vec<u32>,
    pub edge_outputs: Vec<NodeId>,
}

impl Graph {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn node_count(&self) -> usize {
        self.path_ends.len()
    }

    pub fn edge_count(&self) -> usize {
        self.edge_flags.len()
    }

    /// Append a new node path to the flat string arena.
    pub fn push_node(&mut self, path: &str) -> NodeId {
        let id = NodeId(self.path_ends.len() as u32);
        self.path_bytes.extend_from_slice(path.as_bytes());
        self.path_ends.push(self.path_bytes.len() as u32);
        self.node_in_edge.push(OptionalEdgeId::NONE);
        self.node_flags.push(0);
        id
    }

    /// Borrow the stored path for `id` directly from the flat string arena.
    pub fn node_path(&self, id: NodeId) -> &str {
        let index = id.0 as usize;
        let start = index
            .checked_sub(1)
            .map_or(0, |prev| self.path_ends[prev] as usize);
        let end = self.path_ends[index] as usize;
        std::str::from_utf8(&self.path_bytes[start..end]).expect("node paths are valid UTF-8")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arena_stores_and_retrieves_paths() {
        let mut graph = Graph::new();
        let a = graph.push_node("src/main.cpp");
        let b = graph.push_node("obj/main.o");

        assert_eq!(graph.node_count(), 2);
        assert_eq!(graph.node_path(a), "src/main.cpp");
        assert_eq!(graph.node_path(b), "obj/main.o");
        assert_eq!(OptionalEdgeId::some(EdgeId(0)).get(), Some(EdgeId(0)));
        assert_eq!(OptionalEdgeId::NONE.get(), None);
    }
}
