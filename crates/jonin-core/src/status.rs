use std::env;
use std::fmt::Write as _;
use std::io::{self, IsTerminal, Write as _};
use std::time::{Duration, Instant};

pub const DEFAULT_NINJA_STATUS: &str = "[%f/%t] ";
pub const MAX_ACTIVE_LINES: usize = 8;
pub const REDRAW_INTERVAL: Duration = Duration::from_millis(50);
const BAR_WIDTH: usize = 24;
const DEFAULT_MAX_LINE_CHARS: usize = 100;

#[derive(Debug, Clone, Copy)]
pub struct ProgressSnapshot {
    pub started: usize,
    pub finished: usize,
    pub running: usize,
    pub total: usize,
    pub elapsed: Duration,
}

#[derive(Debug, Clone)]
pub struct ActiveTaskDisplay<'a> {
    pub label: &'a str,
    pub elapsed: Duration,
}

/// Format a Ninja status prefix according to `NINJA_STATUS` format specifiers.
pub fn format_status_prefix(fmt_str: &str, snap: ProgressSnapshot, out: &mut String) {
    out.clear();
    let bytes = fmt_str.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 1 < bytes.len() {
            match bytes[i + 1] {
                b's' => {
                    let _ = write!(out, "{}", snap.started);
                }
                b't' => {
                    let _ = write!(out, "{}", snap.total);
                }
                b'r' => {
                    let _ = write!(out, "{}", snap.running);
                }
                b'u' => {
                    let _ = write!(out, "{}", snap.total.saturating_sub(snap.started));
                }
                b'f' => {
                    let _ = write!(out, "{}", snap.finished);
                }
                b'p' => {
                    let pct = (snap.finished * 100).checked_div(snap.total).unwrap_or(100);
                    let _ = write!(out, "{pct:>3}%");
                }
                b'o' | b'c' => {
                    let secs = snap.elapsed.as_secs_f64();
                    if secs > 0.000_1 {
                        let _ = write!(out, "{:.1}", snap.finished as f64 / secs);
                    } else {
                        out.push('?');
                    }
                }
                b'e' => {
                    let _ = write!(out, "{:.3}", snap.elapsed.as_secs_f64());
                }
                b'E' => {
                    let secs = snap.elapsed.as_secs_f64();
                    if snap.finished == 0 || secs <= 0.000_1 {
                        out.push('?');
                    } else {
                        let rem = snap.total.saturating_sub(snap.finished) as f64;
                        let eta = rem * (secs / snap.finished as f64);
                        let _ = write!(out, "{eta:.1}");
                    }
                }
                b'w' => {
                    let secs = snap.elapsed.as_secs();
                    let _ = write!(out, "{:02}:{:02}", secs / 60, secs % 60);
                }
                b'%' => out.push('%'),
                other => {
                    out.push('%');
                    out.push(other as char);
                }
            }
            i += 2;
        } else {
            let rest = &fmt_str[i..];
            let ch = rest.chars().next().expect("non empty slice");
            out.push(ch);
            i += ch.len_utf8();
        }
    }
}

/// Format a task or build timer as right aligned seconds under 60s (`  3.2s`)
/// and `mm:ss` style minutes and seconds (` 1m34s`) once elapsed reaches 60s.
pub fn format_elapsed_compact(d: Duration) -> String {
    let secs = d.as_secs_f64();
    if secs < 60.0 {
        format!("{secs:>5.1}s")
    } else {
        let total_secs = d.as_secs();
        let mins = total_secs / 60;
        let rem = total_secs % 60;
        format!("{mins:>2}m{rem:02}s")
    }
}

fn format_header_duration(secs: f64) -> String {
    if secs < 60.0 {
        format!("{secs:.1}s")
    } else {
        let total_secs = secs as u64;
        format!("{}m{:02}s", total_secs / 60, total_secs % 60)
    }
}

/// Query the live stdout terminal column width, falling back to `COLUMNS` or `DEFAULT_MAX_LINE_CHARS`.
pub fn terminal_width() -> usize {
    if let Some(cols) = query_os_terminal_width() {
        return cols.max(20);
    }
    if let Ok(val) = env::var("COLUMNS") {
        if let Ok(cols) = val.trim().parse::<usize>() {
            if cols >= 20 {
                return cols;
            }
        }
    }
    DEFAULT_MAX_LINE_CHARS
}

