use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::Path;

use jonin_graph::{
    edge_flags, BindingRange, EdgeSpec, Graph, GraphBuilder, GraphError, NodeId, PathStyle, PoolId,
    RuleId, ScopeId,
};

use crate::lexer::{Lexer, ParseError, Token};

const SUPPORTED_MAJOR: u32 = 1;
const SUPPORTED_MINOR: u32 = 14;

/// Sorted list of valid variable names inside a `rule` block (matches stock Ninja).
const RESERVED_RULE_VARS: [&str; 11] = [
    "command",
    "depfile",
    "deps",
    "description",
    "dyndep",
    "generator",
    "msvc_deps_prefix",
    "pool",
    "restat",
    "rspfile",
    "rspfile_content",
];

pub trait FileReader {
    fn read_file(&self, path: &str) -> io::Result<Vec<u8>>;
}

pub struct DiskFileReader;

impl FileReader for DiskFileReader {
    fn read_file(&self, path: &str) -> io::Result<Vec<u8>> {
        fs::read(Path::new(path))
    }
}

#[derive(Default)]
struct EdgeScratch {
    explicit_outs: Vec<NodeId>,
    implicit_outs: Vec<NodeId>,
    explicit_ins: Vec<NodeId>,
    implicit_ins: Vec<NodeId>,
    order_only_ins: Vec<NodeId>,
    validations: Vec<NodeId>,
    text: String,
    text_aux: String,
}

impl EdgeScratch {
    fn clear_nodes(&mut self) {
        self.explicit_outs.clear();
        self.implicit_outs.clear();
        self.explicit_ins.clear();
        self.implicit_ins.clear();
        self.order_only_ins.clear();
        self.validations.clear();
    }
}

pub struct ManifestParser<'r, R: FileReader> {
    reader: &'r R,
    builder: GraphBuilder,
    rule_scopes: Vec<HashMap<String, RuleId>>,
    scratch: EdgeScratch,
}

impl<'r, R: FileReader> ManifestParser<'r, R> {
    pub fn new(reader: &'r R, path_style: PathStyle) -> Self {
        let mut root_rules = HashMap::new();
        root_rules.insert(String::from("phony"), RuleId::PHONY);
        Self {
            reader,
            builder: GraphBuilder::new(path_style),
            rule_scopes: vec![root_rules],
            scratch: EdgeScratch::default(),
        }
    }

    pub fn parse_file(mut self, path: &str) -> Result<Graph, ParseError> {
        self.load_file(path, ScopeId::ROOT, 0, None)?;
        Ok(self.builder.finish())
    }

    pub fn parse_bytes(mut self, filename: &str, bytes: &[u8]) -> Result<Graph, ParseError> {
        self.builder.manifest_files.push(filename.to_owned());
        self.parse_into(filename, bytes, ScopeId::ROOT)?;
        Ok(self.builder.finish())
    }

    fn load_file(
        &mut self,
        path: &str,
        scope: ScopeId,
        at_offset: usize,
        parent_lex: Option<&Lexer<'_>>,
    ) -> Result<(), ParseError> {
        let bytes = self.reader.read_file(path).map_err(|err| {
            let msg = format!("loading '{path}': {err}");
            match parent_lex {
                Some(lex) => lex.error_at(at_offset, msg),
                None => ParseError {
                    filename: path.to_owned(),
                    line: 1,
                    col: 1,
                    message: msg,
                },
            }
        })?;
        self.builder.manifest_files.push(path.to_owned());
        self.parse_into(path, &bytes, scope)
    }

    fn parse_into(
        &mut self,
        filename: &str,
        bytes: &[u8],
        scope: ScopeId,
    ) -> Result<(), ParseError> {
        let mut lex = Lexer::new(filename, bytes);
        loop {
            match lex.read_token()? {
                Token::Eof => return Ok(()),
                Token::Newline => {}
                Token::Rule => self.parse_rule(&mut lex)?,
                Token::Pool => self.parse_pool(&mut lex, scope)?,
                Token::Build => self.parse_edge(&mut lex, scope)?,
                Token::Default => self.parse_default(&mut lex, scope)?,
                Token::Include => self.parse_file_include(&mut lex, scope, false)?,
                Token::Subninja => self.parse_file_include(&mut lex, scope, true)?,
                Token::Ident => {
                    lex.unread_token();
                    self.parse_let(&mut lex, scope)?;
                }
                Token::Indent => {
                    return Err(lex.error("unexpected indent"));
                }
                other => {
                    return Err(lex.error(format!("unexpected token {other:?}")));
                }
            }
        }
    }

