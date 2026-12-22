pub mod local;

use std::io;
use std::path::PathBuf;
use std::time::Duration;

use std::sync::Arc;

use jonin_fs::{ExtraStates, FileState};
use jonin_graph::{EdgeId, NodeId, PathStyle, PoolId};

pub use local::LocalExecutor;

pub const EXIT_INTERRUPTED: i32 = 130;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TaskHandle(pub u64);

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum DepMode {
    #[default]
    None,
    Gcc {
        depfile: String,
        keep_depfile: bool,
    },
    Msvc {
        prefix: Option<String>,
    },
}

#[derive(Debug, Clone)]
pub struct ActionSpec {
    pub edge: EdgeId,
    pub command: String,
    pub working_dir: PathBuf,
    pub pool: PoolId,
    pub is_console: bool,
    pub outputs: Vec<(NodeId, String)>,
    pub rspfile: Option<(String, String)>,
    pub keep_rsp: bool,
    pub dep_mode: DepMode,
    pub restat: bool,
    pub env_overrides: Vec<(String, String)>,
    pub path_style: PathStyle,
    pub digest_outputs: bool,
    pub dep_states: Option<Arc<ExtraStates>>,
}

#[derive(Debug, Clone)]
pub struct ActionResult {
    pub edge: EdgeId,
    pub exit_code: i32,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub discovered_deps: Vec<String>,
    pub dep_fingerprints: Vec<u64>,
    pub output_states: Vec<(NodeId, FileState)>,
    pub duration: Duration,
    pub peak_rss_bytes: u64,
}

pub trait Executor {
    fn submit(&mut self, action: ActionSpec) -> io::Result<TaskHandle>;
    fn poll_completed(&mut self, timeout: Option<Duration>) -> io::Result<Vec<ActionResult>>;
    fn waker(&self) -> Box<dyn Fn() + Send>;
    fn cancel(&mut self, handle: TaskHandle) -> io::Result<()>;
}
