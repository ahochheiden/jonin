use std::borrow::Cow;
use std::collections::VecDeque;
use std::fs;
use std::io::{self, Read as _};
use std::path::{Path, PathBuf};
use std::process::{ChildStderr, Command, ExitStatus, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use jonin_fs::{digest_path, stat_path};
use jonin_graph::canonicalize_path;
use jonin_state::{file_fingerprint, parse_depfile, parse_msvc_show_includes, CachedFileState};

use crate::{ActionResult, ActionSpec, DepMode, Executor, TaskHandle, EXIT_INTERRUPTED};

#[derive(Default)]
struct WorkQueue {
    state: Mutex<WorkState>,
    wake: Condvar,
}

#[derive(Default)]
struct WorkState {
    queue: VecDeque<ActionSpec>,
    closed: bool,
}

/// Synchronous local subprocess executor backed by a pool of OS threads that grows to the
/// number of concurrent tasks, and a completion channel (zero async runtime overhead).
pub struct LocalExecutor {
    next_id: u64,
    in_flight: usize,
    workers: usize,
    work: Arc<WorkQueue>,
    tx: Sender<Option<ActionResult>>,
    rx: Receiver<Option<ActionResult>>,
    #[cfg(windows)]
    job: Option<WinJobObject>,
}

impl Default for LocalExecutor {
    fn default() -> Self {
        Self::new()
    }
}

impl LocalExecutor {
    pub fn new() -> Self {
        let (tx, rx) = mpsc::channel();
        Self {
            next_id: 1,
            in_flight: 0,
            workers: 0,
            work: Arc::default(),
            tx,
            rx,
            #[cfg(windows)]
            job: WinJobObject::new(
                JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_BREAKAWAY_OK,
            ),
        }
    }

    pub fn in_flight(&self) -> usize {
        self.in_flight
    }

    fn lock_work(&self) -> MutexGuard<'_, WorkState> {
        self.work
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn job_raw(&self) -> usize {
        #[cfg(windows)]
        {
            self.job.as_ref().map_or(0, |j| j.raw)
        }
        #[cfg(not(windows))]
        {
            0
        }
    }
}

impl Executor for LocalExecutor {
    fn submit(&mut self, action: ActionSpec) -> io::Result<TaskHandle> {
        let handle = TaskHandle(self.next_id);
        self.next_id += 1;
        self.in_flight += 1;
        let job_raw = self.job_raw();

        if action.is_console {
            let result = execute_one(&action, job_raw, None);
            let _ = self.tx.send(Some(result));
            return Ok(handle);
        }

        let edge = action.edge;
        self.lock_work().queue.push_back(action);
        if self.workers >= self.in_flight {
            self.work.wake.notify_one();
            return Ok(handle);
        }

        let work = Arc::clone(&self.work);
        let tx = self.tx.clone();
        let spawned = thread::Builder::new()
            .name(format!("jonin-exec-{}", self.workers + 1))
            .spawn(move || run_worker(&work, &tx, job_raw));
        match spawned {
            Ok(_) => self.workers += 1,
            Err(err) if self.workers == 0 => {
                self.lock_work().queue.retain(|queued| queued.edge != edge);
                self.in_flight -= 1;
                return Err(err);
            }
            Err(_) => self.work.wake.notify_one(),
        }

        Ok(handle)
    }

    fn poll_completed(&mut self, timeout: Option<Duration>) -> io::Result<Vec<ActionResult>> {
        if self.in_flight == 0 {
            return Ok(Vec::new());
        }

        let first = match timeout {
            Some(dur) => match self.rx.recv_timeout(dur) {
                Ok(res) => Some(res),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(io::Error::new(
                        io::ErrorKind::BrokenPipe,
                        "executor channel closed",
                    ));
                }
            },
            None => match self.rx.recv() {
                Ok(res) => Some(res),
                Err(_) => {
                    return Err(io::Error::new(
                        io::ErrorKind::BrokenPipe,
                        "executor channel closed",
                    ));
                }
            },
        };

        let mut results = Vec::new();
        let mut next = first;
        while let Some(message) = next {
            if let Some(res) = message {
                self.in_flight -= 1;
                results.push(res);
            }
            next = self.rx.try_recv().ok();
        }
        Ok(results)
    }

    fn waker(&self) -> Box<dyn Fn() + Send> {
        let tx = self.tx.clone();
        Box::new(move || {
            let _ = tx.send(None);
        })
    }

    fn cancel(&mut self, _handle: TaskHandle) -> io::Result<()> {
        Ok(())
    }
}