    fn parse_let(&mut self, lex: &mut Lexer<'_>, scope: ScopeId) -> Result<(), ParseError> {
        let name = lex
            .read_ident()?
            .ok_or_else(|| lex.error("expected variable name"))?;
        expect_token(lex, Token::Equals, "expected '='")?;
        self.read_expanded_value(lex, scope)?;
        if scope == ScopeId::ROOT && name == "ninja_required_version" {
            check_required_version(&self.scratch.text, lex)?;
        }
        self.builder
            .bindings
            .set_scope_var(scope, name, &self.scratch.text);
        Ok(())
    }

    fn parse_rule(&mut self, lex: &mut Lexer<'_>) -> Result<(), ParseError> {
        let name = lex
            .read_ident()?
            .ok_or_else(|| lex.error("expected rule name"))?
            .to_owned();
        let name_pos = lex.pos();
        expect_token(lex, Token::Newline, "expected newline after rule name")?;

        if self
            .rule_scopes
            .last()
            .is_some_and(|scope_rules| scope_rules.contains_key(&name))
        {
            return Err(lex.error_at(name_pos, format!("duplicate rule '{name}'")));
        }

        let start = self.builder.bindings.begin_bindings();
        let mut has_command = false;

        while lex.peek_token(Token::Indent)? {
            let key = lex
                .read_ident()?
                .ok_or_else(|| lex.error("expected variable name"))?;
            if RESERVED_RULE_VARS.binary_search(&key).is_err() {
                return Err(lex.error(format!("unexpected variable '{key}'")));
            }
            if key == "command" {
                has_command = true;
            }
            expect_token(lex, Token::Equals, "expected '='")?;
            let val_span = lex.read_var_value(&mut self.builder.bindings.evals)?;
            self.builder.bindings.push_binding(key, val_span);
        }

        if !has_command {
            return Err(lex.error("expected 'command =' line"));
        }

        let range = self.builder.bindings.finish_bindings(start);
        let id = self.builder.add_scoped_rule(name.clone(), range);
        self.rule_scopes
            .last_mut()
            .expect("rule scope stack is non empty")
            .insert(name, id);
        Ok(())
    }

    fn parse_pool(&mut self, lex: &mut Lexer<'_>, scope: ScopeId) -> Result<(), ParseError> {
        let name = lex
            .read_ident()?
            .ok_or_else(|| lex.error("expected pool name"))?
            .to_owned();
        expect_token(lex, Token::Newline, "expected newline after pool name")?;

        let mut depth: Option<u32> = None;
        while lex.peek_token(Token::Indent)? {
            let key = lex
                .read_ident()?
                .ok_or_else(|| lex.error("expected variable name"))?;
            expect_token(lex, Token::Equals, "expected '='")?;
            self.read_expanded_value(lex, scope)?;
            if key != "depth" {
                return Err(lex.error(format!("unexpected variable '{key}'")));
            }
            let parsed = self
                .scratch
                .text
                .trim()
                .parse::<i64>()
                .ok()
                .filter(|&v| v > 0)
                .and_then(|v| u32::try_from(v).ok())
                .ok_or_else(|| lex.error("invalid pool depth"))?;
            depth = Some(parsed);
        }

        let depth = depth.ok_or_else(|| lex.error("expected 'depth =' line"))?;
        self.builder
            .add_pool(name, depth)
            .map_err(|err| map_graph_err(lex, err))?;
        Ok(())
    }

    fn read_expanded_path(
        &mut self,
        lex: &mut Lexer<'_>,
        scope: ScopeId,
    ) -> Result<bool, ParseError> {
        let Some(span) = lex.read_path(&mut self.builder.bindings.evals)? else {
            return Ok(false);
        };
        self.builder
            .bindings
            .expand_in_scope(span, scope, &mut self.scratch.text);
        self.builder.bindings.evals.rewind(span);
        Ok(true)
    }

