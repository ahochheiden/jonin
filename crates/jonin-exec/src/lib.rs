use std::io;
use std::time::Duration;

use jonin_fs::FileState;
use jonin_graph::{EdgeId, NodeId, PoolId};

/// Handle identifying an in-flight action inside an [`Executor`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TaskHandle(pub u64);

/// Self-contained specification of a build action passed across the [`Executor`] boundary.
#[derive(Debug, Clone)]
pub struct ActionSpec {
    pub edge: EdgeId,
    pub command: String,
    pub pool: PoolId,
    pub inputs: Vec<NodeId>,
    pub outputs: Vec<NodeId>,
    pub restat: bool,
}

/// Completed execution output returned by an [`Executor`].
#[derive(Debug, Clone)]
pub struct ActionResult {
    pub edge: EdgeId,
    pub exit_code: i32,
    pub output: Vec<u8>,
    pub discovered_deps: Vec<String>,
    pub output_states: Vec<(NodeId, FileState)>,
    pub duration: Duration,
    pub peak_rss_bytes: u64,
}

/// Synchronous execution seam (implemented locally today; wraps CAS or REAPI later).
pub trait Executor {
    fn submit(&mut self, action: ActionSpec) -> io::Result<TaskHandle>;
    fn poll_completed(&mut self, timeout: Option<Duration>) -> io::Result<Vec<ActionResult>>;
    fn cancel(&mut self, handle: TaskHandle) -> io::Result<()>;
}