impl Drop for LocalExecutor {
    fn drop(&mut self) {
        let mut state = self.lock_work();
        state.closed = true;
        state.queue.clear();
        drop(state);
        self.work.wake.notify_all();
    }
}

struct StderrDrain {
    pipes: Sender<ChildStderr>,
    output: Receiver<Vec<u8>>,
}

impl StderrDrain {
    fn spawn() -> Option<Self> {
        let (pipes, pipe_rx) = mpsc::channel::<ChildStderr>();
        let (output_tx, output) = mpsc::channel();
        thread::Builder::new()
            .name(String::from("jonin-exec-stderr"))
            .spawn(move || {
                for mut pipe in pipe_rx {
                    let mut buf = Vec::new();
                    let _ = pipe.read_to_end(&mut buf);
                    if output_tx.send(buf).is_err() {
                        break;
                    }
                }
            })
            .ok()?;
        Some(Self { pipes, output })
    }
}

fn run_worker(work: &WorkQueue, tx: &Sender<Option<ActionResult>>, job_raw: usize) {
    let drain = StderrDrain::spawn();
    loop {
        let action = {
            let mut state = work.state.lock().unwrap_or_else(PoisonError::into_inner);
            loop {
                if let Some(action) = state.queue.pop_front() {
                    break action;
                }
                if state.closed {
                    return;
                }
                state = work
                    .wake
                    .wait(state)
                    .unwrap_or_else(PoisonError::into_inner);
            }
        };
        let _ = tx.send(Some(execute_one(&action, job_raw, drain.as_ref())));
    }
}

