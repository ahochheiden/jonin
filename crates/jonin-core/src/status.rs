use std::env;
use std::fmt::Write as _;
use std::io::{self, IsTerminal, Write as _};
use std::time::Duration;

pub const DEFAULT_NINJA_STATUS: &str = "[%f/%t] ";

#[derive(Debug, Clone, Copy)]
pub struct ProgressSnapshot {
    pub started: usize,
    pub finished: usize,
    pub running: usize,
    pub total: usize,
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

/// Terminal aware status printer supporting `NINJA_STATUS` and single line TTY overwrites.
pub struct StatusPrinter {
    format: String,
    smart_terminal: bool,
    quiet: bool,
    has_unterminated_line: bool,
    scratch_prefix: String,
}

impl StatusPrinter {
    pub fn new(quiet: bool, verbose: bool) -> Self {
        let format =
            env::var("NINJA_STATUS").unwrap_or_else(|_| String::from(DEFAULT_NINJA_STATUS));
        let smart_terminal = !verbose && !quiet && io::stdout().is_terminal();
        Self {
            format,
            smart_terminal,
            quiet,
            has_unterminated_line: false,
            scratch_prefix: String::with_capacity(64),
        }
    }

    pub fn print_status(&mut self, snap: ProgressSnapshot, description: &str) {
        if self.quiet {
            return;
        }
        format_status_prefix(&self.format, snap, &mut self.scratch_prefix);
        let mut stdout = io::stdout().lock();
        if self.smart_terminal {
            let _ = write!(stdout, "\r\x1b[K{}{description}", self.scratch_prefix);
            let _ = stdout.flush();
            self.has_unterminated_line = true;
        } else {
            let _ = writeln!(stdout, "{}{description}", self.scratch_prefix);
            let _ = stdout.flush();
        }
    }

    pub fn flush_before_output(&mut self) {
        if self.has_unterminated_line {
            let mut stdout = io::stdout().lock();
            let _ = writeln!(stdout);
            let _ = stdout.flush();
            self.has_unterminated_line = false;
        }
    }

    pub fn finish(&mut self) {
        self.flush_before_output();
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
}