#[cfg(windows)]
fn query_os_terminal_width() -> Option<usize> {
    const STD_OUTPUT_HANDLE: u32 = (-11_i32) as u32;
    const INVALID_HANDLE_VALUE: isize = -1;

    #[repr(C)]
    #[derive(Default)]
    struct Coord {
        x: i16,
        y: i16,
    }

    #[repr(C)]
    #[derive(Default)]
    struct SmallRect {
        left: i16,
        top: i16,
        right: i16,
        bottom: i16,
    }

    #[repr(C)]
    #[derive(Default)]
    struct ConsoleScreenBufferInfo {
        dw_size: Coord,
        dw_cursor_position: Coord,
        w_attributes: u16,
        sr_window: SmallRect,
        dw_maximum_window_size: Coord,
    }

    extern "system" {
        fn GetStdHandle(n_std_handle: u32) -> isize;
        fn GetConsoleScreenBufferInfo(
            h_console_output: isize,
            lp_console_screen_buffer_info: *mut ConsoleScreenBufferInfo,
        ) -> i32;
    }

    // SAFETY: `GetStdHandle` and `GetConsoleScreenBufferInfo` read console geometry into a valid out struct.
    unsafe {
        let handle = GetStdHandle(STD_OUTPUT_HANDLE);
        if handle == 0 || handle == INVALID_HANDLE_VALUE {
            return None;
        }
        let mut info = ConsoleScreenBufferInfo::default();
        if GetConsoleScreenBufferInfo(handle, &raw mut info) == 0 {
            return None;
        }
        let width = i32::from(info.sr_window.right) - i32::from(info.sr_window.left) + 1;
        usize::try_from(width).ok().filter(|&w| w > 0)
    }
}

#[cfg(unix)]
fn query_os_terminal_width() -> Option<usize> {
    #[repr(C)]
    #[derive(Default)]
    struct WinSize {
        ws_row: u16,
        ws_col: u16,
        ws_xpixel: u16,
        ws_ypixel: u16,
    }

    #[cfg(target_os = "linux")]
    const TIOCGWINSZ: usize = 0x5413;
    #[cfg(any(target_os = "macos", target_os = "freebsd"))]
    const TIOCGWINSZ: usize = 0x4008_7468;

    #[cfg(any(target_os = "linux", target_os = "macos", target_os = "freebsd"))]
    {
        extern "C" {
            fn ioctl(fd: i32, request: usize, ...) -> i32;
        }
        let mut ws = WinSize::default();
        // SAFETY: `ioctl(1, TIOCGWINSZ, &mut ws)` writes terminal dimensions into `ws`.
        let rc = unsafe { ioctl(1, TIOCGWINSZ, &raw mut ws) };
        if rc == 0 && ws.ws_col > 0 {
            return Some(usize::from(ws.ws_col));
        }
    }
    None
}

#[cfg(not(any(windows, unix)))]
fn query_os_terminal_width() -> Option<usize> {
    None
}