fn execute_one(spec: &ActionSpec, job_raw: usize, drain: Option<&StderrDrain>) -> ActionResult {
    let start = Instant::now();

    for (_, out_path) in &spec.outputs {
        let full = resolve_path(&spec.working_dir, out_path);
        if let Some(parent) = full.parent() {
            if !parent.as_os_str().is_empty() && !parent.is_dir() {
                let _ = fs::create_dir_all(parent);
            }
        }
    }

    if let Some((rsp_path, content)) = &spec.rspfile {
        let full = resolve_path(&spec.working_dir, rsp_path);
        if let Some(parent) = full.parent() {
            if !parent.as_os_str().is_empty() {
                let _ = fs::create_dir_all(parent);
            }
        }
        if let Err(err) = fs::write(&full, content.as_bytes()) {
            return ActionResult {
                edge: spec.edge,
                exit_code: 1,
                stdout: Vec::new(),
                stderr: format!("failed to write rspfile '{rsp_path}': {err}\n").into_bytes(),
                discovered_deps: Vec::new(),
                dep_fingerprints: Vec::new(),
                output_states: Vec::new(),
                duration: start.elapsed(),
                peak_rss_bytes: 0,
            };
        }
    }

    let mut cmd = build_shell_command(&spec.command);
    cmd.current_dir(&spec.working_dir);
    for (k, v) in &spec.env_overrides {
        cmd.env(k, v);
    }

    let (mut exit_code, mut stdout, mut stderr, peak_rss_bytes) =
        run_command_with_rss(&mut cmd, &spec.command, spec.is_console, job_raw, drain);

    let mut discovered_deps = Vec::new();
    if exit_code == 0 {
        if let Some((rsp_path, _)) = &spec.rspfile {
            if !spec.keep_rsp {
                let _ = fs::remove_file(resolve_path(&spec.working_dir, rsp_path));
            }
        }

        match &spec.dep_mode {
            DepMode::None => {}
            DepMode::Gcc {
                depfile,
                keep_depfile,
            } => {
                let full = resolve_path(&spec.working_dir, depfile);
                if let Ok(text) = fs::read_to_string(&full) {
                    match parse_depfile(&text) {
                        Ok(parsed) => discovered_deps = parsed.inputs,
                        Err(_) if text.trim().is_empty() => {}
                        Err(err) => {
                            exit_code = 1;
                            stderr.extend_from_slice(
                                format!("jonin: error: {depfile}: {err}\n").as_bytes(),
                            );
                        }
                    }
                    if !keep_depfile {
                        let _ = fs::remove_file(&full);
                    }
                }
            }
            DepMode::Msvc { prefix } => {
                if !stdout.is_empty() {
                    let text = String::from_utf8_lossy(&stdout);
                    let (filtered, includes) = parse_msvc_show_includes(&text, prefix.as_deref());
                    discovered_deps.extend(includes);
                    stdout = filtered.into_bytes();
                }
                if !stderr.is_empty() {
                    let text = String::from_utf8_lossy(&stderr);
                    let (filtered, includes) = parse_msvc_show_includes(&text, prefix.as_deref());
                    discovered_deps.extend(includes);
                    stderr = filtered.into_bytes();
                }
            }
        }
    }

    let mut dep_fingerprints = Vec::new();
    for dep in &mut discovered_deps {
        if let Cow::Owned(canon) = canonicalize_path(dep, spec.path_style) {
            *dep = canon;
        }
        if let Some(states) = &spec.dep_states {
            dep_fingerprints.push(states.get_or_stat(dep).map_or_else(
                |_| file_fingerprint(dep, CachedFileState::default()),
                |(_, fingerprint)| fingerprint,
            ));
        }
    }

    let mut output_states = Vec::with_capacity(spec.outputs.len());
    if exit_code == 0 {
        for &(nid, ref out_path) in &spec.outputs {
            let full = resolve_path(&spec.working_dir, out_path);
            let mut st = stat_path(&full).unwrap_or_default();
            if spec.digest_outputs && st.exists {
                st.digest = digest_path(&full).unwrap_or_default();
            }
            output_states.push((nid, st));
        }
    }

    ActionResult {
        edge: spec.edge,
        exit_code,
        stdout,
        stderr,
        discovered_deps,
        dep_fingerprints,
        output_states,
        duration: start.elapsed(),
        peak_rss_bytes,
    }
}

fn run_command_with_rss(
    cmd: &mut Command,
    command_text: &str,
    is_console: bool,
    job_raw: usize,
    drain: Option<&StderrDrain>,
) -> (i32, Vec<u8>, Vec<u8>, u64) {
    if is_console {
        cmd.stdin(Stdio::inherit())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit());
    } else {
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
    }

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(err) => {
            return (
                1,
                Vec::new(),
                format!("failed to spawn command '{command_text}': {err}\n").into_bytes(),
                0,
            );
        }
    };

    #[cfg(windows)]
    let edge_job = {
        assign_child_to_job(job_raw, &child);
        let edge_job = WinJobObject::new(0);
        if let Some(job) = &edge_job {
            assign_child_to_job(job.raw, &child);
        }
        edge_job
    };
    #[cfg(not(windows))]
    let _ = job_raw;

    let (out_bytes, err_bytes) = if is_console {
        (Vec::new(), Vec::new())
    } else {
        let mut stdout = child.stdout.take();
        let mut read_stdout = move || {
            let mut buf = Vec::new();
            if let Some(ref mut r) = stdout {
                let _ = r.read_to_end(&mut buf);
            }
            buf
        };
        let mut stderr = child.stderr.take();
        let draining = drain.filter(|drain| match stderr.take() {
            Some(pipe) => match drain.pipes.send(pipe) {
                Ok(()) => true,
                Err(unsent) => {
                    stderr = Some(unsent.0);
                    false
                }
            },
            None => false,
        });
        if let Some(drain) = draining {
            let out_buf = read_stdout();
            (out_buf, drain.output.recv().unwrap_or_default())
        } else {
            thread::scope(|s| {
                let err_handle = s.spawn(move || {
                    let mut buf = Vec::new();
                    if let Some(ref mut r) = stderr {
                        let _ = r.read_to_end(&mut buf);
                    }
                    buf
                });
                let out_buf = read_stdout();
                let err_buf = err_handle.join().unwrap_or_default();
                (out_buf, err_buf)
            })
        }
    };

    let exit_code = match child.wait() {
        Ok(status) => exit_code_of(status),
        Err(err) => {
            return (
                1,
                out_bytes,
                format!("failed to wait on command '{command_text}': {err}\n").into_bytes(),
                0,
            );
        }
    };
    #[cfg(windows)]
    let peak_rss = edge_job
        .map(|job| job.peak_memory())
        .filter(|&peak| peak > 0)
        .unwrap_or_else(|| query_child_peak_rss(&child));
    #[cfg(not(windows))]
    let peak_rss = query_child_peak_rss(&child);
    (exit_code, out_bytes, err_bytes, peak_rss)
}

