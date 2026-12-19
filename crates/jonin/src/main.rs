use std::env;
use std::process::ExitCode;

use jonin_core::COMPAT_NINJA_VERSION;

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    if args.iter().any(|arg| arg == "--version") {
        println!(
            "{COMPAT_NINJA_VERSION} (jonin {})",
            env!("CARGO_PKG_VERSION")
        );
        return ExitCode::SUCCESS;
    }

    eprintln!(
        "jonin {} (ninja {COMPAT_NINJA_VERSION} compat) — baseline workspace ready",
        env!("CARGO_PKG_VERSION")
    );
    ExitCode::SUCCESS
}
