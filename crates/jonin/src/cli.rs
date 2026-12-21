use std::path::PathBuf;

use clap::builder::styling::{AnsiColor, Styles};
use clap::{ArgAction, Parser};

const STYLES: Styles = Styles::styled()
    .header(AnsiColor::Green.on_default().bold())
    .usage(AnsiColor::Green.on_default().bold())
    .literal(AnsiColor::Cyan.on_default().bold())
    .placeholder(AnsiColor::Cyan.on_default());

#[derive(Parser, Debug)]
#[command(
    name = "jonin",
    about = "A fast, drop-in Ninja-compatible build runner.",
    styles = STYLES,
    disable_version_flag = true
)]
pub struct Cli {
    #[arg(long = "version", help = "Print Ninja compatible version")]
    pub version: bool,

    #[arg(
        short = 'v',
        long = "verbose",
        help = "Show all command lines while building"
    )]
    pub verbose: bool,

    #[arg(
        long = "quiet",
        help = "Do not show progress status, just command output"
    )]
    pub quiet: bool,

    #[arg(
        short = 'C',
        value_name = "DIR",
        help = "Change to DIR before doing anything else"
    )]
    pub chdir: Option<PathBuf>,

    #[arg(
        short = 'f',
        value_name = "FILE",
        default_value = "build.ninja",
        help = "Specify input build file"
    )]
    pub file: PathBuf,

    #[arg(
        short = 'j',
        value_name = "N",
        help = "Run N jobs in parallel (0 means infinity)"
    )]
    pub jobs: Option<usize>,

    #[arg(
        short = 'k',
        value_name = "N",
        default_value_t = 1,
        help = "Keep going until N jobs fail (0 means infinity)"
    )]
    pub keep_going: usize,

    #[arg(
        short = 'l',
        value_name = "N",
        help = "Do not start new jobs if the load average is greater than N"
    )]
    pub max_load_average: Option<f64>,

    #[arg(short = 'n', long = "dry-run", help = "Dry run")]
    pub dry_run: bool,

    #[arg(
        short = 'd',
        value_name = "MODE",
        action = ArgAction::Append,
        help = "Enable debugging (use '-d list' to list modes)"
    )]
    pub debug: Vec<String>,

    #[arg(
        short = 't',
        value_name = "TOOL",
        help = "Run a subtool (use '-t list' to list subtools)"
    )]
    pub _tool_help: Option<String>,

    #[arg(
        short = 'w',
        value_name = "FLAG",
        action = ArgAction::Append,
        help = "Adjust warnings (use '-w list' to list warnings)"
    )]
    pub warn: Vec<String>,

    #[arg(
        long = "jobserver-pool",
        help = "Setup a GNU Make jobserver pool matching parallel job configuration"
    )]
    pub jobserver_pool: bool,

    #[arg(
        long = "seed-edge-weights",
        value_name = "PATH",
        help = "Load a .ninja_log seed file for edge priority weighting"
    )]
    pub seed_edge_weights: Option<PathBuf>,

    #[arg(
        long = "critical-path",
        value_name = "MODE",
        default_value = "tiers",
        help = "Edge priority weighting: tiers (four duration tiers) or duration (real durations)"
    )]
    pub critical_path: String,

    #[arg(
        long = "snapshot",
        value_name = "PATH",
        help = "Read or write compiled binary graph snapshot at PATH"
    )]
    pub snapshot: Option<PathBuf>,

    #[arg(
        long = "watchman",
        value_name = "MODE",
        default_value = "auto",
        help = "Watchman integration mode: auto, force, or off"
    )]
    pub watchman: String,

    #[arg(
        long = "digest",
        help = "Enable blake3 content digests for early cutoff on changed files"
    )]
    pub digest: bool,

    #[arg(
        long = "events",
        value_name = "FORMAT",
        default_value = "none",
        help = "Structured build event stream on stdout: none or json"
    )]
    pub events: String,

    #[arg(value_name = "TARGETS")]
    pub targets: Vec<String>,
}