fn exit_code_of(status: ExitStatus) -> i32 {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt as _;
        if matches!(status.signal(), Some(1 | 2 | 15)) {
            return EXIT_INTERRUPTED;
        }
    }
    match status.code() {
        Some(code) if cfg!(windows) && code as u32 == 0xC000_013A => EXIT_INTERRUPTED,
        Some(code) => code,
        None => 1,
    }
}

#[cfg(windows)]
struct WinJobObject {
    raw: usize,
}

#[cfg(windows)]
const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS: u32 = 9;
#[cfg(windows)]
const JOB_OBJECT_LIMIT_BREAKAWAY_OK: u32 = 0x0000_0800;
#[cfg(windows)]
const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x0000_2000;

#[cfg(windows)]
#[repr(C)]
#[derive(Default)]
struct JobObjectBasicLimitInformation {
    per_process_user_time_limit: i64,
    per_job_user_time_limit: i64,
    limit_flags: u32,
    minimum_working_set_size: usize,
    maximum_working_set_size: usize,
    active_process_limit: u32,
    affinity: usize,
    priority_class: u32,
    scheduling_class: u32,
}

#[cfg(windows)]
#[repr(C)]
#[derive(Default)]
struct JobObjectExtendedLimitInformation {
    basic: JobObjectBasicLimitInformation,
    io_counters: [u64; 6],
    process_memory_limit: usize,
    job_memory_limit: usize,
    peak_process_memory_used: usize,
    peak_job_memory_used: usize,
}

#[cfg(windows)]
impl WinJobObject {
    fn new(limit_flags: u32) -> Option<Self> {
        use std::ffi::c_void;
        use std::mem::size_of;
        use std::ptr::null_mut;

        extern "system" {
            fn CreateJobObjectW(security_attrs: *mut c_void, name: *const u16) -> *mut c_void;
            fn SetInformationJobObject(
                job: *mut c_void,
                info_class: u32,
                info: *const c_void,
                info_len: u32,
            ) -> i32;
        }

        // SAFETY: creating an unnamed Job Object has no preconditions.
        let handle = unsafe { CreateJobObjectW(null_mut(), std::ptr::null()) };
        if handle.is_null() {
            return None;
        }
        let job = Self {
            raw: handle as usize,
        };
        if limit_flags != 0 {
            let mut info = JobObjectExtendedLimitInformation::default();
            info.basic.limit_flags = limit_flags;
            // SAFETY: `handle` is a live Job Object and `info` is passed with its exact size.
            let ok = unsafe {
                SetInformationJobObject(
                    handle,
                    JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS,
                    (&raw const info).cast::<c_void>(),
                    size_of::<JobObjectExtendedLimitInformation>() as u32,
                )
            };
            if ok == 0 {
                return None;
            }
        }
        Some(job)
    }

