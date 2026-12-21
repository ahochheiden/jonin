use std::fs::{self, File};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use clap::Parser;

#[derive(Parser, Debug)]
#[command(
    name = "bench-compare",
    about = "Compare jonin performance against C++ Ninja"
)]
struct Args {
    #[arg(long, help = "Path to reference ninja binary")]
    ninja_path: Option<PathBuf>,

    #[arg(long, help = "Path to stock ninja binary without fork scheduling")]
    ninja_og_path: Option<PathBuf>,

    #[arg(long, help = "Path to jonin binary (defaults to target/release/jonin)")]
    jonin_path: Option<PathBuf>,

    #[arg(long, help = "Existing directory containing build.ninja to benchmark")]
    manifest_dir: Option<PathBuf>,

    #[arg(
        long,
        default_value_t = 30_000,
        help = "Edge count for parse benchmark"
    )]
    edges: usize,

    #[arg(
        long,
        default_value_t = 5_000,
        help = "Edge count with real files on disk for null build benchmark"
    )]
    null_edges: usize,

    #[arg(
        long,
        default_value_t = 200,
        help = "Edge count for incremental build benchmark"
    )]
    inc_edges: usize,

    #[arg(
        long,
        default_value_t = 5,
        help = "Alternating passes to run (reports median)"
    )]
    passes: usize,

    #[arg(
        long,
        default_value = "parse,null,incremental,sched,memory",
        help = "Comma separated groups to run (parse,null,incremental,sched,memory)"
    )]
    only: String,

    #[arg(long, hide = true)]
    exec_sleep_ms: Option<u64>,

    #[arg(long, hide = true)]
    exec_copy_in: Option<PathBuf>,

    #[arg(long, hide = true)]
    exec_out: Option<PathBuf>,

    #[arg(long, hide = true)]
    exec_depfile: Option<PathBuf>,
}

fn default_ninja_path() -> PathBuf {
    let local = PathBuf::from("D:/mozilla-source/ninja.exe");
    if local.exists() {
        return local;
    }
    PathBuf::from(if cfg!(windows) { "ninja.exe" } else { "ninja" })
}

fn default_ninja_og_path() -> Option<PathBuf> {
    let local = PathBuf::from("D:/mozilla-source/ninja-og.exe");
    local.exists().then_some(local)
}

fn default_jonin_path() -> PathBuf {
    let manifest_dir =
        std::env::var("CARGO_MANIFEST_DIR").map_or_else(|_| PathBuf::from("."), PathBuf::from);
    let workspace = manifest_dir
        .parent()
        .and_then(Path::parent)
        .unwrap_or(&manifest_dir);
    let bin = if cfg!(windows) { "jonin.exe" } else { "jonin" };
    workspace.join("target").join("release").join(bin)
}

fn generate_synthetic_manifest(
    dir: &Path,
    edge_count: usize,
    materialize_files: bool,
) -> io::Result<()> {
    const SUBNINJA_COUNT: usize = 32;
    fs::create_dir_all(dir)?;

    let mut root = BufWriter::new(File::create(dir.join("build.ninja"))?);
    writeln!(root, "ninja_required_version = 1.12")?;
    writeln!(root, "cc = clang-cl")?;
    writeln!(
        root,
        "cflags = -O2 -Wall -Wextra -Isrc/include -Igen/include"
    )?;
    writeln!(root)?;
    writeln!(root, "pool link_pool")?;
    writeln!(root, "  depth = 2")?;
    writeln!(root)?;
    writeln!(root, "rule cc")?;
    writeln!(root, "  command = $cc $cflags -c $in -o $out")?;
    writeln!(root, "  depfile = $out.d")?;
    writeln!(root, "  deps = gcc")?;
    writeln!(root)?;
    writeln!(root, "rule link")?;
    writeln!(root, "  command = lld-link $in /out:$out")?;
    writeln!(root, "  pool = link_pool")?;
    writeln!(root)?;

    let per_sub = edge_count.div_ceil(SUBNINJA_COUNT);
    if materialize_files {
        fs::create_dir_all(dir.join("gen"))?;
        fs::create_dir_all(dir.join("dist"))?;
        fs::write(dir.join("gen/config.h"), b"#define CONFIG 1\n")?;
    }

    for s in 0..SUBNINJA_COUNT {
        let sub_name = format!("sub_{s:02}.ninja");
        writeln!(root, "subninja {sub_name}")?;

        if materialize_files {
            fs::create_dir_all(dir.join(format!("src/m{s:02}")))?;
            fs::create_dir_all(dir.join(format!("obj/m{s:02}")))?;
        }

        let mut sub = BufWriter::new(File::create(dir.join(&sub_name))?);
        writeln!(sub, "mod_flags = -DMODULE_{s}")?;
        let start = s * per_sub;
        let end = ((s + 1) * per_sub).min(edge_count);
        for i in start..end {
            let hdr_idx = i % 64;
            writeln!(
                sub,
                "build obj/m{s:02}/unit_{i:06}.o: cc src/m{s:02}/unit_{i:06}.cpp | src/m{s:02}/hdr_{hdr_idx:04}.h || gen/config.h",
            )?;
            if i % 8 == 0 {
                writeln!(sub, "  cflags = $cflags $mod_flags -DUNIT_{i}")?;
            }
            if materialize_files {
                fs::write(
                    dir.join(format!("src/m{s:02}/unit_{i:06}.cpp")),
                    b"int x = 1;\n",
                )?;
                if i - start < 64 {
                    fs::write(
                        dir.join(format!("src/m{s:02}/hdr_{hdr_idx:04}.h")),
                        b"#pragma once\n",
                    )?;
                }
            }
        }
        sub.flush()?;
    }

    if materialize_files {
        let mut deps_log = jonin_state::NinjaDepsLog::new();
        let mut build_log = jonin_state::NinjaLog::new();
        thread::sleep(Duration::from_millis(25));
        for i in 0..edge_count {
            let s = i / per_sub;
            let hdr_idx = i % 64;
            let out_rel = format!("obj/m{s:02}/unit_{i:06}.o");
            let out_full = dir.join(&out_rel);
            fs::write(&out_full, b"obj")?;
            let mtime =
                jonin_state::unix_nanos_to_ninja_mtime(jonin_fs::stat_path(&out_full)?.mtime_nanos);
            let src_rel = format!("src/m{s:02}/unit_{i:06}.cpp");
            let hdr_rel = format!("src/m{s:02}/hdr_{hdr_idx:04}.h");
            deps_log.record_deps(&out_rel, mtime, &[&src_rel, &hdr_rel]);
            let cmd = if i % 8 == 0 {
                format!(
                    "clang-cl -O2 -Wall -Wextra -Isrc/include -Igen/include -DMODULE_{s} -DUNIT_{i} -c {src_rel} -o {out_rel}"
                )
            } else {
                format!(
                    "clang-cl -O2 -Wall -Wextra -Isrc/include -Igen/include -c {src_rel} -o {out_rel}"
                )
            };
            build_log.record(jonin_state::NinjaLogEntry {
                start_ms: 0,
                end_ms: 50,
                mtime,
                output: out_rel,
                command_hash: jonin_state::ninja_command_hash(&cmd),
            });
        }
        deps_log.write_file(&dir.join(".ninja_deps"))?;
        thread::sleep(Duration::from_millis(25));
        let dll_full = dir.join("dist/libxul.dll");
        fs::write(&dll_full, b"dll")?;
        let dll_mtime =
            jonin_state::unix_nanos_to_ninja_mtime(jonin_fs::stat_path(&dll_full)?.mtime_nanos);
        let mut link_cmd = String::from("lld-link");
        for i in 0..edge_count {
            let s = i / per_sub;
            link_cmd.push_str(&format!(" obj/m{s:02}/unit_{i:06}.o"));
        }
        link_cmd.push_str(" /out:dist/libxul.dll");
        build_log.record(jonin_state::NinjaLogEntry {
            start_ms: 50,
            end_ms: 500,
            mtime: dll_mtime,
            output: String::from("dist/libxul.dll"),
            command_hash: jonin_state::ninja_command_hash(&link_cmd),
        });
        build_log.write_all_v7(&dir.join(".ninja_log"))?;
    }

    write!(root, "build dist/libxul.dll: link")?;
    for i in 0..edge_count {
        let s = i / per_sub;
        write!(root, " obj/m{s:02}/unit_{i:06}.o")?;
    }
    writeln!(root)?;
    writeln!(root, "default dist/libxul.dll")?;
    root.flush()
}