    fn read_expanded_value(
        &mut self,
        lex: &mut Lexer<'_>,
        scope: ScopeId,
    ) -> Result<(), ParseError> {
        let span = lex.read_var_value(&mut self.builder.bindings.evals)?;
        self.builder
            .bindings
            .expand_in_scope(span, scope, &mut self.scratch.text);
        self.builder.bindings.evals.rewind(span);
        Ok(())
    }

    fn read_nodes(
        &mut self,
        lex: &mut Lexer<'_>,
        scope: ScopeId,
        list: fn(&mut EdgeScratch) -> &mut Vec<NodeId>,
    ) -> Result<(), ParseError> {
        while self.read_expanded_path(lex, scope)? {
            if !self.scratch.text.is_empty() {
                let id = self.builder.intern_node(&self.scratch.text);
                list(&mut self.scratch).push(id);
            }
        }
        Ok(())
    }

    fn parse_edge(&mut self, lex: &mut Lexer<'_>, scope: ScopeId) -> Result<(), ParseError> {
        self.scratch.clear_nodes();

        self.read_nodes(lex, scope, |scratch| &mut scratch.explicit_outs)?;
        if lex.peek_token(Token::Pipe)? {
            self.read_nodes(lex, scope, |scratch| &mut scratch.implicit_outs)?;
        }

        if self.scratch.explicit_outs.is_empty() && self.scratch.implicit_outs.is_empty() {
            return Err(lex.error("expected path"));
        }

        expect_token(lex, Token::Colon, "expected ':'")?;

        let rule_name = lex
            .read_ident()?
            .ok_or_else(|| lex.error("expected build command name"))?;
        let rule_id = self
            .lookup_rule(rule_name)
            .ok_or_else(|| lex.error(format!("unknown build rule '{rule_name}'")))?;

        self.read_nodes(lex, scope, |scratch| &mut scratch.explicit_ins)?;
        if lex.peek_token(Token::Pipe)? {
            self.read_nodes(lex, scope, |scratch| &mut scratch.implicit_ins)?;
        }
        if lex.peek_token(Token::Pipe2)? {
            self.read_nodes(lex, scope, |scratch| &mut scratch.order_only_ins)?;
        }
        if lex.peek_token(Token::PipeAt)? {
            self.read_nodes(lex, scope, |scratch| &mut scratch.validations)?;
        }

        expect_token(lex, Token::Newline, "expected newline")?;

        let bind_start = self.builder.bindings.begin_bindings();
        let mut edge_pool_name: Option<String> = None;
        let mut edge_restat = false;
        let mut edge_generator = false;
        let mut edge_dyndep = false;
        let mut edge_deps = false;

        while lex.peek_token(Token::Indent)? {
            let key = lex
                .read_ident()?
                .ok_or_else(|| lex.error("expected variable name"))?;
            expect_token(lex, Token::Equals, "expected '='")?;
            self.read_expanded_value(lex, scope)?;
            let stored = self.builder.bindings.evals.push_plain(&self.scratch.text);
            self.builder.bindings.push_binding(key, stored);

            match key {
                "pool" if !self.scratch.text.is_empty() => {
                    edge_pool_name = Some(self.scratch.text.clone());
                }
                "restat" if !self.scratch.text.is_empty() => edge_restat = true,
                "generator" if !self.scratch.text.is_empty() => edge_generator = true,
                "dyndep" if !self.scratch.text.is_empty() => edge_dyndep = true,
                "deps" if !self.scratch.text.is_empty() => edge_deps = true,
                _ => {}
            }
        }

        let bindings = self.builder.bindings.finish_bindings(bind_start);
        let rule_range = self.builder.rules[rule_id.0 as usize].bindings;

        let pool = self.resolve_pool(lex, edge_pool_name.as_deref(), rule_range, scope)?;
        let mut flags = 0u8;
        if rule_id == RuleId::PHONY {
            flags |= edge_flags::PHONY;
        }
        if pool == PoolId::CONSOLE {
            flags |= edge_flags::CONSOLE;
        }
        if edge_restat || self.rule_has_nonempty_var(rule_range, "restat", scope) {
            flags |= edge_flags::RESTAT;
        }
        if edge_generator || self.rule_has_nonempty_var(rule_range, "generator", scope) {
            flags |= edge_flags::GENERATOR;
        }
        if edge_dyndep || self.rule_has_nonempty_var(rule_range, "dyndep", scope) {
            flags |= edge_flags::HAS_DYNDEP;
        }
        if edge_deps || self.rule_has_nonempty_var(rule_range, "deps", scope) {
            flags |= edge_flags::HAS_DEPS;
        }

        let spec = EdgeSpec {
            rule: rule_id,
            scope,
            pool,
            flags,
            bindings,
            explicit_inputs: &self.scratch.explicit_ins,
            implicit_inputs: &self.scratch.implicit_ins,
            order_only_inputs: &self.scratch.order_only_ins,
            explicit_outputs: &self.scratch.explicit_outs,
            implicit_outputs: &self.scratch.implicit_outs,
            validations: &self.scratch.validations,
        };
        self.builder
            .add_edge(spec)
            .map_err(|err| map_graph_err(lex, err))?;
        Ok(())
    }

