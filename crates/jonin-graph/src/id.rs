use std::num::NonZeroU32;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct NodeId(pub u32);

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct EdgeId(pub u32);

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RuleId(pub u16);

impl RuleId {
    pub const PHONY: Self = Self(0);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PoolId(pub u16);

impl PoolId {
    pub const DEFAULT: Self = Self(0);
    pub const CONSOLE: Self = Self(1);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ScopeId(pub u32);

impl ScopeId {
    pub const ROOT: Self = Self(0);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct VarId(pub u32);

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

pub mod node_flags {
    pub const DIRTY: u8 = 1 << 0;
    pub const WANTED: u8 = 1 << 1;
    pub const STAT_DONE: u8 = 1 << 2;
    pub const WATCHED: u8 = 1 << 3;
    pub const MISSING: u8 = 1 << 4;
    pub const PHONY: u8 = 1 << 5;
}

pub mod edge_flags {
    pub const DIRTY: u8 = 1 << 0;
    pub const WANTED: u8 = 1 << 1;
    pub const RESTAT: u8 = 1 << 2;
    pub const GENERATOR: u8 = 1 << 3;
    pub const CONSOLE: u8 = 1 << 4;
    pub const PHONY: u8 = 1 << 5;
    pub const HAS_DYNDEP: u8 = 1 << 6;
    pub const HAS_DEPS: u8 = 1 << 7;
}