#[derive(Debug)]
pub struct ParsedArgs {
    pub cli: Cli,
    pub tool: Option<(String, Vec<String>)>,
}

/// Split raw argv at `-t TOOL` (which terminates top level Ninja option parsing)
/// before invoking `clap`.
pub fn parse_args<I, S>(iter: I) -> Result<ParsedArgs, clap::Error>
where
    I: IntoIterator<Item = S>,
    S: Into<String>,
{
    let raw: Vec<String> = iter.into_iter().map(Into::into).collect();
    let mut head = Vec::with_capacity(raw.len());
    let mut tool: Option<(String, Vec<String>)> = None;

    let mut i = 0;
    if !raw.is_empty() {
        head.push(raw[0].clone());
        i = 1;
    }

    while i < raw.len() {
        let arg = &raw[i];
        if arg == "--" {
            head.extend_from_slice(&raw[i..]);
            break;
        }
        if arg == "-t" {
            if i + 1 < raw.len() {
                let name = raw[i + 1].clone();
                let rest = raw[i + 2..].to_vec();
                tool = Some((name, rest));
                break;
            }
            return Err(clap::Error::raw(
                clap::error::ErrorKind::InvalidValue,
                "option '-t' requires a tool name\n",
            ));
        }
        if let Some(attached) = arg.strip_prefix("-t") {
            if !attached.is_empty() {
                let name = attached.to_owned();
                let rest = raw[i + 1..].to_vec();
                tool = Some((name, rest));
                break;
            }
        }
        head.push(arg.clone());
        if matches!(arg.as_str(), "-C" | "-f" | "-j" | "-k" | "-l" | "-d" | "-w")
            && i + 1 < raw.len()
        {
            head.push(raw[i + 1].clone());
            i += 2;
            continue;
        }
        i += 1;
    }

    let cli = Cli::try_parse_from(head)?;
    Ok(ParsedArgs { cli, tool })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_splits_tool_args_without_consuming_tool_flags() {
        let parsed = parse_args([
            "jonin", "-C", "out", "-j16", "-t", "clean", "-g", "-r", "cc",
        ])
        .expect("parse args");
        assert_eq!(parsed.cli.chdir, Some(PathBuf::from("out")));
        assert_eq!(parsed.cli.jobs, Some(16));
        assert_eq!(
            parsed.tool,
            Some((
                String::from("clean"),
                vec![String::from("-g"), String::from("-r"), String::from("cc")]
            ))
        );
    }

    #[test]
    fn cli_handles_attached_tool_and_fork_flags() {
        let parsed = parse_args([
            "jonin",
            "--jobserver-pool",
            "--seed-edge-weights=seed.log",
            "-tinputs",
            "-d",
            "app",
        ])
        .expect("parse attached tool");
        assert!(parsed.cli.jobserver_pool);
        assert_eq!(
            parsed.cli.seed_edge_weights,
            Some(PathBuf::from("seed.log"))
        );
        assert_eq!(parsed.cli.debug, Vec::<String>::new());
        assert_eq!(
            parsed.tool,
            Some((
                String::from("inputs"),
                vec![String::from("-d"), String::from("app")]
            ))
        );
    }

    #[test]
    fn cli_rejects_missing_tool_name() {
        let err = parse_args(["jonin", "-t"]).expect_err("missing tool name");
        assert!(err.to_string().contains("requires a tool name"));
    }

    #[test]
    fn cli_help_documents_tool_debug_and_warn_lists() {
        use clap::CommandFactory;
        let help = Cli::command().render_help().to_string();
        assert!(help.contains("-t <TOOL>"));
        assert!(help.contains("-d list"));
        assert!(help.contains("-w list"));
        assert!(help.contains("--events <FORMAT>"));

        let parsed = parse_args(["jonin", "--events=json", "app"]).expect("parse --events");
        assert_eq!(parsed.cli.events, "json");
        assert_eq!(parsed.cli.targets, vec!["app"]);
    }
}
