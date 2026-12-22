pub mod hashfs;
pub mod stat;
pub mod watchman;

use std::io;

use jonin_graph::NodeId;

pub use hashfs::{
    from_cached, manifests_fresh, to_cached, ExtraStates, HashFs, SyncReport, SyncScope,
};
pub use stat::{digest_path, stat_batch, stat_path};
pub use watchman::{query_watchman, WatchmanDelta, WatchmanError, WatchmanMode};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Digest(pub [u8; 32]);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct FileState {
    pub exists: bool,
    pub mtime_nanos: i64,
    pub size: u64,
    pub digest: Option<Digest>,
}

pub trait FsView {
    fn stat(&mut self, node: NodeId, path: &str) -> io::Result<FileState>;
    fn digest(&mut self, node: NodeId, path: &str) -> io::Result<Option<Digest>>;
}
