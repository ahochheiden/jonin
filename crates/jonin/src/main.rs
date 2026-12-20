mod cli;

use std::env;
use std::io::{self, BufWriter, Write};
use std::path::Path;
use std::process::ExitCode;
use std::time::Instant;

use jonin_core::{
    parse_file, read_snapshot, write_snapshot, EdgeId, Graph, NodeId, COMPAT_NINJA_VERSION,
};

fn main() -> ExitCode {
    let parsed = match cli::parse_args(env::args()) {
        Ok(parsed) => parsed,
        Err(err) => {
            let _ = err.print();
            return if err.use_stderr() {
                ExitCode::FAILURE
            } else {
                ExitCode::SUCCESS
            };
        }
    };

    let cli = parsed.cli;
    if cli.version {
        println!(
            "{COMPAT_NINJA_VERSION} (jonin {})",
            env!("CARGO_PKG_VERSION")
        );
        return ExitCode::SUCCESS;
    }

    if let Some((ref tool, _)) = parsed.tool {
        if tool == "list" {
            print_tool_list();
            return ExitCode::SUCCESS;
        }
    }

    if let Some(dir) = &cli.chdir {
        if let Err(err) = env::set_current_dir(dir) {
            eprintln!("jonin: fatal: chdir to '{}' - {err}", dir.display());
            return ExitCode::FAILURE;
        }
    }

    let show_stats = cli.debug.iter().any(|m| m == "stats");
    let start = Instant::now();
    let (graph, loaded_from_snapshot) = match load_graph(&cli.file, cli.snapshot.as_deref()) {
        Ok(res) => res,
        Err(msg) => {
            eprintln!("jonin: error: {msg}");
            return ExitCode::FAILURE;
        }
    };
    let load_elapsed = start.elapsed();

    if show_stats {
        let source = if loaded_from_snapshot {
            "snapshot"
        } else {
            "manifest"
        };
        eprintln!(
            "jonin: loaded {source} in {:.3}ms ({} nodes, {} edges, {} rules, {} pools)",
            load_elapsed.as_secs_f64() * 1000.0,
            graph.node_count(),
            graph.edge_count(),
            graph.rule_count(),
            graph.pool_count(),
        );
    }

    if let Some((tool, args)) = parsed.tool {
        return run_tool(&graph, &tool, &args);
    }

    ExitCode::SUCCESS
}

fn load_graph(manifest: &Path, snapshot: Option<&Path>) -> Result<(Graph, bool), String> {
    if let Some(snap_path) = snapshot {
        if snap_path.exists() {
            if let Ok(Ok(graph)) = read_snapshot(snap_path) {
                return Ok((graph, true));
            }
        }
    }

    let manifest_str = manifest
        .to_str()
        .ok_or_else(|| format!("non UTF-8 manifest path '{}'", manifest.display()))?;
    let graph = parse_file(manifest_str).map_err(|err| err.to_string())?;

    if let Some(snap_path) = snapshot {
        write_snapshot(&graph, snap_path)
            .map_err(|err| format!("writing snapshot '{}': {err}", snap_path.display()))?;
    }

    Ok((graph, false))
}

fn print_tool_list() {
    println!("jonin subtools:");
    println!("    list      list available subtools");
    println!("    rules     list all rules");
    println!("    targets   list targets by their rule or depth in the DAG");
}

fn run_tool(graph: &Graph, tool: &str, args: &[String]) -> ExitCode {
    let stdout = io::stdout();
    let mut out = BufWriter::new(stdout.lock());
    let res = match tool {
        "rules" => tool_rules(graph, args, &mut out),
        "targets" => tool_targets(graph, args, &mut out),
        other => {
            eprintln!("jonin: error: unknown tool '{other}'");
            return ExitCode::FAILURE;
        }
    };
    if let Err(err) = res.and_then(|()| out.flush()) {
        eprintln!("jonin: error: {err}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

fn tool_rules(graph: &Graph, args: &[String], out: &mut impl Write) -> io::Result<()> {
    let show_desc = args.iter().any(|a| a == "-d");
    let desc_var = graph.bindings.vars.get("description");
    let mut scratch = String::new();
    for rule in &graph.rules {
        if show_desc {
            let desc = desc_var
                .and_then(|var| graph.bindings.lookup_range(rule.bindings, var))
                .map(|span| {
                    graph
                        .bindings
                        .expand_in_scope(span, jonin_core::ScopeId::ROOT, &mut scratch);
                    scratch.as_str()
                });
            if let Some(text) = desc {
                writeln!(out, "{}: {text}", rule.name)?;
                continue;
            }
        }
        writeln!(out, "{}", rule.name)?;
    }
    Ok(())
}

fn tool_targets(graph: &Graph, args: &[String], out: &mut impl Write) -> io::Result<()> {
    let mode = args.first().map_or("depth", String::as_str);
    match mode {
        "all" => {
            for e in 0..graph.edge_count() {
                let eid = EdgeId(e as u32);
                let rule_name = &graph.rules[graph.edge_rule[e].0 as usize].name;
                for &node in graph.edge_all_outputs(eid) {
                    writeln!(out, "{}: {rule_name}", graph.node_path(node))?;
                }
            }
        }
        "rule" => {
            let wanted_rule = args.get(1).map(String::as_str);
            for e in 0..graph.edge_count() {
                let eid = EdgeId(e as u32);
                let rule_name = &graph.rules[graph.edge_rule[e].0 as usize].name;
                if wanted_rule.is_none_or(|w| w == rule_name) {
                    for &node in graph.edge_all_outputs(eid) {
                        writeln!(out, "{}", graph.node_path(node))?;
                    }
                }
            }
        }
        "depth" => {
            let max_depth = args
                .get(1)
                .and_then(|s| s.parse::<usize>().ok())
                .unwrap_or(1);
            for n in 0..graph.node_count() {
                let nid = NodeId(n as u32);
                if graph.node_out_edges(nid).is_empty() && graph.node_in_edge(nid).is_some() {
                    print_target_depth(graph, nid, 0, max_depth, out)?;
                }
            }
        }
        other => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("unknown targets mode '{other}'"),
            ));
        }
    }
    Ok(())
}

fn print_target_depth(
    graph: &Graph,
    node: NodeId,
    indent: usize,
    remaining_depth: usize,
    out: &mut impl Write,
) -> io::Result<()> {
    for _ in 0..indent {
        out.write_all(b"  ")?;
    }
    if let Some(edge) = graph.node_in_edge(node) {
        let rule_name = &graph.rules[graph.edge_rule[edge.0 as usize].0 as usize].name;
        writeln!(out, "{}: {rule_name}", graph.node_path(node))?;
        if remaining_depth > 1 {
            for &input in graph.edge_all_inputs(edge) {
                print_target_depth(graph, input, indent + 1, remaining_depth - 1, out)?;
            }
        }
    } else {
        writeln!(out, "{}", graph.node_path(node))?;
    }
    Ok(())
}
