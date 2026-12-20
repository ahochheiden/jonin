use std::fs::{self, File};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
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
        help = "Edge count for synthetic manifest"
    )]
    edges: usize,

    #[arg(
        long,
        default_value_t = 5,
        help = "Alternating passes to run (reports median)"
    )]
    passes: usize,

    #[arg(long, default_value = "parse", help = "Comma separated groups to run")]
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

fn generate_synthetic_manifest(dir: &Path, edge_count: usize) -> io::Result<()> {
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
    for s in 0..SUBNINJA_COUNT {
        let sub_name = format!("sub_{s:02}.ninja");
        writeln!(root, "subninja {sub_name}")?;

        let mut sub = BufWriter::new(File::create(dir.join(&sub_name))?);
        writeln!(sub, "mod_flags = -DMODULE_{s}")?;
        let start = s * per_sub;
        let end = ((s + 1) * per_sub).min(edge_count);
        for i in start..end {
            writeln!(
                sub,
                "build obj/m{s:02}/unit_{i:06}.o: cc src/m{s:02}/unit_{i:06}.cpp | src/m{s:02}/hdr_{:04}.h || gen/config.h",
                i % 256
            )?;
            if i % 8 == 0 {
                writeln!(sub, "  cflags = $cflags $mod_flags -DUNIT_{i}")?;
            }
        }
        sub.flush()?;
    }

    writeln!(root, "build gen/config.h: phony")?;
    write!(root, "build dist/libxul.dll: link")?;
    for i in 0..edge_count {
        let s = i / per_sub;
        write!(root, " obj/m{s:02}/unit_{i:06}.o")?;
    }
    writeln!(root)?;
    writeln!(root, "default dist/libxul.dll")?;
    root.flush()
}

fn run_timed(bin: &Path, dir: &Path, args: &[&str]) -> io::Result<(Duration, Vec<u8>)> {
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
    Ok((elapsed, out.stdout))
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
        temp_dir = std::env::temp_dir().join(format!("jonin-bench-{}", std::process::id()));
        generate_synthetic_manifest(&temp_dir, args.edges)?;
        temp_dir.as_path()
    };

    let snap_path = work_dir.join(".jonin_graph_bench");
    let _ = fs::remove_file(&snap_path);

    let (_, ninja_rules) = run_timed(ninja, work_dir, &["-t", "rules"])?;
    let (_, jonin_rules) = run_timed(jonin, work_dir, &["-t", "rules"])?;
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
    println!("  {:<30} {:>10.2} ms  (1.00x)", "ninja -t rules", ninja_med);
    println!(
        "  {:<30} {:>10.2} ms  ({:.2}x)",
        "jonin -t rules (cold parse)",
        jonin_parse_med,
        ninja_med / jonin_parse_med
    );
    println!(
        "  {:<30} {:>10.2} ms  ({:.2}x, snapshot {:.2} MiB)",
        "jonin -t rules (snapshot)",
        jonin_snap_med,
        ninja_med / jonin_snap_med,
        snap_mib
    );

    let _ = fs::remove_file(&snap_path);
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
            other => {
                eprintln!("bench-compare: unknown group '{other}'");
                std::process::exit(1);
            }
        }
    }
}
