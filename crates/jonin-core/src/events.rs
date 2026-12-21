use std::fmt::Write as _;
use std::io::{self, Write as _};

use jonin_graph::EdgeId;

/// Output event stream format for machine consumers (for example `mach`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum EventFormat {
    #[default]
    None,
    Json,
}

/// Fields for a `start` NDJSON event emitted when an edge begins running.
pub struct StartEvent<'a> {
    pub edge: EdgeId,
    pub desc: &'a str,
    pub outputs: &'a [&'a str],
    pub elapsed_ms: u64,
    pub started: usize,
    pub finished: usize,
    pub running: usize,
    pub total: usize,
}

/// Fields for a `finish` NDJSON event emitted when an edge completes or fails to launch.
pub struct FinishEvent<'a> {
    pub edge: EdgeId,
    pub desc: &'a str,
    pub outputs: &'a [&'a str],
    pub command: Option<&'a str>,
    pub exit_code: i32,
    pub elapsed_ms: u64,
    pub duration_ms: u64,
    pub peak_rss_bytes: u64,
    pub started: usize,
    pub finished: usize,
    pub running: usize,
    pub total: usize,
    pub restat_pruned: usize,
    pub stdout: &'a str,
    pub stderr: &'a str,
}

/// Line buffered NDJSON emitter writing structured build events to stdout.
pub struct EventEmitter {
    enabled: bool,
    buf: String,
}

impl EventEmitter {
    pub fn new(format: EventFormat) -> Self {
        Self {
            enabled: format == EventFormat::Json,
            buf: String::with_capacity(512),
        }
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    pub fn emit_plan(&mut self, total: usize, wanted: usize) {
        if !self.enabled {
            return;
        }
        format_plan_event(total, wanted, &mut self.buf);
        self.flush_line();
    }

    pub fn emit_start(&mut self, ev: &StartEvent<'_>) {
        if !self.enabled {
            return;
        }
        format_start_event(ev, &mut self.buf);
        self.flush_line();
    }

    pub fn emit_finish(&mut self, ev: &FinishEvent<'_>) {
        if !self.enabled {
            return;
        }
        format_finish_event(ev, &mut self.buf);
        self.flush_line();
    }

    pub fn emit_done(&mut self, edges_run: usize, failures: usize, elapsed_ms: u64) {
        if !self.enabled {
            return;
        }
        format_done_event(edges_run, failures, elapsed_ms, &mut self.buf);
        self.flush_line();
    }

    fn flush_line(&mut self) {
        self.buf.push('\n');
        let mut stdout = io::stdout().lock();
        let _ = stdout.write_all(self.buf.as_bytes());
        let _ = stdout.flush();
    }
}

pub fn format_plan_event(total: usize, wanted: usize, out: &mut String) {
    out.clear();
    let _ = write!(
        out,
        r#"{{"event":"plan","total":{total},"wanted":{wanted}}}"#
    );
}

pub fn format_start_event(ev: &StartEvent<'_>, out: &mut String) {
    out.clear();
    let _ = write!(out, r#"{{"event":"start","edge_id":{},"desc":"#, ev.edge.0);
    write_json_str(ev.desc, out);
    out.push_str(r#","outputs":["#);
    for (i, path) in ev.outputs.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        write_json_str(path, out);
    }
    let _ = write!(
        out,
        r#"],"elapsed_ms":{},"started":{},"finished":{},"running":{},"total":{}}}"#,
        ev.elapsed_ms, ev.started, ev.finished, ev.running, ev.total
    );
}

pub fn format_finish_event(ev: &FinishEvent<'_>, out: &mut String) {
    out.clear();
    let _ = write!(out, r#"{{"event":"finish","edge_id":{},"desc":"#, ev.edge.0);
    write_json_str(ev.desc, out);
    out.push_str(r#","outputs":["#);
    for (i, path) in ev.outputs.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        write_json_str(path, out);
    }
    out.push(']');
    if let Some(cmd) = ev.command {
        out.push_str(r#","command":"#);
        write_json_str(cmd, out);
    }
    let _ = write!(
        out,
        r#","exit_code":{},"elapsed_ms":{},"duration_ms":{},"peak_rss_bytes":{},"started":{},"finished":{},"running":{},"total":{},"restat_pruned":{},"stdout":"#,
        ev.exit_code,
        ev.elapsed_ms,
        ev.duration_ms,
        ev.peak_rss_bytes,
        ev.started,
        ev.finished,
        ev.running,
        ev.total,
        ev.restat_pruned
    );
    write_json_str(ev.stdout, out);
    out.push_str(r#","stderr":"#);
    write_json_str(ev.stderr, out);
    out.push('}');
}

pub fn format_done_event(edges_run: usize, failures: usize, elapsed_ms: u64, out: &mut String) {
    out.clear();
    let _ = write!(
        out,
        r#"{{"event":"done","edges_run":{edges_run},"failures":{failures},"elapsed_ms":{elapsed_ms}}}"#
    );
}

fn write_json_str(s: &str, out: &mut String) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\x08' => out.push_str("\\b"),
            '\x0c' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_events_escape_ansi_quotes_backslashes_and_newlines() {
        let mut buf = String::new();
        format_plan_event(10, 12, &mut buf);
        assert_eq!(buf, r#"{"event":"plan","total":10,"wanted":12}"#);

        format_start_event(
            &StartEvent {
                edge: EdgeId(7),
                desc: "CXX dom\\foo.obj",
                outputs: &["dom/foo.obj"],
                elapsed_ms: 42,
                started: 1,
                finished: 0,
                running: 1,
                total: 10,
            },
            &mut buf,
        );
        assert_eq!(
            buf,
            r#"{"event":"start","edge_id":7,"desc":"CXX dom\\foo.obj","outputs":["dom/foo.obj"],"elapsed_ms":42,"started":1,"finished":0,"running":1,"total":10}"#
        );

        format_finish_event(
            &FinishEvent {
                edge: EdgeId(7),
                desc: "CXX dom/foo.obj",
                outputs: &["dom/foo.obj"],
                command: Some("cl \"a.cpp\""),
                exit_code: 1,
                elapsed_ms: 100,
                duration_ms: 58,
                peak_rss_bytes: 4096,
                started: 1,
                finished: 1,
                running: 0,
                total: 10,
                restat_pruned: 0,
                stdout: "a.cpp\r\n",
                stderr: "\x1b[31merror:\x1b[0m bad\n",
            },
            &mut buf,
        );
        assert_eq!(
            buf,
            r#"{"event":"finish","edge_id":7,"desc":"CXX dom/foo.obj","outputs":["dom/foo.obj"],"command":"cl \"a.cpp\"","exit_code":1,"elapsed_ms":100,"duration_ms":58,"peak_rss_bytes":4096,"started":1,"finished":1,"running":0,"total":10,"restat_pruned":0,"stdout":"a.cpp\r\n","stderr":"\u001b[31merror:\u001b[0m bad\n"}"#
        );

        format_done_event(1, 1, 100, &mut buf);
        assert_eq!(
            buf,
            r#"{"event":"done","edges_run":1,"failures":1,"elapsed_ms":100}"#
        );
    }
}