/// Render a multi line live progress frame (header bar + longest running active tasks).
/// Returns the number of newline terminated lines written into `out`.
pub fn render_multiline_frame(
    snap: ProgressSnapshot,
    active: &[ActiveTaskDisplay<'_>],
    max_active_lines: usize,
    max_width: usize,
    out: &mut String,
) -> usize {
    out.clear();
    let width = max_width.max(20);
    let bar_width = if width >= 76 {
        BAR_WIDTH
    } else if width >= 58 {
        10
    } else {
        0
    };
    let pct = (snap.finished * 100).checked_div(snap.total).unwrap_or(100);
    let elapsed_s = snap.elapsed.as_secs_f64();
    let elapsed_fmt = format_header_duration(elapsed_s);

    let mut header = String::with_capacity(width);
    if bar_width > 0 {
        let filled = (snap.finished * bar_width)
            .checked_div(snap.total)
            .unwrap_or(bar_width)
            .min(bar_width);
        header.push('[');
        for idx in 0..bar_width {
            if idx < filled {
                header.push('=');
            } else if idx == filled && snap.finished < snap.total {
                header.push('>');
            } else {
                header.push(' ');
            }
        }
        header.push_str("] ");
    }
    let _ = write!(
        header,
        "{}/{} ({pct:>3}%) {elapsed_fmt} | {} running",
        snap.finished, snap.total, snap.running
    );
    if snap.finished > 0 && snap.finished < snap.total && elapsed_s > 0.05 {
        let eta = (snap.total - snap.finished) as f64 * (elapsed_s / snap.finished as f64);
        let eta_fmt = format_header_duration(eta);
        let _ = write!(header, " | eta {eta_fmt}");
    }
    for ch in header.chars().take(width) {
        out.push(ch);
    }
    out.push('\n');
    let mut lines = 1usize;

    let shown = active.len().min(max_active_lines);
    let label_budget = width.saturating_sub(11).max(12);
    for task in &active[..shown] {
        let timer = format_elapsed_compact(task.elapsed);
        let trimmed = truncate_middle(task.label, label_budget);
        let _ = writeln!(out, "  [{timer}] {trimmed}");
        lines += 1;
    }
    if active.len() > shown {
        let overflow = format!("  (+{} more running)", active.len() - shown);
        let _ = writeln!(out, "{}", truncate_middle(&overflow, width));
        lines += 1;
    }

    lines
}

fn truncate_middle(s: &str, max_chars: usize) -> String {
    let char_count = s.chars().count();
    if char_count <= max_chars || max_chars < 6 {
        return s.to_owned();
    }
    let keep_head = (max_chars - 3) / 2;
    let keep_tail = max_chars - 3 - keep_head;
    let mut out = String::with_capacity(max_chars);
    for ch in s.chars().take(keep_head) {
        out.push(ch);
    }
    out.push_str("...");
    let skip = char_count - keep_tail;
    for ch in s.chars().skip(skip) {
        out.push(ch);
    }
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OutputMode {
    Plain,
    SingleLineTty,
    MultiLineTty,
}

/// Terminal aware status printer supporting `NINJA_STATUS`, plain piped output,
/// and live multi line TTY active task display.
pub struct StatusPrinter {
    format: String,
    mode: OutputMode,
    quiet: bool,
    rendered_lines: usize,
    last_redraw: Option<Instant>,
    scratch_prefix: String,
    scratch_frame: String,
}

impl StatusPrinter {
    pub fn new(quiet: bool, verbose: bool) -> Self {
        let custom_status = env::var("NINJA_STATUS").ok();
        let format = custom_status
            .clone()
            .unwrap_or_else(|| String::from(DEFAULT_NINJA_STATUS));
        let is_tty = io::stdout().is_terminal();
        let progress_pref = env::var("JONIN_PROGRESS").ok();

        let mode = if quiet || verbose || !is_tty {
            OutputMode::Plain
        } else if progress_pref.as_deref() == Some("plain")
            || (custom_status.is_some() && progress_pref.as_deref() != Some("multiline"))
        {
            OutputMode::SingleLineTty
        } else {
            OutputMode::MultiLineTty
        };

        Self {
            format,
            mode,
            quiet,
            rendered_lines: 0,
            last_redraw: None,
            scratch_prefix: String::with_capacity(64),
            scratch_frame: String::with_capacity(512),
        }
    }

    pub fn is_multiline(&self) -> bool {
        self.mode == OutputMode::MultiLineTty
    }

    pub fn print_status(&mut self, snap: ProgressSnapshot, description: &str) {
        if self.quiet {
            return;
        }
        if self.mode == OutputMode::MultiLineTty {
            return;
        }
        format_status_prefix(&self.format, snap, &mut self.scratch_prefix);
        let mut stdout = io::stdout().lock();
        if self.mode == OutputMode::SingleLineTty {
            let _ = write!(stdout, "\r\x1b[K{}{description}", self.scratch_prefix);
            let _ = stdout.flush();
            self.rendered_lines = 1;
        } else {
            let _ = writeln!(stdout, "{}{description}", self.scratch_prefix);
            let _ = stdout.flush();
        }
    }

    pub fn render_active(
        &mut self,
        snap: ProgressSnapshot,
        active: &[ActiveTaskDisplay<'_>],
        force: bool,
    ) {
        if self.quiet || self.mode != OutputMode::MultiLineTty {
            return;
        }
        let now = Instant::now();
        if !force {
            if let Some(prev) = self.last_redraw {
                if now.duration_since(prev) < REDRAW_INTERVAL {
                    return;
                }
            }
        }
        self.last_redraw = Some(now);

        let width = terminal_width().saturating_sub(1).max(20);
        let lines = render_multiline_frame(
            snap,
            active,
            MAX_ACTIVE_LINES,
            width,
            &mut self.scratch_frame,
        );
        let mut stdout = io::stdout().lock();
        if self.rendered_lines > 0 {
            let _ = write!(stdout, "\x1b[{}A\r\x1b[J", self.rendered_lines);
        }
        let _ = stdout.write_all(self.scratch_frame.as_bytes());
        let _ = stdout.flush();
        self.rendered_lines = lines;
    }

    pub fn flush_before_output(&mut self) {
        if self.rendered_lines == 0 {
            return;
        }
        let mut stdout = io::stdout().lock();
        match self.mode {
            OutputMode::MultiLineTty => {
                let _ = write!(stdout, "\x1b[{}A\r\x1b[J", self.rendered_lines);
            }
            OutputMode::SingleLineTty => {
                let _ = writeln!(stdout);
            }
            OutputMode::Plain => {}
        }
        let _ = stdout.flush();
        self.rendered_lines = 0;
    }

    pub fn finish(&mut self) {
        if self.rendered_lines == 0 {
            return;
        }
        if self.mode == OutputMode::SingleLineTty {
            let mut stdout = io::stdout().lock();
            let _ = writeln!(stdout);
            let _ = stdout.flush();
        }
        self.rendered_lines = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_status_prefix_matches_ninja_and_firefox_mach_format() {
        let snap = ProgressSnapshot {
            started: 12,
            finished: 10,
            running: 2,
            total: 40,
            elapsed: Duration::from_millis(2_500),
        };
        let mut out = String::new();

        format_status_prefix(DEFAULT_NINJA_STATUS, snap, &mut out);
        assert_eq!(out, "[10/40] ");

        format_status_prefix("[%f/%t %e %E %r] ", snap, &mut out);
        assert_eq!(out, "[10/40 2.500 7.5 2] ");

        format_status_prefix("%s/%u %p %o %w %%", snap, &mut out);
        assert_eq!(out, "12/28  25% 4.0 00:02 %");

        let zero = ProgressSnapshot {
            started: 1,
            finished: 0,
            running: 1,
            total: 10,
            elapsed: Duration::ZERO,
        };
        format_status_prefix("[%f/%t %e %E %r] ", zero, &mut out);
        assert_eq!(out, "[0/10 0.000 ? 1] ");
    }

    #[test]
    fn render_multiline_frame_shows_bar_tasks_and_overflow() {
        let snap = ProgressSnapshot {
            started: 6,
            finished: 2,
            running: 4,
            total: 8,
            elapsed: Duration::from_millis(4_000),
        };
        let tasks = vec![
            ActiveTaskDisplay {
                label: "CXX dom/base/Unified_cpp_dom_base0.obj",
                elapsed: Duration::from_millis(3_200),
            },
            ActiveTaskDisplay {
                label: "RUSTC gkrust",
                elapsed: Duration::from_millis(1_500),
            },
            ActiveTaskDisplay {
                label: "CXX gfx/webrender/wr.obj",
                elapsed: Duration::from_millis(500),
            },
        ];
        let mut frame = String::new();
        let lines = render_multiline_frame(snap, &tasks, 2, 80, &mut frame);
        assert_eq!(lines, 4);
        assert!(frame.contains("2/8 ( 25%) 4.0s | 4 running | eta 12.0s"));
        assert!(frame.contains("[  3.2s] CXX dom/base/Unified_cpp_dom_base0.obj"));
        assert!(frame.contains("[  1.5s] RUSTC gkrust"));
        assert!(frame.contains("(+1 more running)"));
    }

    #[test]
    fn format_elapsed_switches_to_minutes_at_60s_and_width_caps_lines() {
        assert_eq!(
            format_elapsed_compact(Duration::from_millis(3_200)),
            "  3.2s"
        );
        assert_eq!(format_elapsed_compact(Duration::from_secs(60)), " 1m00s");
        assert_eq!(format_elapsed_compact(Duration::from_secs(94)), " 1m34s");
        assert_eq!(format_elapsed_compact(Duration::from_secs(3_725)), "62m05s");

        let snap = ProgressSnapshot {
            started: 64,
            finished: 1842,
            running: 64,
            total: 8681,
            elapsed: Duration::from_secs(94),
        };
        let tasks = vec![ActiveTaskDisplay {
            label: "RUSTC x86_64-pc-windows-msvc/release/deps/very_long_firefox_crate_name.rlib",
            elapsed: Duration::from_secs(88),
        }];
        let mut frame = String::new();
        let max_w = 50;
        let lines = render_multiline_frame(snap, &tasks, 4, max_w, &mut frame);
        assert_eq!(lines, 2);
        assert!(frame.contains("1m34s"));
        assert!(frame.contains("[ 1m28s]"));
        for line in frame.lines() {
            assert!(
                line.chars().count() <= max_w,
                "line exceeded {max_w} chars: {line}"
            );
        }
    }
}