    fn peak_memory(&self) -> u64 {
        use std::ffi::c_void;
        use std::mem::size_of;
        use std::ptr::null_mut;

        extern "system" {
            fn QueryInformationJobObject(
                job: *mut c_void,
                info_class: u32,
                info: *mut c_void,
                info_len: u32,
                return_len: *mut u32,
            ) -> i32;
        }

        let mut info = JobObjectExtendedLimitInformation::default();
        // SAFETY: `self.raw` is a live Job Object and `info` is passed with its exact size.
        let ok = unsafe {
            QueryInformationJobObject(
                self.raw as *mut c_void,
                JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS,
                (&raw mut info).cast::<c_void>(),
                size_of::<JobObjectExtendedLimitInformation>() as u32,
                null_mut(),
            )
        };
        if ok != 0 {
            info.peak_job_memory_used as u64
        } else {
            0
        }
    }
}

#[cfg(windows)]
impl Drop for WinJobObject {
    fn drop(&mut self) {
        use std::ffi::c_void;
        extern "system" {
            fn CloseHandle(handle: *mut c_void) -> i32;
        }
        if self.raw != 0 {
            // SAFETY: `self.raw` is a valid owned Job Object handle created in `create()`.
            unsafe {
                let _ = CloseHandle(self.raw as *mut c_void);
            }
        }
    }
}

#[cfg(windows)]
fn assign_child_to_job(job_raw: usize, child: &std::process::Child) {
    use std::ffi::c_void;
    use std::os::windows::io::AsRawHandle;

    extern "system" {
        fn AssignProcessToJobObject(job: *mut c_void, process: *mut c_void) -> i32;
    }

    if job_raw != 0 {
        // SAFETY: both `job_raw` and `child.as_raw_handle()` are valid live Windows handles.
        unsafe {
            let _ = AssignProcessToJobObject(job_raw as *mut c_void, child.as_raw_handle());
        }
    }
}

#[cfg(windows)]
fn query_child_peak_rss(child: &std::process::Child) -> u64 {
    use std::ffi::c_void;
    use std::mem::size_of;
    use std::os::windows::io::AsRawHandle;

    #[repr(C)]
    #[derive(Default)]
    struct ProcessMemoryCounters {
        cb: u32,
        page_fault_count: u32,
        peak_working_set_size: usize,
        working_set_size: usize,
        quota_peak_paged_pool_usage: usize,
        quota_paged_pool_usage: usize,
        quota_peak_non_paged_pool_usage: usize,
        quota_non_paged_pool_usage: usize,
        pagefile_usage: usize,
        peak_pagefile_usage: usize,
    }

    extern "system" {
        fn K32GetProcessMemoryInfo(
            process: *mut c_void,
            ppsmem_counters: *mut ProcessMemoryCounters,
            cb: u32,
        ) -> i32;
    }

    let mut counters = ProcessMemoryCounters {
        cb: size_of::<ProcessMemoryCounters>() as u32,
        ..ProcessMemoryCounters::default()
    };
    // SAFETY: `child.as_raw_handle()` is a valid live Windows process handle until `child` drops,
    // and `counters` is initialized with its exact byte size in `cb`.
    let ok = unsafe {
        K32GetProcessMemoryInfo(
            child.as_raw_handle(),
            &raw mut counters,
            size_of::<ProcessMemoryCounters>() as u32,
        )
    };
    if ok != 0 {
        counters.peak_working_set_size as u64
    } else {
        0
    }
}

#[cfg(not(windows))]
fn query_child_peak_rss(_child: &std::process::Child) -> u64 {
    0
}

#[cfg(windows)]
fn build_shell_command(command: &str) -> Command {
    use std::os::windows::process::CommandExt;

    if let Some((prog, rest)) = split_direct_windows_command(command) {
        let mut cmd = Command::new(prog);
        if !rest.is_empty() {
            cmd.raw_arg(rest);
        }
        return cmd;
    }

    let mut cmd = Command::new("cmd.exe");
    cmd.raw_arg(format!("/s /c \"{command}\""));
    cmd
}