struct TimedRun {
    elapsed: Duration,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    peak_rss_bytes: u64,
}

fn run_timed(bin: &Path, dir: &Path, args: &[&str]) -> io::Result<(Duration, Vec<u8>, Vec<u8>)> {
    let run = run_timed_with_rss(bin, dir, args)?;
    Ok((run.elapsed, run.stdout, run.stderr))
}

fn run_timed_with_rss(bin: &Path, dir: &Path, args: &[&str]) -> io::Result<TimedRun> {
    use std::io::Read as _;

    let start = Instant::now();
    let mut child = Command::new(bin)
        .current_dir(dir)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;

    let mut out_pipe = child.stdout.take();
    let mut err_pipe = child.stderr.take();
    let (stdout, stderr) = thread::scope(|s| {
        let err_handle = s.spawn(move || {
            let mut buf = Vec::new();
            if let Some(ref mut r) = err_pipe {
                let _ = r.read_to_end(&mut buf);
            }
            buf
        });
        let mut out_buf = Vec::new();
        if let Some(ref mut r) = out_pipe {
            let _ = r.read_to_end(&mut out_buf);
        }
        let err_buf = err_handle.join().unwrap_or_default();
        (out_buf, err_buf)
    });

    let status = child.wait()?;
    let elapsed = start.elapsed();
    let peak_rss_bytes = query_child_peak_rss(&child);
    if !status.success() {
        let err_text = String::from_utf8_lossy(&stderr);
        return Err(io::Error::other(format!(
            "{} {:?} failed ({status}): {err_text}",
            bin.display(),
            args,
        )));
    }
    Ok(TimedRun {
        elapsed,
        stdout,
        stderr,
        peak_rss_bytes,
    })
}

#[cfg(windows)]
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

#[cfg(windows)]
extern "system" {
    fn K32GetProcessMemoryInfo(
        process: *mut std::ffi::c_void,
        ppsmem_counters: *mut ProcessMemoryCounters,
        cb: u32,
    ) -> i32;
    fn OpenProcess(
        desired_access: u32,
        inherit_handle: i32,
        process_id: u32,
    ) -> *mut std::ffi::c_void;
    fn CloseHandle(handle: *mut std::ffi::c_void) -> i32;
}

#[cfg(windows)]
fn query_handle_rss(handle: *mut std::ffi::c_void) -> Option<(u64, u64)> {
    let mut counters = ProcessMemoryCounters {
        cb: std::mem::size_of::<ProcessMemoryCounters>() as u32,
        ..ProcessMemoryCounters::default()
    };
    let ok = unsafe {
        K32GetProcessMemoryInfo(
            handle,
            &raw mut counters,
            std::mem::size_of::<ProcessMemoryCounters>() as u32,
        )
    };
    (ok != 0).then_some((
        counters.working_set_size as u64,
        counters.peak_working_set_size as u64,
    ))
}

#[cfg(windows)]
fn query_child_peak_rss(child: &std::process::Child) -> u64 {
    use std::os::windows::io::AsRawHandle;
    query_handle_rss(child.as_raw_handle()).map_or(0, |(_, peak)| peak)
}

