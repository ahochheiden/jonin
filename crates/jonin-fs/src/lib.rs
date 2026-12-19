use std::io;

use jonin_graph::NodeId;

/// Content digest (blake3 locally, sha256 when REAPI is enabled).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Digest(pub [u8; 32]);

/// Cached filesystem metadata and optional content digest for a node.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct FileState {
    pub exists: bool,
    pub mtime_nanos: i64,
    pub size: u64,
    pub digest: Option<Digest>,
}

/// Abstract filesystem/HashFS seam used by dirty checking, caching, and future REAPI.
pub trait FsView {
    fn stat(&mut self, node: NodeId, path: &str) -> io::Result<FileState>;
    fn digest(&mut self, node: NodeId, path: &str) -> io::Result<Option<Digest>>;
}