#[cfg(any(windows, test))]
const CMD_BUILTINS: &[&str] = &[
    "assoc", "break", "call", "cd", "chdir", "cls", "color", "copy", "date", "del", "dir", "echo",
    "endlocal", "erase", "exit", "for", "ftype", "goto", "if", "md", "mkdir", "mklink", "move",
    "path", "pause", "popd", "prompt", "pushd", "rd", "rem", "ren", "rename", "rmdir", "set",
    "setlocal", "shift", "start", "time", "title", "type", "ver", "verify", "vol",
];

#[cfg(any(windows, test))]
fn split_direct_windows_command(command: &str) -> Option<(&str, &str)> {
    let trimmed = command.trim_start();
    if trimmed.is_empty() {
        return None;
    }

    let (prog, rest) = if let Some(after_quote) = trimmed.strip_prefix('"') {
        let end_quote = after_quote.find('"')?;
        (
            &after_quote[..end_quote],
            after_quote[end_quote + 1..].trim_start(),
        )
    } else {
        let end = trimmed
            .find(|c: char| c.is_ascii_whitespace())
            .unwrap_or(trimmed.len());
        (&trimmed[..end], trimmed[end..].trim_start())
    };

    if prog.is_empty() {
        return None;
    }

    if Path::new(prog)
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("bat") || ext.eq_ignore_ascii_case("cmd"))
    {
        return None;
    }
    let lower = prog.to_ascii_lowercase();
    if CMD_BUILTINS.binary_search(&lower.as_str()).is_ok() {
        return None;
    }

    Some((prog, rest))
}

#[cfg(not(windows))]
fn build_shell_command(command: &str) -> Command {
    let mut cmd = Command::new("/bin/sh");
    cmd.arg("-c").arg(command);
    cmd
}