#[cfg(not(windows))]
fn query_child_peak_rss(_child: &std::process::Child) -> u64 {
    0
}

#[cfg(windows)]
fn query_pid_rss(pid: u32) -> Option<(u64, u64)> {
    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if handle.is_null() {
        return None;
    }
    let res = query_handle_rss(handle);
    unsafe {
        let _ = CloseHandle(handle);
    }
    res
}

#[cfg(target_os = "linux")]
fn query_pid_rss(pid: u32) -> Option<(u64, u64)> {
    let text = fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    let mut rss = 0u64;
    let mut hwm = 0u64;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:") {
            rss = rest.split_whitespace().next()?.parse::<u64>().ok()? * 1024;
        } else if let Some(rest) = line.strip_prefix("VmHWM:") {
            hwm = rest.split_whitespace().next()?.parse::<u64>().ok()? * 1024;
        }
    }
    (rss > 0).then_some((rss, hwm.max(rss)))
}

#[cfg(not(any(windows, target_os = "linux")))]
fn query_pid_rss(_pid: u32) -> Option<(u64, u64)> {
    None
}

fn query_watchman_pid() -> Option<u32> {
    let out = Command::new("watchman")
        .arg("get-pid")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = std::str::from_utf8(&out.stdout).ok()?;
    let after = text.split("\"pid\"").nth(1)?;
    let digits: String = after
        .chars()
        .skip_while(|c| !c.is_ascii_digit())
        .take_while(char::is_ascii_digit)
        .collect();
    digits.parse::<u32>().ok()
}

fn median_u64(samples: &mut [u64]) -> u64 {
    samples.sort_unstable();
    samples[samples.len() / 2]
}

fn mib(bytes: u64) -> f64 {
    bytes as f64 / (1024.0 * 1024.0)
}

fn median(samples: &mut [Duration]) -> Duration {
    samples.sort_unstable();
    samples[samples.len() / 2]
}

fn run_parse_group(args: &Args, ninja: &Path, jonin: &Path) -> io::Result<()> {
    let temp_dir;
    let work_dir = if let Some(dir) = &args.manifest_dir {
        dir.as_path()
    } else {
        temp_dir = std::env::temp_dir().join(format!("jonin-bench-parse-{}", std::process::id()));
        generate_synthetic_manifest(&temp_dir, args.edges, false)?;
        temp_dir.as_path()
    };

    let snap_path = work_dir.join(".jonin_graph_bench");
    let _ = fs::remove_file(&snap_path);
    let _ = fs::remove_file(work_dir.join(".jonin_db"));

    let (_, ninja_rules, _) = run_timed(ninja, work_dir, &["-t", "rules"])?;
    let (_, jonin_rules, _) = run_timed(jonin, work_dir, &["-t", "rules"])?;
    let mut ninja_lines: Vec<&str> = std::str::from_utf8(&ninja_rules)
        .unwrap_or("")
        .lines()
        .collect();
    let mut jonin_lines: Vec<&str> = std::str::from_utf8(&jonin_rules)
        .unwrap_or("")
        .lines()
        .collect();
    ninja_lines.sort_unstable();
    jonin_lines.sort_unstable();
    if ninja_lines != jonin_lines {
        return Err(io::Error::other(format!(
            "rule mismatch: ninja={ninja_lines:?}, jonin={jonin_lines:?}"
        )));
    }

    let snap_str = snap_path.to_str().expect("UTF-8 snapshot path");
    let _ = run_timed(jonin, work_dir, &["--snapshot", snap_str, "-t", "rules"])?;

    let passes = args.passes.max(1);
    let mut ninja_times = Vec::with_capacity(passes);
    let mut jonin_parse_times = Vec::with_capacity(passes);
    let mut jonin_snap_times = Vec::with_capacity(passes);

    for pass in 0..passes {
        if pass % 2 == 0 {
            ninja_times.push(run_timed(ninja, work_dir, &["-t", "rules"])?.0);
            jonin_parse_times.push(run_timed(jonin, work_dir, &["-t", "rules"])?.0);
            jonin_snap_times
                .push(run_timed(jonin, work_dir, &["--snapshot", snap_str, "-t", "rules"])?.0);
        } else {
            jonin_snap_times
                .push(run_timed(jonin, work_dir, &["--snapshot", snap_str, "-t", "rules"])?.0);
            jonin_parse_times.push(run_timed(jonin, work_dir, &["-t", "rules"])?.0);
            ninja_times.push(run_timed(ninja, work_dir, &["-t", "rules"])?.0);
        }
    }

    let ninja_med = median(&mut ninja_times).as_secs_f64() * 1000.0;
    let jonin_parse_med = median(&mut jonin_parse_times).as_secs_f64() * 1000.0;
    let jonin_snap_med = median(&mut jonin_snap_times).as_secs_f64() * 1000.0;
    let snap_mib = fs::metadata(&snap_path).map_or(0.0, |m| m.len() as f64 / (1024.0 * 1024.0));

    println!(
        "parse benchmark ({} edges, {passes} alternating passes, median; ratio = jonin/ninja):",
        args.edges
    );
    println!("  {:<34} {:>10.2} ms  (1.00x)", "ninja -t rules", ninja_med);
    println!(
        "  {:<34} {:>10.2} ms  ({:.2}x)",
        "jonin -t rules (cold parse)",
        jonin_parse_med,
        jonin_parse_med / ninja_med
    );
    println!(
        "  {:<34} {:>10.2} ms  ({:.2}x, snapshot {:.2} MiB)",
        "jonin -t rules (snapshot)",
        jonin_snap_med,
        jonin_snap_med / ninja_med,
        snap_mib
    );

    let _ = fs::remove_file(&snap_path);
    let _ = fs::remove_file(work_dir.join(".jonin_db"));
    if args.manifest_dir.is_none() {
        let _ = fs::remove_dir_all(work_dir);
    }
    Ok(())
}

