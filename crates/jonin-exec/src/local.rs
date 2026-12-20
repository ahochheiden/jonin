use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread;
use std::time::{Duration, Instant};

use jonin_fs::stat_path;
use jonin_state::{parse_depfile, parse_msvc_show_includes};

use crate::{ActionResult, ActionSpec, DepMode, Executor, TaskHandle};

/// Synchronous local subprocess executor backed by an OS thread per active task
/// and a completion channel (zero async runtime overhead).
pub struct LocalExecutor {
    next_id: u64,
    in_flight: usize,
    tx: Sender<ActionResult>,
    rx: Receiver<ActionResult>,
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
            tx,
            rx,
        }
    }

    pub fn in_flight(&self) -> usize {
        self.in_flight
    }
}

impl Executor for LocalExecutor {
    fn submit(&mut self, action: ActionSpec) -> io::Result<TaskHandle> {
        let handle = TaskHandle(self.next_id);
        self.next_id += 1;
        self.in_flight += 1;

        if action.is_console {
            let result = execute_one(&action);
            let _ = self.tx.send(result);
            return Ok(handle);
        }

        let tx = self.tx.clone();
        thread::Builder::new()
            .name(format!("jonin-exec-{}", handle.0))
            .spawn(move || {
                let result = execute_one(&action);
                let _ = tx.send(result);
            })?;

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
        if let Some(res) = first {
            self.in_flight -= 1;
            results.push(res);
            while let Ok(more) = self.rx.try_recv() {
                self.in_flight -= 1;
                results.push(more);
            }
        }
        Ok(results)
    }

    fn cancel(&mut self, _handle: TaskHandle) -> io::Result<()> {
        Ok(())
    }
}

fn execute_one(spec: &ActionSpec) -> ActionResult {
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
                output: format!("failed to write rspfile '{rsp_path}': {err}\n").into_bytes(),
                discovered_deps: Vec::new(),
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

    let (exit_code, mut combined_output) = if spec.is_console {
        cmd.stdin(Stdio::inherit())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit());
        match cmd.status() {
            Ok(status) => (status.code().unwrap_or(1), Vec::new()),
            Err(err) => (
                1,
                format!("failed to spawn command '{}': {err}\n", spec.command).into_bytes(),
            ),
        }
    } else {
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        match cmd.output() {
            Ok(out) => {
                let mut merged = out.stdout;
                merged.extend_from_slice(&out.stderr);
                (out.status.code().unwrap_or(1), merged)
            }
            Err(err) => (
                1,
                format!("failed to spawn command '{}': {err}\n", spec.command).into_bytes(),
            ),
        }
    };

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
                    if let Ok(parsed) = parse_depfile(&text) {
                        discovered_deps = parsed.inputs;
                    }
                    if !keep_depfile {
                        let _ = fs::remove_file(&full);
                    }
                }
            }
            DepMode::Msvc { prefix } => {
                let text = String::from_utf8_lossy(&combined_output);
                let (filtered, includes) = parse_msvc_show_includes(&text, prefix.as_deref());
                discovered_deps = includes;
                combined_output = filtered.into_bytes();
            }
        }
    }

    let mut output_states = Vec::with_capacity(spec.outputs.len());
    if exit_code == 0 {
        for &(nid, ref out_path) in &spec.outputs {
            let full = resolve_path(&spec.working_dir, out_path);
            let st = stat_path(&full).unwrap_or_default();
            output_states.push((nid, st));
        }
    }

    ActionResult {
        edge: spec.edge,
        exit_code,
        output: combined_output,
        discovered_deps,
        output_states,
        duration: start.elapsed(),
        peak_rss_bytes: 0,
    }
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
    use jonin_graph::{EdgeId, NodeId, PoolId};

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
        })
        .expect("submit");

        let results = exec.poll_completed(None).expect("poll");
        assert_eq!(results.len(), 1);
        let res = &results[0];
        assert_eq!(res.exit_code, 0);
        assert_eq!(res.discovered_deps, vec!["src/a.c", "inc/a.h"]);
        assert_eq!(res.output_states.len(), 1);
        assert!(res.output_states[0].1.exists);
        assert!(!dir.join("obj/a.rsp").exists());
        assert!(!dir.join("obj/a.o.d").exists());

        let _ = fs::remove_dir_all(&dir);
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
        })
        .expect("submit");

        let results = exec.poll_completed(None).expect("poll");
        assert_eq!(results.len(), 1);
        let res = &results[0];
        assert_eq!(res.exit_code, 0);
        assert_eq!(res.discovered_deps, vec!["src/foo.h"]);
        assert!(String::from_utf8_lossy(&res.output).contains("real warning"));
        assert!(!String::from_utf8_lossy(&res.output).contains("Note: including file:"));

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
