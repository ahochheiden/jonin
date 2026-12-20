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
        default_value_t = 5,
        help = "Alternating passes to run (reports median)"
    )]
    passes: usize,

    #[arg(
        long,
        default_value = "parse,null",
        help = "Comma separated groups to run (parse,null)"
    )]
    only: String,
}

fn default_ninja_path() -> PathBuf {
    let local = PathBuf::from("D:/mozilla-source/ninja.exe");
    if local.exists() {
        return local;
    }
    PathBuf::from(if cfg!(windows) { "ninja.exe" } else { "ninja" })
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

fn run_timed(bin: &Path, dir: &Path, args: &[&str]) -> io::Result<(Duration, Vec<u8>, Vec<u8>)> {
    let start = Instant::now();
    let out = Command::new(bin)
        .current_dir(dir)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()?;
    let elapsed = start.elapsed();
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(io::Error::other(format!(
            "{} {:?} failed ({}): {stderr}",
            bin.display(),
            args,
            out.status
        )));
    }
    Ok((elapsed, out.stdout, out.stderr))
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
        "parse benchmark ({} edges, {passes} alternating passes, median):",
        args.edges
    );
    println!("  {:<34} {:>10.2} ms  (1.00x)", "ninja -t rules", ninja_med);
    println!(
        "  {:<34} {:>10.2} ms  ({:.2}x)",
        "jonin -t rules (cold parse)",
        jonin_parse_med,
        ninja_med / jonin_parse_med
    );
    println!(
        "  {:<34} {:>10.2} ms  ({:.2}x, snapshot {:.2} MiB)",
        "jonin -t rules (snapshot)",
        jonin_snap_med,
        ninja_med / jonin_snap_med,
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
        "null build benchmark ({} materialized edges, {passes} alternating passes, median):",
        args.null_edges
    );
    println!("  {:<34} {:>10.2} ms  (1.00x)", "ninja -n", ninja_med);
    println!(
        "  {:<34} {:>10.2} ms  ({:.2}x)",
        "jonin -n (cold parse + rayon)",
        jonin_stat_med,
        ninja_med / jonin_stat_med
    );
    println!(
        "  {:<34} {:>10.2} ms  ({:.2}x)",
        "jonin -n (snapshot + rayon)",
        jonin_snap_stat_med,
        ninja_med / jonin_snap_stat_med
    );
    if jonin_watchman_times.is_empty() {
        println!("  jonin -n (snapshot + watchman)      skipped (no watchman daemon running)");
    } else {
        let wm_med = median(&mut jonin_watchman_times).as_secs_f64() * 1000.0;
        println!(
            "  {:<34} {:>10.2} ms  ({:.2}x)",
            "jonin -n (snapshot + watchman)",
            wm_med,
            ninja_med / wm_med
        );
    }

    let _ = fs::remove_file(&snap_path);
    let _ = fs::remove_file(work_dir.join(".jonin_db"));
    if args.manifest_dir.is_none() {
        let _ = fs::remove_dir_all(work_dir);
    }
    Ok(())
}

fn main() {
    let args = Args::parse();
    let ninja = args.ninja_path.clone().unwrap_or_else(default_ninja_path);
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
            other => {
                eprintln!("bench-compare: unknown group '{other}'");
                std::process::exit(1);
            }
        }
    }
}