fn run_null_group(args: &Args, ninja: &Path, jonin: &Path) -> io::Result<()> {
    let temp_dir;
    let work_dir = if let Some(dir) = &args.manifest_dir {
        dir.as_path()
    } else {
        temp_dir = std::env::temp_dir().join(format!("jonin-bench-null-{}", std::process::id()));
        generate_synthetic_manifest(&temp_dir, args.null_edges, true)?;
        temp_dir.as_path()
    };

    let snap_path = work_dir.join(".jonin_graph_null");
    let snap_str = snap_path.to_str().expect("UTF-8 snapshot path");
    let _ = fs::remove_file(&snap_path);
    let _ = fs::remove_file(work_dir.join(".jonin_db"));

    let (_, ninja_out, ninja_err) = run_timed(ninja, work_dir, &["-n", "-d", "explain"])?;
    let (_, jonin_out, jonin_err) =
        run_timed(jonin, work_dir, &["-n", "--watchman=off", "-d", "explain"])?;
    let ninja_text = String::from_utf8_lossy(&ninja_out);
    let jonin_text = String::from_utf8_lossy(&jonin_out);
    if !ninja_text.contains("no work to do") || !jonin_text.contains("no work to do") {
        let ne = String::from_utf8_lossy(&ninja_err);
        let je = String::from_utf8_lossy(&jonin_err);
        return Err(io::Error::other(format!(
            "null build not clean:\n  ninja stderr: {}\n  jonin stderr: {}",
            ne.lines().take(5).collect::<Vec<_>>().join(" | "),
            je.lines().take(5).collect::<Vec<_>>().join(" | "),
        )));
    }

    // Prime snapshot + db once.
    let _ = run_timed(
        jonin,
        work_dir,
        &["-n", "--watchman=off", "--snapshot", snap_str],
    )?;

    let passes = args.passes.max(1);
    let mut ninja_times = Vec::with_capacity(passes);
    let mut jonin_stat_times = Vec::with_capacity(passes);
    let mut jonin_snap_stat_times = Vec::with_capacity(passes);

    for pass in 0..passes {
        if pass % 2 == 0 {
            ninja_times.push(run_timed(ninja, work_dir, &["-n"])?.0);
            jonin_stat_times.push(run_timed(jonin, work_dir, &["-n", "--watchman=off"])?.0);
            jonin_snap_stat_times.push(
                run_timed(
                    jonin,
                    work_dir,
                    &["-n", "--watchman=off", "--snapshot", snap_str],
                )?
                .0,
            );
        } else {
            jonin_snap_stat_times.push(
                run_timed(
                    jonin,
                    work_dir,
                    &["-n", "--watchman=off", "--snapshot", snap_str],
                )?
                .0,
            );
            jonin_stat_times.push(run_timed(jonin, work_dir, &["-n", "--watchman=off"])?.0);
            ninja_times.push(run_timed(ninja, work_dir, &["-n"])?.0);
        }
    }

    // Check if Watchman is running; if so, prime clock and measure Watchman delta mode.
    let mut jonin_watchman_times = Vec::new();
    let wm_prime = run_timed(
        jonin,
        work_dir,
        &[
            "-n",
            "--watchman=force",
            "--snapshot",
            snap_str,
            "-d",
            "stats",
        ],
    );
    if wm_prime.is_ok() {
        let mut saw_delta = false;
        for _ in 0..passes {
            let (dur, _, stderr) = run_timed(
                jonin,
                work_dir,
                &[
                    "-n",
                    "--watchman=force",
                    "--snapshot",
                    snap_str,
                    "-d",
                    "stats",
                ],
            )?;
            if String::from_utf8_lossy(&stderr).contains("watchman_delta=true") {
                saw_delta = true;
            }
            jonin_watchman_times.push(dur);
        }
        if !saw_delta {
            jonin_watchman_times.clear();
        }
    }

    let ninja_med = median(&mut ninja_times).as_secs_f64() * 1000.0;
    let jonin_stat_med = median(&mut jonin_stat_times).as_secs_f64() * 1000.0;
    let jonin_snap_stat_med = median(&mut jonin_snap_stat_times).as_secs_f64() * 1000.0;

    println!(
        "null build benchmark ({} materialized edges, {passes} alternating passes, median; ratio = jonin/ninja):",
        args.null_edges
    );
    println!("  {:<34} {:>10.2} ms  (1.00x)", "ninja -n", ninja_med);
    println!(
        "  {:<34} {:>10.2} ms  ({:.2}x)",
        "jonin -n (cold parse + rayon)",
        jonin_stat_med,
        jonin_stat_med / ninja_med
    );
    println!(
        "  {:<34} {:>10.2} ms  ({:.2}x)",
        "jonin -n (snapshot + rayon)",
        jonin_snap_stat_med,
        jonin_snap_stat_med / ninja_med
    );
    if jonin_watchman_times.is_empty() {
        println!("  jonin -n (snapshot + watchman)      skipped (no watchman daemon running)");
    } else {
        let wm_med = median(&mut jonin_watchman_times).as_secs_f64() * 1000.0;
        println!(
            "  {:<34} {:>10.2} ms  ({:.2}x)",
            "jonin -n (snapshot + watchman)",
            wm_med,
            wm_med / ninja_med
        );
    }

    if wm_prime.is_ok() && args.manifest_dir.is_none() {
        let _ = Command::new("watchman")
            .arg("watch-del")
            .arg(work_dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    let _ = fs::remove_file(&snap_path);
    let _ = fs::remove_file(work_dir.join(".jonin_db"));
    if args.manifest_dir.is_none() {
        let _ = fs::remove_dir_all(work_dir);
    }
    Ok(())
}

fn self_exe_for_ninja() -> io::Result<String> {
    let exe = std::env::current_exe()?;
    Ok(exe.to_string_lossy().replace('$', "$$"))
}

fn generate_incremental_manifest(dir: &Path, edge_count: usize, self_exe: &str) -> io::Result<()> {
    let _ = fs::remove_dir_all(dir);
    fs::create_dir_all(dir.join("src"))?;
    fs::create_dir_all(dir.join("obj"))?;
    fs::create_dir_all(dir.join("dist"))?;

    let mut manifest = BufWriter::new(File::create(dir.join("build.ninja"))?);
    writeln!(manifest, "ninja_required_version = 1.12")?;
    writeln!(manifest, "rule cc")?;
    writeln!(
        manifest,
        "  command = \"{self_exe}\" --exec-copy-in $in --exec-out $out --exec-depfile $out.d"
    )?;
    writeln!(manifest, "  depfile = $out.d")?;
    writeln!(manifest, "  deps = gcc")?;
    writeln!(manifest)?;
    writeln!(manifest, "rule link")?;
    writeln!(manifest, "  command = \"{self_exe}\" --exec-out $out")?;
    writeln!(manifest)?;

    for i in 0..edge_count {
        let src = format!("src/unit_{i:04}.c");
        let obj = format!("obj/unit_{i:04}.o");
        fs::write(dir.join(&src), format!("int u{i} = 0;\n"))?;
        writeln!(manifest, "build {obj}: cc {src}")?;
    }

    write!(manifest, "build dist/app.out: link")?;
    for i in 0..edge_count {
        write!(manifest, " obj/unit_{i:04}.o")?;
    }
    writeln!(manifest)?;
    writeln!(manifest, "default dist/app.out")?;
    manifest.flush()
}

fn run_incremental_group(args: &Args, ninja: &Path, jonin: &Path) -> io::Result<()> {
    let self_exe = self_exe_for_ninja()?;
    let pid = std::process::id();
    let dir_ninja = std::env::temp_dir().join(format!("jonin-bench-inc-ninja-{pid}"));
    let dir_jonin = std::env::temp_dir().join(format!("jonin-bench-inc-jonin-{pid}"));
    let dir_digest = std::env::temp_dir().join(format!("jonin-bench-inc-digest-{pid}"));

    generate_incremental_manifest(&dir_ninja, args.inc_edges, &self_exe)?;
    generate_incremental_manifest(&dir_jonin, args.inc_edges, &self_exe)?;
    generate_incremental_manifest(&dir_digest, args.inc_edges, &self_exe)?;

    let snap_jonin = dir_jonin.join(".jonin_graph_inc");
    let snap_jonin_str = snap_jonin.to_str().expect("UTF-8 path");
    let snap_digest = dir_digest.join(".jonin_graph_dig");
    let snap_digest_str = snap_digest.to_str().expect("UTF-8 path");

    // Clean builds in each workspace.
    let _ = run_timed(ninja, &dir_ninja, &[])?;
    let _ = run_timed(
        jonin,
        &dir_jonin,
        &["--watchman=off", "--snapshot", snap_jonin_str],
    )?;
    let _ = run_timed(
        jonin,
        &dir_digest,
        &["--watchman=off", "--digest", "--snapshot", snap_digest_str],
    )?;

    // Verify bidirectional .ninja_log v8 + .ninja_deps v4 compatibility:
    // stock/fork ninja must consider jonin's built directory completely clean.
    let (_, compat_out, compat_err) = run_timed(ninja, &dir_jonin, &["-n", "-d", "explain"])?;
    if !String::from_utf8_lossy(&compat_out).contains("no work to do") {
        return Err(io::Error::other(format!(
            "ninja did not see jonin build as clean: {}",
            String::from_utf8_lossy(&compat_err)
                .lines()
                .take(5)
                .collect::<Vec<_>>()
                .join(" | ")
        )));
    }

    let passes = args.passes.max(1);
    let mut ninja_1 = Vec::with_capacity(passes);
    let mut jonin_1 = Vec::with_capacity(passes);
    let mut ninja_10 = Vec::with_capacity(passes);
    let mut jonin_10 = Vec::with_capacity(passes);
    let mut ninja_touch10 = Vec::with_capacity(passes);
    let mut jonin_digest_touch10 = Vec::with_capacity(passes);

    for pass in 0..passes {
        thread::sleep(Duration::from_millis(25));
        let body = format!("int u0 = {};\n", pass + 1);
        fs::write(dir_ninja.join("src/unit_0000.c"), &body)?;
        fs::write(dir_jonin.join("src/unit_0000.c"), &body)?;
        if pass % 2 == 0 {
            ninja_1.push(run_timed(ninja, &dir_ninja, &[])?.0);
            jonin_1.push(
                run_timed(
                    jonin,
                    &dir_jonin,
                    &["--watchman=off", "--snapshot", snap_jonin_str],
                )?
                .0,
            );
        } else {
            jonin_1.push(
                run_timed(
                    jonin,
                    &dir_jonin,
                    &["--watchman=off", "--snapshot", snap_jonin_str],
                )?
                .0,
            );
            ninja_1.push(run_timed(ninja, &dir_ninja, &[])?.0);
        }

        thread::sleep(Duration::from_millis(25));
        let touch_count = 10.min(args.inc_edges);
        for i in 0..touch_count {
            let rel = format!("src/unit_{i:04}.c");
            let content = format!("int u{i} = {};\n", pass + 100);
            fs::write(dir_ninja.join(&rel), &content)?;
            fs::write(dir_jonin.join(&rel), &content)?;
        }
        if pass % 2 == 0 {
            ninja_10.push(run_timed(ninja, &dir_ninja, &[])?.0);
            jonin_10.push(
                run_timed(
                    jonin,
                    &dir_jonin,
                    &["--watchman=off", "--snapshot", snap_jonin_str],
                )?
                .0,
            );
        } else {
            jonin_10.push(
                run_timed(
                    jonin,
                    &dir_jonin,
                    &["--watchman=off", "--snapshot", snap_jonin_str],
                )?
                .0,
            );
            ninja_10.push(run_timed(ninja, &dir_ninja, &[])?.0);
        }

        // Same-content touch on 10 inputs: ninja rebuilds 11 edges, jonin --digest skips all.
        thread::sleep(Duration::from_millis(25));
        for i in 0..touch_count {
            let rel = format!("src/unit_{i:04}.c");
            let existing_ninja = fs::read(dir_ninja.join(&rel))?;
            fs::write(dir_ninja.join(&rel), existing_ninja)?;
            let existing_dig = fs::read(dir_digest.join(&rel))?;
            fs::write(dir_digest.join(&rel), existing_dig)?;
        }
        ninja_touch10.push(run_timed(ninja, &dir_ninja, &[])?.0);
        let (dig_dur, dig_out, _) = run_timed(
            jonin,
            &dir_digest,
            &["--watchman=off", "--digest", "--snapshot", snap_digest_str],
        )?;
        if !String::from_utf8_lossy(&dig_out).contains("no work to do") {
            return Err(io::Error::other(
                "jonin --digest did not skip unchanged content touch",
            ));
        }
        jonin_digest_touch10.push(dig_dur);
    }

    let n1 = median(&mut ninja_1).as_secs_f64() * 1000.0;
    let j1 = median(&mut jonin_1).as_secs_f64() * 1000.0;
    let n10 = median(&mut ninja_10).as_secs_f64() * 1000.0;
    let j10 = median(&mut jonin_10).as_secs_f64() * 1000.0;
    let nt10 = median(&mut ninja_touch10).as_secs_f64() * 1000.0;
    let jt10 = median(&mut jonin_digest_touch10).as_secs_f64() * 1000.0;

    println!(
        "incremental build benchmark ({} edges, {passes} alternating passes, median; ninja compat verified; ratio = jonin/ninja):",
        args.inc_edges
    );
    println!(
        "  {:<38} {:>10.2} ms  (1.00x)",
        "ninja (1 changed input)", n1
    );
    println!(
        "  {:<38} {:>10.2} ms  ({:.2}x)",
        "jonin (1 changed input, snapshot)",
        j1,
        j1 / n1
    );
    println!(
        "  {:<38} {:>10.2} ms  (1.00x)",
        "ninja (10 changed inputs)", n10
    );
    println!(
        "  {:<38} {:>10.2} ms  ({:.2}x)",
        "jonin (10 changed inputs, snapshot)",
        j10,
        j10 / n10
    );
    println!(
        "  {:<38} {:>10.2} ms  (1.00x)",
        "ninja (10 same-content touches)", nt10
    );
    println!(
        "  {:<38} {:>10.2} ms  ({:.2}x)",
        "jonin --digest (10 same-content)",
        jt10,
        jt10 / nt10
    );

    let _ = fs::remove_dir_all(&dir_ninja);
    let _ = fs::remove_dir_all(&dir_jonin);
    let _ = fs::remove_dir_all(&dir_digest);
    Ok(())
}

fn run_sched_group(
    args: &Args,
    ninja: &Path,
    ninja_og: Option<&Path>,
    jonin: &Path,
) -> io::Result<()> {
    const SHORT_COUNT: usize = 12;
    const HEAVY_COUNT: usize = 2;
    const SHORT_MS: u64 = 60;
    const HEAVY_MS: u64 = 350;

    let self_exe = self_exe_for_ninja()?;
    let work_dir = std::env::temp_dir().join(format!("jonin-bench-sched-{}", std::process::id()));
    let _ = fs::remove_dir_all(&work_dir);
    fs::create_dir_all(work_dir.join("obj"))?;

    let mut manifest = BufWriter::new(File::create(work_dir.join("build.ninja"))?);
    writeln!(manifest, "ninja_required_version = 1.12")?;
    writeln!(manifest, "rule work")?;
    writeln!(
        manifest,
        "  command = \"{self_exe}\" --exec-sleep-ms $ms --exec-out $out"
    )?;
    writeln!(manifest)?;

    let mut all_outs = Vec::new();
    let mut seed_log = String::from("# ninja log v8\n");

    for i in 0..SHORT_COUNT {
        let out = format!("obj/short_{i:02}.o");
        writeln!(manifest, "build {out}: work")?;
        writeln!(manifest, "  ms = {SHORT_MS}")?;
        use std::fmt::Write as _;
        let _ = writeln!(seed_log, "0\t50\t1\t{out}\tdeadbeef");
        all_outs.push(out);
    }
    for i in 0..HEAVY_COUNT {
        let out = format!("obj/heavy_{i:02}.o");
        writeln!(manifest, "build {out}: work")?;
        writeln!(manifest, "  ms = {HEAVY_MS}")?;
        use std::fmt::Write as _;
        let _ = writeln!(seed_log, "0\t65000\t1\t{out}\tdeadbeef");
        all_outs.push(out);
    }

    writeln!(manifest, "build all: phony {}", all_outs.join(" "))?;
    writeln!(manifest, "default all")?;
    manifest.flush()?;
    drop(manifest);
    fs::write(work_dir.join("seed.log"), seed_log)?;

    let clean_outputs = |dir: &Path| -> io::Result<()> {
        let _ = fs::remove_dir_all(dir.join("obj"));
        fs::create_dir_all(dir.join("obj"))?;
        let _ = fs::remove_file(dir.join(".ninja_log"));
        let _ = fs::remove_file(dir.join(".jonin_db"));
        Ok(())
    };

    let passes = args.passes.clamp(1, 3);
    let mut og_times = Vec::new();
    let mut fork_times = Vec::with_capacity(passes);
    let mut jonin_times = Vec::with_capacity(passes);

    for _ in 0..passes {
        if let Some(og) = ninja_og {
            clean_outputs(&work_dir)?;
            og_times.push(run_timed(og, &work_dir, &["-j", "4"])?.0);
        }

        clean_outputs(&work_dir)?;
        fork_times.push(
            run_timed(
                ninja,
                &work_dir,
                &[
                    "-j",
                    "4",
                    "--seed-edge-weights=seed.log",
                    "--jobserver-pool",
                ],
            )?
            .0,
        );

        clean_outputs(&work_dir)?;
        jonin_times.push(
            run_timed(
                jonin,
                &work_dir,
                &[
                    "-j",
                    "4",
                    "--seed-edge-weights=seed.log",
                    "--jobserver-pool",
                    "--watchman=off",
                ],
            )?
            .0,
        );
    }

    let fork_med = median(&mut fork_times).as_secs_f64() * 1000.0;
    let jonin_med = median(&mut jonin_times).as_secs_f64() * 1000.0;

    println!(
        "sched benchmark ({SHORT_COUNT}x{SHORT_MS}ms + {HEAVY_COUNT}x{HEAVY_MS}ms, -j4, {passes} passes, median; ratio = time/ref):"
    );
    if og_times.is_empty() {
        println!(
            "  {:<42} {:>10.2} ms  (1.00x)",
            "ninja fork -j4 (seed weights + jobserver)", fork_med
        );
        println!(
            "  {:<42} {:>10.2} ms  ({:.2}x)",
            "jonin -j4 (seed weights + jobserver)",
            jonin_med,
            jonin_med / fork_med
        );
    } else {
        let og_med = median(&mut og_times).as_secs_f64() * 1000.0;
        println!(
            "  {:<42} {:>10.2} ms  (1.00x)",
            "ninja-og -j4 (unweighted)", og_med
        );
        println!(
            "  {:<42} {:>10.2} ms  ({:.2}x vs og)",
            "ninja fork -j4 (seed weights + jobserver)",
            fork_med,
            fork_med / og_med
        );
        println!(
            "  {:<42} {:>10.2} ms  ({:.2}x vs og, {:.2}x vs fork)",
            "jonin -j4 (seed weights + jobserver)",
            jonin_med,
            jonin_med / og_med,
            jonin_med / fork_med
        );
    }

    let _ = fs::remove_dir_all(&work_dir);
    Ok(())
}

fn run_memory_group(args: &Args, ninja: &Path, jonin: &Path) -> io::Result<()> {
    let pid = std::process::id();
    let passes = args.passes.clamp(1, 5);

    // 1. Parse peak RSS on synthetic 30k-edge manifest.
    let parse_dir = std::env::temp_dir().join(format!("jonin-bench-mem-parse-{pid}"));
    generate_synthetic_manifest(&parse_dir, args.edges, false)?;
    let parse_snap = parse_dir.join(".jonin_graph_mem");
    let parse_snap_str = parse_snap.to_str().expect("UTF-8 path");
    let _ = run_timed_with_rss(
        jonin,
        &parse_dir,
        &["--snapshot", parse_snap_str, "-t", "rules"],
    )?;

    let mut ninja_parse_rss = Vec::with_capacity(passes);
    let mut jonin_parse_rss = Vec::with_capacity(passes);
    let mut jonin_snap_rss = Vec::with_capacity(passes);
    for _ in 0..passes {
        ninja_parse_rss
            .push(run_timed_with_rss(ninja, &parse_dir, &["-t", "rules"])?.peak_rss_bytes);
        jonin_parse_rss
            .push(run_timed_with_rss(jonin, &parse_dir, &["-t", "rules"])?.peak_rss_bytes);
        jonin_snap_rss.push(
            run_timed_with_rss(
                jonin,
                &parse_dir,
                &["--snapshot", parse_snap_str, "-t", "rules"],
            )?
            .peak_rss_bytes,
        );
    }

    // 2. Null build peak RSS + Watchman daemon RSS (baseline, average, peak, delta).
    let null_dir = std::env::temp_dir().join(format!("jonin-bench-mem-null-{pid}"));
    generate_synthetic_manifest(&null_dir, args.null_edges, true)?;
    let null_snap = null_dir.join(".jonin_graph_mem_null");
    let null_snap_str = null_snap.to_str().expect("UTF-8 path");
    let _ = run_timed_with_rss(
        jonin,
        &null_dir,
        &["-n", "--watchman=off", "--snapshot", null_snap_str],
    )?;

    let mut ninja_null_rss = Vec::with_capacity(passes);
    let mut jonin_null_rayon_rss = Vec::with_capacity(passes);
    for _ in 0..passes {
        ninja_null_rss.push(run_timed_with_rss(ninja, &null_dir, &["-n"])?.peak_rss_bytes);
        jonin_null_rayon_rss.push(
            run_timed_with_rss(
                jonin,
                &null_dir,
                &["-n", "--watchman=off", "--snapshot", null_snap_str],
            )?
            .peak_rss_bytes,
        );
    }

    let wm_pid = query_watchman_pid();
    let wm_baseline = wm_pid.and_then(query_pid_rss).map(|(cur, _)| cur);
    let mut jonin_null_wm_rss = Vec::new();
    let mut wm_samples: Vec<u64> = Vec::new();
    let mut wm_peak_during = 0u64;

    let wm_prime = run_timed_with_rss(
        jonin,
        &null_dir,
        &["-n", "--watchman=force", "--snapshot", null_snap_str],
    );
    if wm_prime.is_ok() {
        let active_wm_pid = wm_pid.or_else(query_watchman_pid);
        for _ in 0..passes {
            let run = run_timed_with_rss(
                jonin,
                &null_dir,
                &["-n", "--watchman=force", "--snapshot", null_snap_str],
            )?;
            jonin_null_wm_rss.push(run.peak_rss_bytes);
            if let Some((cur, _)) = active_wm_pid.and_then(query_pid_rss) {
                wm_samples.push(cur);
                if cur > wm_peak_during {
                    wm_peak_during = cur;
                }
            }
        }
        let _ = Command::new("watchman")
            .arg("watch-del")
            .arg(&null_dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }

    let n_parse = median_u64(&mut ninja_parse_rss);
    let j_parse = median_u64(&mut jonin_parse_rss);
    let j_snap = median_u64(&mut jonin_snap_rss);
    let n_null = median_u64(&mut ninja_null_rss);
    let j_null_rayon = median_u64(&mut jonin_null_rayon_rss);

    println!("memory benchmark (peak RSS, {passes} passes, median; ratio = jonin/ninja):");
    println!(
        "  {:<42} {:>8.2} MiB  (1.00x)",
        format!("ninja -t rules ({} edges)", args.edges),
        mib(n_parse)
    );
    println!(
        "  {:<42} {:>8.2} MiB  ({:.2}x)",
        "jonin -t rules (cold parse)",
        mib(j_parse),
        j_parse as f64 / n_parse.max(1) as f64
    );
    println!(
        "  {:<42} {:>8.2} MiB  ({:.2}x)",
        "jonin -t rules (snapshot)",
        mib(j_snap),
        j_snap as f64 / n_parse.max(1) as f64
    );
    println!(
        "  {:<42} {:>8.2} MiB  (1.00x)",
        format!("ninja -n ({} edges)", args.null_edges),
        mib(n_null)
    );
    println!(
        "  {:<42} {:>8.2} MiB  ({:.2}x)",
        "jonin -n (snapshot + rayon)",
        mib(j_null_rayon),
        j_null_rayon as f64 / n_null.max(1) as f64
    );
    if !jonin_null_wm_rss.is_empty() {
        let j_null_wm = median_u64(&mut jonin_null_wm_rss);
        println!(
            "  {:<42} {:>8.2} MiB  ({:.2}x)",
            "jonin -n (snapshot + watchman)",
            mib(j_null_wm),
            j_null_wm as f64 / n_null.max(1) as f64
        );
        if !wm_samples.is_empty() {
            let avg = wm_samples.iter().sum::<u64>() / wm_samples.len() as u64;
            let base = wm_baseline.unwrap_or(avg);
            let delta_avg = avg.saturating_sub(base);
            let delta_peak = wm_peak_during.saturating_sub(base);
            println!(
                "  {:<42} avg {:>6.2} MiB, peak {:>6.2} MiB (baseline {:>5.2} MiB, +{:>.2} avg / +{:>.2} peak MiB)",
                "watchman daemon RSS (watching 5k tree)",
                mib(avg),
                mib(wm_peak_during),
                mib(base),
                mib(delta_avg),
                mib(delta_peak),
            );
            let combined_peak = j_null_wm + delta_peak;
            println!(
                "  {:<42} {:>8.2} MiB  ({:.2}x vs ninja -n)",
                "jonin + watchman tree delta (peak)",
                mib(combined_peak),
                combined_peak as f64 / n_null.max(1) as f64
            );
        }
    }

    let _ = fs::remove_dir_all(&parse_dir);
    let _ = fs::remove_dir_all(&null_dir);
    Ok(())
}

fn handle_helper_mode(args: &Args) -> Option<io::Result<()>> {
    let out = args.exec_out.as_ref()?;
    Some((|| -> io::Result<()> {
        if let Some(ms) = args.exec_sleep_ms {
            thread::sleep(Duration::from_millis(ms));
        }
        if let Some(parent) = out.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }
        if let Some(src) = &args.exec_copy_in {
            let bytes = fs::read(src)?;
            fs::write(out, bytes)?;
            if let Some(depfile) = &args.exec_depfile {
                let out_s = out.to_string_lossy().replace('\\', "/");
                let src_s = src.to_string_lossy().replace('\\', "/");
                fs::write(depfile, format!("{out_s}: {src_s}\n"))?;
            }
        } else {
            fs::write(out, b"ok\n")?;
        }
        Ok(())
    })())
}

fn main() {
    let args = Args::parse();
    if let Some(res) = handle_helper_mode(&args) {
        if let Err(err) = res {
            eprintln!("bench-compare helper error: {err}");
            std::process::exit(1);
        }
        return;
    }

    let ninja = args.ninja_path.clone().unwrap_or_else(default_ninja_path);
    let ninja_og = args.ninja_og_path.clone().or_else(default_ninja_og_path);
    let jonin = args.jonin_path.clone().unwrap_or_else(default_jonin_path);

    let groups: Vec<&str> = args.only.split(',').map(str::trim).collect();
    for group in groups {
        match group {
            "parse" => {
                if let Err(err) = run_parse_group(&args, &ninja, &jonin) {
                    eprintln!("bench-compare: {err}");
                    std::process::exit(1);
                }
            }
            "null" => {
                if let Err(err) = run_null_group(&args, &ninja, &jonin) {
                    eprintln!("bench-compare: {err}");
                    std::process::exit(1);
                }
            }
            "incremental" => {
                if let Err(err) = run_incremental_group(&args, &ninja, &jonin) {
                    eprintln!("bench-compare: {err}");
                    std::process::exit(1);
                }
            }
            "sched" => {
                if let Err(err) = run_sched_group(&args, &ninja, ninja_og.as_deref(), &jonin) {
                    eprintln!("bench-compare: {err}");
                    std::process::exit(1);
                }
            }
            "memory" => {
                if let Err(err) = run_memory_group(&args, &ninja, &jonin) {
                    eprintln!("bench-compare: {err}");
                    std::process::exit(1);
                }
            }
            other => {
                eprintln!("bench-compare: unknown group '{other}'");
                std::process::exit(1);
            }
        }
    }
}