    fn parse_default(&mut self, lex: &mut Lexer<'_>, scope: ScopeId) -> Result<(), ParseError> {
        let mut count = 0usize;
        while self.read_expanded_path(lex, scope)? {
            let node = self
                .builder
                .paths
                .get(&jonin_graph::canonicalize_path(
                    &self.scratch.text,
                    self.builder.path_style,
                ))
                .ok_or_else(|| lex.error(format!("unknown target '{}'", self.scratch.text)))?;
            self.builder.defaults.push(node);
            count += 1;
        }
        if count == 0 {
            return Err(lex.error("expected target name"));
        }
        expect_token(lex, Token::Newline, "expected newline")
    }

    fn parse_file_include(
        &mut self,
        lex: &mut Lexer<'_>,
        scope: ScopeId,
        new_scope: bool,
    ) -> Result<(), ParseError> {
        let at_offset = lex.pos();
        if !self.read_expanded_path(lex, scope)? {
            return Err(lex.error("expected path"));
        }
        expect_token(lex, Token::Newline, "expected newline")?;

        let path = self.scratch.text.clone();

        if new_scope {
            let child_scope = self.builder.bindings.new_scope(scope);
            self.rule_scopes.push(HashMap::new());
            let res = self.load_file(&path, child_scope, at_offset, Some(lex));
            self.rule_scopes.pop();
            res
        } else {
            self.load_file(&path, scope, at_offset, Some(lex))
        }
    }

    fn lookup_rule(&self, name: &str) -> Option<RuleId> {
        for scope_rules in self.rule_scopes.iter().rev() {
            if let Some(&id) = scope_rules.get(name) {
                return Some(id);
            }
        }
        None
    }

    fn resolve_pool(
        &mut self,
        lex: &Lexer<'_>,
        edge_pool: Option<&str>,
        rule_range: BindingRange,
        scope: ScopeId,
    ) -> Result<PoolId, ParseError> {
        if let Some(name) = edge_pool {
            return self
                .builder
                .find_pool(name)
                .ok_or_else(|| lex.error(format!("unknown pool '{name}'")));
        }
        if let Some(var) = self.builder.bindings.vars.get("pool") {
            if let Some(span) = self.builder.bindings.lookup_range(rule_range, var) {
                self.builder
                    .bindings
                    .expand_in_scope(span, scope, &mut self.scratch.text_aux);
                if !self.scratch.text_aux.is_empty() {
                    return self
                        .builder
                        .find_pool(&self.scratch.text_aux)
                        .ok_or_else(|| {
                            lex.error(format!("unknown pool '{}'", self.scratch.text_aux))
                        });
                }
            }
        }
        Ok(PoolId::DEFAULT)
    }

    fn rule_has_nonempty_var(
        &mut self,
        rule_range: BindingRange,
        name: &str,
        scope: ScopeId,
    ) -> bool {
        let Some(var) = self.builder.bindings.vars.get(name) else {
            return false;
        };
        let Some(span) = self.builder.bindings.lookup_range(rule_range, var) else {
            return false;
        };
        self.builder
            .bindings
            .expand_in_scope(span, scope, &mut self.scratch.text_aux);
        !self.scratch.text_aux.is_empty()
    }
}

fn expect_token(lex: &mut Lexer<'_>, expected: Token, msg: &str) -> Result<(), ParseError> {
    let tok = lex.read_token()?;
    if tok == expected || (expected == Token::Newline && tok == Token::Eof) {
        Ok(())
    } else {
        Err(lex.error(msg))
    }
}