fn resolve_path(working_dir: &Path, path: &str) -> PathBuf {
    let p = Path::new(path);
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        working_dir.join(p)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use jonin_fs::HashFs;
    use jonin_graph::{EdgeId, NodeId, PathStyle, PoolId};

    use super::*;

    #[test]
    fn local_executor_runs_command_rspfile_and_depfile() {
        let dir = std::env::temp_dir().join(format!("jonin-exec-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("mkdir");

        let command = if cfg!(windows) {
            "echo obj/a.o: src/a.c inc/a.h > obj/a.o.d && echo ok > obj/a.o"
        } else {
            "printf 'obj/a.o: src/a.c inc/a.h\\n' > obj/a.o.d && echo ok > obj/a.o"
        };

        let dep_states = HashFs::new(dir.clone(), 0, true).extra_states();
        let mut exec = LocalExecutor::new();
        exec.submit(ActionSpec {
            edge: EdgeId(0),
            command: command.to_owned(),
            working_dir: dir.clone(),
            pool: PoolId::DEFAULT,
            is_console: false,
            outputs: vec![(NodeId(0), String::from("obj/a.o"))],
            rspfile: Some((String::from("obj/a.rsp"), String::from("-O2"))),
            keep_rsp: false,
            dep_mode: DepMode::Gcc {
                depfile: String::from("obj/a.o.d"),
                keep_depfile: false,
            },
            restat: false,
            env_overrides: Vec::new(),
            path_style: PathStyle::NATIVE,
            digest_outputs: true,
            dep_states: Some(Arc::clone(&dep_states)),
        })
        .expect("submit");

        let results = exec.poll_completed(None).expect("poll");
        assert_eq!(results.len(), 1);
        let res = &results[0];
        assert_eq!(res.exit_code, 0);
        assert_eq!(res.discovered_deps, vec!["src/a.c", "inc/a.h"]);
        assert_eq!(res.output_states.len(), 1);
        assert!(res.output_states[0].1.exists);
        assert!(res.output_states[0].1.digest.is_some());
        assert!(dep_states.get("src/a.c").is_some());
        assert!(dep_states.get("inc/a.h").is_some());
        #[cfg(windows)]
        assert!(res.peak_rss_bytes > 0);
        assert!(!dir.join("obj/a.rsp").exists());
        assert!(!dir.join("obj/a.o.d").exists());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn local_executor_reuses_worker_threads() {
        let command = if cfg!(windows) {
            "cmd /c exit 0"
        } else {
            "true"
        };
        let mut exec = LocalExecutor::new();
        for i in 0..8 {
            exec.submit(ActionSpec {
                edge: EdgeId(i),
                command: command.to_owned(),
                working_dir: std::env::temp_dir(),
                pool: PoolId::DEFAULT,
                is_console: false,
                outputs: Vec::new(),
                rspfile: None,
                keep_rsp: false,
                dep_mode: DepMode::None,
                restat: false,
                env_overrides: Vec::new(),
                path_style: PathStyle::NATIVE,
                digest_outputs: false,
                dep_states: None,
            })
            .expect("submit");
            let results = exec.poll_completed(None).expect("poll");
            assert_eq!((results.len(), results[0].exit_code), (1, 0));
        }
        assert_eq!(exec.workers, 1);
    }

    fn depfile_result(name: &str, depfile_content: &str) -> ActionResult {
        let dir = std::env::temp_dir().join(format!("jonin-exec-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("mkdir");
        fs::write(dir.join("a.d"), depfile_content).expect("write depfile");

        let mut exec = LocalExecutor::new();
        exec.submit(ActionSpec {
            edge: EdgeId(0),
            command: String::from("echo ok > a.o"),
            working_dir: dir.clone(),
            pool: PoolId::DEFAULT,
            is_console: false,
            outputs: vec![(NodeId(0), String::from("a.o"))],
            rspfile: None,
            keep_rsp: false,
            dep_mode: DepMode::Gcc {
                depfile: String::from("a.d"),
                keep_depfile: false,
            },
            restat: false,
            env_overrides: Vec::new(),
            path_style: PathStyle::NATIVE,
            digest_outputs: false,
            dep_states: None,
        })
        .expect("submit");
        let mut results = exec.poll_completed(None).expect("poll");
        let _ = fs::remove_dir_all(&dir);
        results.remove(0)
    }

    #[test]
    fn local_executor_fails_an_edge_with_a_malformed_depfile() {
        let res = depfile_result("bad-depfile", "a.o a.h\n");
        assert_eq!(res.exit_code, 1);
        assert_eq!(
            String::from_utf8_lossy(&res.stderr),
            "jonin: error: a.d: missing ':' in depfile\n"
        );
        assert_eq!(res.discovered_deps, Vec::<String>::new());
    }

    #[test]
    fn local_executor_accepts_an_empty_depfile() {
        let res = depfile_result("empty-depfile", "\n");
        assert_eq!((res.exit_code, res.discovered_deps), (0, Vec::new()));
    }

    #[test]
    fn local_executor_poll_returns_when_woken() {
        let mut exec = LocalExecutor::new();
        exec.submit(ActionSpec {
            edge: EdgeId(0),
            command: String::from(if cfg!(windows) {
                "ping -n 2 127.0.0.1 > NUL"
            } else {
                "sleep 1"
            }),
            working_dir: std::env::temp_dir(),
            pool: PoolId::DEFAULT,
            is_console: false,
            outputs: Vec::new(),
            rspfile: None,
            keep_rsp: false,
            dep_mode: DepMode::None,
            restat: false,
            env_overrides: Vec::new(),
            path_style: PathStyle::NATIVE,
            digest_outputs: false,
            dep_states: None,
        })
        .expect("submit");

        exec.waker()();
        assert!(exec.poll_completed(None).expect("woken poll").is_empty());
        assert_eq!(exec.poll_completed(None).expect("poll").len(), 1);
    }

    #[cfg(windows)]
    #[test]
    fn executor_peak_memory_covers_grandchild_process() {
        let mut exec = LocalExecutor::new();
        exec.submit(ActionSpec {
            edge: EdgeId(0),
            command: String::from(
                "cmd /c powershell -NoProfile -Command \"$b = New-Object byte[] 268435456\"",
            ),
            working_dir: std::env::temp_dir(),
            pool: PoolId::DEFAULT,
            is_console: false,
            outputs: Vec::new(),
            rspfile: None,
            keep_rsp: false,
            dep_mode: DepMode::None,
            restat: false,
            env_overrides: Vec::new(),
            path_style: PathStyle::NATIVE,
            digest_outputs: false,
            dep_states: None,
        })
        .expect("submit");

        let results = exec.poll_completed(None).expect("poll");
        assert_eq!(results[0].exit_code, 0);
        assert!(results[0].peak_rss_bytes >= 268_435_456);
    }

    #[test]
    fn local_executor_filters_msvc_show_includes() {
        let dir = std::env::temp_dir().join(format!("jonin-exec-msvc-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("mkdir");

        let command = if cfg!(windows) {
            "echo Note: including file: src/foo.h&& echo real warning"
        } else {
            "printf 'Note: including file: src/foo.h\\nreal warning\\n'"
        };

        let mut exec = LocalExecutor::new();
        exec.submit(ActionSpec {
            edge: EdgeId(1),
            command: command.to_owned(),
            working_dir: dir.clone(),
            pool: PoolId::DEFAULT,
            is_console: false,
            outputs: Vec::new(),
            rspfile: None,
            keep_rsp: false,
            dep_mode: DepMode::Msvc { prefix: None },
            restat: false,
            env_overrides: Vec::new(),
            path_style: PathStyle::NATIVE,
            digest_outputs: false,
            dep_states: None,
        })
        .expect("submit");

        let results = exec.poll_completed(None).expect("poll");
        assert_eq!(results.len(), 1);
        let res = &results[0];
        assert_eq!(res.exit_code, 0);
        assert_eq!(res.discovered_deps, vec!["src/foo.h"]);
        assert!(String::from_utf8_lossy(&res.stdout).contains("real warning"));
        assert!(!String::from_utf8_lossy(&res.stdout).contains("Note: including file:"));
        assert_eq!(res.stderr, Vec::<u8>::new());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn local_executor_captures_stdout_and_stderr_separately() {
        let dir = std::env::temp_dir().join(format!("jonin-exec-stdio-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("mkdir");

        let command = if cfg!(windows) {
            "echo out_line&& echo err_line 1>&2"
        } else {
            "printf 'out_line\\n' && printf 'err_line\\n' >&2"
        };

        let mut exec = LocalExecutor::new();
        exec.submit(ActionSpec {
            edge: EdgeId(2),
            command: command.to_owned(),
            working_dir: dir.clone(),
            pool: PoolId::DEFAULT,
            is_console: false,
            outputs: Vec::new(),
            rspfile: None,
            keep_rsp: false,
            dep_mode: DepMode::None,
            restat: false,
            env_overrides: Vec::new(),
            path_style: PathStyle::NATIVE,
            digest_outputs: false,
            dep_states: None,
        })
        .expect("submit");

        let results = exec.poll_completed(None).expect("poll");
        assert_eq!(results.len(), 1);
        let res = &results[0];
        assert_eq!(res.exit_code, 0);
        let out_str = String::from_utf8_lossy(&res.stdout);
        let err_str = String::from_utf8_lossy(&res.stderr);
        assert!(out_str.contains("out_line"));
        assert!(!out_str.contains("err_line"));
        assert!(err_str.contains("err_line"));
        assert!(!err_str.contains("out_line"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn windows_direct_command_split_and_sorted_builtins() {
        assert!(CMD_BUILTINS.windows(2).all(|w| w[0] < w[1]));
        assert_eq!(
            split_direct_windows_command("\"C:\\bin\\clang-cl.exe\" -O2 -c a.c"),
            Some(("C:\\bin\\clang-cl.exe", "-O2 -c a.c"))
        );
        assert_eq!(
            split_direct_windows_command("rustc --version"),
            Some(("rustc", "--version"))
        );
        assert_eq!(split_direct_windows_command("copy /y a b"), None);
        assert_eq!(split_direct_windows_command("script.bat --flag"), None);
        assert_eq!(
            split_direct_windows_command("python.exe -DMALLOC_H='<malloc.h>' 50% & x"),
            Some(("python.exe", "-DMALLOC_H='<malloc.h>' 50% & x"))
        );
    }
}