fn map_graph_err(lex: &Lexer<'_>, err: GraphError) -> ParseError {
    lex.error(err.to_string())
}

fn check_required_version(version: &str, lex: &Lexer<'_>) -> Result<(), ParseError> {
    let mut parts = version.trim().split('.');
    let major = parts
        .next()
        .and_then(|s| s.parse::<u32>().ok())
        .unwrap_or(0);
    let minor = parts
        .next()
        .and_then(|s| s.parse::<u32>().ok())
        .unwrap_or(0);
    if major > SUPPORTED_MAJOR || (major == SUPPORTED_MAJOR && minor > SUPPORTED_MINOR) {
        return Err(lex.error(format!(
            "ninja version ({SUPPORTED_MAJOR}.{SUPPORTED_MINOR}) incompatible with build file ninja_required_version version ({version})."
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct MapReader(HashMap<String, Vec<u8>>);

    impl FileReader for MapReader {
        fn read_file(&self, path: &str) -> io::Result<Vec<u8>> {
            self.0
                .get(path)
                .cloned()
                .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, path))
        }
    }

    fn parse_posix(input: &str) -> Result<Graph, ParseError> {
        let reader = MapReader(HashMap::new());
        ManifestParser::new(&reader, PathStyle::Posix).parse_bytes("build.ninja", input.as_bytes())
    }

    #[test]
    fn reserved_rule_vars_is_sorted() {
        let mut sorted = RESERVED_RULE_VARS;
        sorted.sort_unstable();
        assert_eq!(RESERVED_RULE_VARS, sorted);
    }

    #[test]
    fn parse_full_manifest_features() {
        let input = "\
ninja_required_version = 1.12
enable_jobserver_pool = 1
seed_edge_weights = seed.ninja_log
cc = clang
cflags = -O2

pool link_pool
  depth = 2

rule cc
  command = $cc $cflags -c $in -o $out
  depfile = $out.d
  deps = gcc
  restat = 1

rule link
  command = $cc $in -o $out
  pool = link_pool

build obj/a.o | obj/a.d: cc src/a.c | src/a.h || gen/h.h |@ lint/a
  cflags = $cflags -DEXTRA

build app: link obj/a.o
default app
";
        let graph = parse_posix(input).expect("parse manifest");
        assert_eq!(
            graph.lookup_top_level_var("enable_jobserver_pool"),
            Some("1")
        );
        assert_eq!(
            graph.lookup_top_level_var("seed_edge_weights"),
            Some("seed.ninja_log")
        );
        assert_eq!(graph.rule_count(), 3);
        assert_eq!(graph.pool_count(), 3);
        assert_eq!(graph.edge_count(), 2);

        let obj_a = graph.find_node("obj/a.o").expect("obj/a.o");
        let edge0 = graph.node_in_edge(obj_a).expect("edge0");
        assert_eq!(
            graph.edge_flags[edge0.0 as usize] & edge_flags::RESTAT,
            edge_flags::RESTAT
        );
        assert_eq!(
            graph
                .edge_explicit_outputs(edge0)
                .iter()
                .map(|&n| graph.node_path(n))
                .collect::<Vec<_>>(),
            vec!["obj/a.o"]
        );
        assert_eq!(
            graph
                .edge_implicit_outputs(edge0)
                .iter()
                .map(|&n| graph.node_path(n))
                .collect::<Vec<_>>(),
            vec!["obj/a.d"]
        );
        assert_eq!(
            graph
                .edge_explicit_inputs(edge0)
                .iter()
                .map(|&n| graph.node_path(n))
                .collect::<Vec<_>>(),
            vec!["src/a.c"]
        );
        assert_eq!(
            graph
                .edge_implicit_inputs(edge0)
                .iter()
                .map(|&n| graph.node_path(n))
                .collect::<Vec<_>>(),
            vec!["src/a.h"]
        );
        assert_eq!(
            graph
                .edge_order_only_inputs(edge0)
                .iter()
                .map(|&n| graph.node_path(n))
                .collect::<Vec<_>>(),
            vec!["gen/h.h"]
        );
        assert_eq!(
            graph
                .edge_validations(edge0)
                .iter()
                .map(|&n| graph.node_path(n))
                .collect::<Vec<_>>(),
            vec!["lint/a"]
        );

        let mut cmd = String::new();
        assert!(graph.expand_edge_var(edge0, "command", &mut cmd));
        assert_eq!(cmd, "clang -O2 -DEXTRA -c src/a.c -o obj/a.o");

        let app = graph.find_node("app").expect("app");
        assert_eq!(graph.defaults, vec![app]);
        let link_edge = graph.node_in_edge(app).expect("link edge");
        assert_eq!(graph.edge_pool[link_edge.0 as usize], PoolId(2));
    }

    #[test]
    fn parse_include_and_subninja_scoping() {
        let mut files = HashMap::new();
        files.insert(
            String::from("build.ninja"),
            b"v = root\ninclude inc.ninja\nsubninja sub.ninja\nrule echo\n  command = echo $v\nbuild root_out: echo\n"
                .to_vec(),
        );
        files.insert(String::from("inc.ninja"), b"v = from_include\n".to_vec());
        files.insert(
            String::from("sub.ninja"),
            b"v = from_sub\nrule sub_echo\n  command = echo $v\nbuild sub_out: sub_echo\n".to_vec(),
        );
        let reader = MapReader(files);
        let graph = ManifestParser::new(&reader, PathStyle::Posix)
            .parse_file("build.ninja")
            .expect("parse include and subninja");

        assert_eq!(graph.lookup_top_level_var("v"), Some("from_include"));
        let root_edge = graph
            .node_in_edge(graph.find_node("root_out").expect("root_out"))
            .expect("root edge");
        let sub_edge = graph
            .node_in_edge(graph.find_node("sub_out").expect("sub_out"))
            .expect("sub edge");

        let mut cmd = String::new();
        graph.expand_edge_var(root_edge, "command", &mut cmd);
        assert_eq!(cmd, "echo from_include");
        graph.expand_edge_var(sub_edge, "command", &mut cmd);
        assert_eq!(cmd, "echo from_sub");
    }

    #[test]
    fn parse_sibling_subninjas_can_reuse_rule_names() {
        let mut files = HashMap::new();
        files.insert(
            String::from("build.ninja"),
            b"subninja a.ninja\nsubninja b.ninja\n".to_vec(),
        );
        files.insert(
            String::from("a.ninja"),
            b"rule cc\n  command = cc_a $in -o $out\nbuild a.o: cc a.c\n".to_vec(),
        );
        files.insert(
            String::from("b.ninja"),
            b"rule cc\n  command = cc_b $in -o $out\nbuild b.o: cc b.c\n".to_vec(),
        );
        let reader = MapReader(files);
        let graph = ManifestParser::new(&reader, PathStyle::Posix)
            .parse_file("build.ninja")
            .expect("sibling subninjas should parse");

        let ea = graph
            .node_in_edge(graph.find_node("a.o").expect("a.o"))
            .expect("ea");
        let eb = graph
            .node_in_edge(graph.find_node("b.o").expect("b.o"))
            .expect("eb");

        let mut cmd = String::new();
        graph.expand_edge_var(ea, "command", &mut cmd);
        assert_eq!(cmd, "cc_a a.c -o a.o");
        graph.expand_edge_var(eb, "command", &mut cmd);
        assert_eq!(cmd, "cc_b b.c -o b.o");
    }

    #[test]
    fn parse_error_paths() {
        let err = parse_posix("rule cc\n  bogus = 1\n").expect_err("unknown rule var");
        assert_eq!(err.message, "unexpected variable 'bogus'");

        let err = parse_posix("rule cc\n  description = hi\n").expect_err("missing command");
        assert_eq!(err.message, "expected 'command =' line");

        let err = parse_posix("pool p\n  depth = 0\n").expect_err("zero pool depth");
        assert_eq!(err.message, "invalid pool depth");

        let err = parse_posix("build a: nope b\n").expect_err("unknown rule");
        assert_eq!(err.message, "unknown build rule 'nope'");

        let err = parse_posix("build a: phony\n  pool = missing\n").expect_err("unknown pool");
        assert_eq!(err.message, "unknown pool 'missing'");

        let err = parse_posix("default missing\n").expect_err("unknown default");
        assert_eq!(err.message, "unknown target 'missing'");

        let err = parse_posix("ninja_required_version = 99.0\n").expect_err("future version");
        assert!(err.message.contains("incompatible with build file"));
    }
}
