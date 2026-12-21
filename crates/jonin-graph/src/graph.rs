use std::fmt;

use hashbrown::HashMap;

use crate::binding::{append_shell_escaped, BindingRange, BindingStore};
use crate::eval::{EvalSpan, TokenKind};
use crate::id::{edge_flags, EdgeId, NodeId, OptionalEdgeId, PoolId, RuleId, ScopeId};
use crate::path::{
    canonicalize_path, canonicalize_path_with_slash_bits, decanonicalize_path, PathArena, PathStyle,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GraphError {
    DuplicateRule(String),
    DuplicatePool(String),
    UnknownPool(String),
    MultipleRulesGenerate(String),
}

impl fmt::Display for GraphError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::DuplicateRule(name) => write!(f, "duplicate rule '{name}'"),
            Self::DuplicatePool(name) => write!(f, "duplicate pool '{name}'"),
            Self::UnknownPool(name) => write!(f, "unknown pool '{name}'"),
            Self::MultipleRulesGenerate(path) => {
                write!(f, "multiple rules generate {path}")
            }
        }
    }
}

impl std::error::Error for GraphError {}

#[derive(Debug, Clone)]
pub struct RuleDef {
    pub name: String,
    pub bindings: BindingRange,
}

#[derive(Debug, Clone)]
pub struct PoolDef {
    pub name: String,
    pub depth: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct EdgeIoCounts {
    pub explicit_in: u32,
    pub implicit_in: u32,
    pub order_only_in: u32,
    pub explicit_out: u32,
    pub implicit_out: u32,
}

impl EdgeIoCounts {
    pub fn total_in(self) -> u32 {
        self.explicit_in + self.implicit_in + self.order_only_in
    }

    pub fn total_out(self) -> u32 {
        self.explicit_out + self.implicit_out
    }
}

pub struct EdgeSpec<'a> {
    pub rule: RuleId,
    pub scope: ScopeId,
    pub pool: PoolId,
    pub flags: u8,
    pub bindings: BindingRange,
    pub explicit_inputs: &'a [NodeId],
    pub implicit_inputs: &'a [NodeId],
    pub order_only_inputs: &'a [NodeId],
    pub explicit_outputs: &'a [NodeId],
    pub implicit_outputs: &'a [NodeId],
    pub validations: &'a [NodeId],
}

#[derive(Debug)]
pub struct Graph {
    pub paths: PathArena,
    pub bindings: BindingStore,
    pub rules: Vec<RuleDef>,
    pub pools: Vec<PoolDef>,
    pub defaults: Vec<NodeId>,
    pub manifest_files: Vec<String>,
    pub path_style: PathStyle,

    pub node_in_edge: Vec<OptionalEdgeId>,
    pub node_flags: Vec<u8>,
    pub node_out_offsets: Vec<u32>,
    pub node_out_edges: Vec<EdgeId>,

    pub edge_rule: Vec<RuleId>,
    pub edge_scope: Vec<ScopeId>,
    pub edge_pool: Vec<PoolId>,
    pub edge_flags: Vec<u8>,
    pub edge_bindings: Vec<BindingRange>,
    pub edge_weight: Vec<i64>,
    pub edge_io: Vec<EdgeIoCounts>,
    pub edge_in_offsets: Vec<u32>,
    pub edge_inputs: Vec<NodeId>,
    pub edge_out_offsets: Vec<u32>,
    pub edge_outputs: Vec<NodeId>,

    pub validation_offsets: HashMap<EdgeId, (u32, u32)>,
    pub validation_nodes: Vec<NodeId>,
}

impl Default for Graph {
    fn default() -> Self {
        GraphBuilder::new(PathStyle::NATIVE).finish()
    }
}

impl Graph {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn node_count(&self) -> usize {
        self.paths.len()
    }

    pub fn edge_count(&self) -> usize {
        self.edge_rule.len()
    }

    pub fn rule_count(&self) -> usize {
        self.rules.len()
    }

    pub fn pool_count(&self) -> usize {
        self.pools.len()
    }

    pub fn node_path(&self, id: NodeId) -> &str {
        self.paths.path(id)
    }

    pub fn node_path_decanonicalized(&self, id: NodeId) -> std::borrow::Cow<'_, str> {
        decanonicalize_path(self.paths.path(id), self.paths.slash_bits(id))
    }

    pub fn find_node(&self, path: &str) -> Option<NodeId> {
        let canonical = canonicalize_path(path, self.path_style);
        self.paths.get(&canonical)
    }

    pub fn node_in_edge(&self, id: NodeId) -> Option<EdgeId> {
        self.node_in_edge[id.0 as usize].get()
    }

    pub fn node_out_edges(&self, id: NodeId) -> &[EdgeId] {
        let i = id.0 as usize;
        let start = self.node_out_offsets[i] as usize;
        let end = self.node_out_offsets[i + 1] as usize;
        &self.node_out_edges[start..end]
    }

    pub fn edge_all_inputs(&self, id: EdgeId) -> &[NodeId] {
        let i = id.0 as usize;
        let start = self.edge_in_offsets[i] as usize;
        let end = self.edge_in_offsets[i + 1] as usize;
        &self.edge_inputs[start..end]
    }

    pub fn edge_explicit_inputs(&self, id: EdgeId) -> &[NodeId] {
        let counts = self.edge_io[id.0 as usize];
        &self.edge_all_inputs(id)[..counts.explicit_in as usize]
    }

    pub fn edge_implicit_inputs(&self, id: EdgeId) -> &[NodeId] {
        let counts = self.edge_io[id.0 as usize];
        let start = counts.explicit_in as usize;
        let end = start + counts.implicit_in as usize;
        &self.edge_all_inputs(id)[start..end]
    }

    pub fn edge_order_only_inputs(&self, id: EdgeId) -> &[NodeId] {
        let counts = self.edge_io[id.0 as usize];
        let start = (counts.explicit_in + counts.implicit_in) as usize;
        &self.edge_all_inputs(id)[start..]
    }

    pub fn edge_all_outputs(&self, id: EdgeId) -> &[NodeId] {
        let i = id.0 as usize;
        let start = self.edge_out_offsets[i] as usize;
        let end = self.edge_out_offsets[i + 1] as usize;
        &self.edge_outputs[start..end]
    }

    pub fn edge_explicit_outputs(&self, id: EdgeId) -> &[NodeId] {
        let counts = self.edge_io[id.0 as usize];
        &self.edge_all_outputs(id)[..counts.explicit_out as usize]
    }

    pub fn edge_implicit_outputs(&self, id: EdgeId) -> &[NodeId] {
        let counts = self.edge_io[id.0 as usize];
        &self.edge_all_outputs(id)[counts.explicit_out as usize..]
    }

    pub fn edge_validations(&self, id: EdgeId) -> &[NodeId] {
        match self.validation_offsets.get(&id) {
            Some(&(start, len)) => &self.validation_nodes[start as usize..(start + len) as usize],
            None => &[],
        }
    }

    /// Inject dynamic implicit inputs, implicit outputs, and `restat` flags discovered from
    /// a `dyndep` file, rebuilding the affected CSR adjacency arrays.
    pub fn apply_dyndep_entries(
        &mut self,
        updates: &[(EdgeId, Vec<String>, Vec<String>, bool)],
    ) -> Result<Vec<NodeId>, GraphError> {
        if updates.is_empty() {
            return Ok(Vec::new());
        }

        let mut added_nodes = Vec::new();
        let mut by_edge: HashMap<EdgeId, (Vec<NodeId>, Vec<NodeId>, bool)> =
            HashMap::with_capacity(updates.len());

        for (edge, imp_ins, imp_outs, restat) in updates {
            let mut in_ids = Vec::with_capacity(imp_ins.len());
            for path in imp_ins {
                let (nid, inserted) = self.intern_dynamic_node(path);
                if inserted {
                    added_nodes.push(nid);
                }
                in_ids.push(nid);
            }
            let mut out_ids = Vec::with_capacity(imp_outs.len());
            for path in imp_outs {
                let (nid, inserted) = self.intern_dynamic_node(path);
                if inserted {
                    added_nodes.push(nid);
                }
                if let Some(existing) = self.node_in_edge[nid.0 as usize].get() {
                    if existing != *edge {
                        return Err(GraphError::MultipleRulesGenerate(
                            self.paths.path(nid).to_owned(),
                        ));
                    }
                }
                self.node_in_edge[nid.0 as usize] = OptionalEdgeId::some(*edge);
                out_ids.push(nid);
            }
            if *restat {
                self.edge_flags[edge.0 as usize] |= edge_flags::RESTAT;
            }
            by_edge.insert(*edge, (in_ids, out_ids, *restat));
        }

        let edge_count = self.edge_count();
        let mut new_in_offsets = Vec::with_capacity(edge_count + 1);
        let mut new_inputs = Vec::with_capacity(self.edge_inputs.len());
        let mut new_out_offsets = Vec::with_capacity(edge_count + 1);
        let mut new_outputs = Vec::with_capacity(self.edge_outputs.len());
        new_in_offsets.push(0);
        new_out_offsets.push(0);

        for e in 0..edge_count {
            let eid = EdgeId(e as u32);
            let old_in = &self.edge_inputs
                [self.edge_in_offsets[e] as usize..self.edge_in_offsets[e + 1] as usize];
            let old_out = &self.edge_outputs
                [self.edge_out_offsets[e] as usize..self.edge_out_offsets[e + 1] as usize];
            let counts = &mut self.edge_io[e];

            if let Some((extra_in, extra_out, _)) = by_edge.get(&eid) {
                let split = (counts.explicit_in + counts.implicit_in) as usize;
                new_inputs.extend_from_slice(&old_in[..split]);
                for &nid in extra_in {
                    if !old_in[..split].contains(&nid) {
                        new_inputs.push(nid);
                        counts.implicit_in += 1;
                    }
                }
                new_inputs.extend_from_slice(&old_in[split..]);

                new_outputs.extend_from_slice(old_out);
                for &nid in extra_out {
                    if !old_out.contains(&nid) {
                        new_outputs.push(nid);
                        counts.implicit_out += 1;
                    }
                }
            } else {
                new_inputs.extend_from_slice(old_in);
                new_outputs.extend_from_slice(old_out);
            }

            new_in_offsets.push(new_inputs.len() as u32);
            new_out_offsets.push(new_outputs.len() as u32);
        }

        self.edge_in_offsets = new_in_offsets;
        self.edge_inputs = new_inputs;
        self.edge_out_offsets = new_out_offsets;
        self.edge_outputs = new_outputs;
        self.rebuild_node_out_edges();
        Ok(added_nodes)
    }

    fn intern_dynamic_node(&mut self, path: &str) -> (NodeId, bool) {
        let (canonical, slash_bits) = canonicalize_path_with_slash_bits(path, self.path_style);
        let (id, inserted) = self.paths.intern(&canonical);
        if inserted {
            self.node_in_edge.push(OptionalEdgeId::NONE);
            self.node_flags.push(0);
            if slash_bits != 0 {
                self.paths.set_slash_bits(id, slash_bits);
            }
        }
        (id, inserted)
    }

    fn rebuild_node_out_edges(&mut self) {
        let node_count = self.paths.len();
        let edge_count = self.edge_rule.len();
        let mut degrees = vec![0u32; node_count];
        for &node in &self.edge_inputs {
            degrees[node.0 as usize] += 1;
        }
        let mut node_out_offsets = Vec::with_capacity(node_count + 1);
        let mut running = 0u32;
        for &deg in &degrees {
            node_out_offsets.push(running);
            running = running
                .checked_add(deg)
                .expect("outgoing edge count exceeds u32::MAX");
        }
        node_out_offsets.push(running);
        let mut cursor = node_out_offsets[..node_count].to_vec();
        let mut node_out_edges = vec![EdgeId(0); running as usize];
        for e in 0..edge_count {
            let start = self.edge_in_offsets[e] as usize;
            let end = self.edge_in_offsets[e + 1] as usize;
            let eid = EdgeId(e as u32);
            for &node in &self.edge_inputs[start..end] {
                let slot = cursor[node.0 as usize] as usize;
                node_out_edges[slot] = eid;
                cursor[node.0 as usize] += 1;
            }
        }
        self.node_out_offsets = node_out_offsets;
        self.node_out_edges = node_out_edges;
    }

    pub fn lookup_top_level_var(&self, name: &str) -> Option<&str> {
        self.bindings.lookup_scope_var(ScopeId::ROOT, name)
    }

    pub fn is_phony_edge(&self, id: EdgeId) -> bool {
        self.edge_flags[id.0 as usize] & edge_flags::PHONY != 0
    }

    /// Expand a variable in the context of `edge` into `out` (edge -> rule -> file scope).
    pub fn expand_edge_var(&self, edge: EdgeId, name: &str, out: &mut String) -> bool {
        out.clear();
        self.append_edge_var(edge, name, out, 0)
    }

    fn append_edge_var(&self, edge: EdgeId, name: &str, out: &mut String, depth: u8) -> bool {
        const MAX_DEPTH: u8 = 32;
        if depth >= MAX_DEPTH {
            return false;
        }
        let posix = self.path_style == PathStyle::Posix;
        match name {
            "in" => {
                for (i, &node) in self.edge_explicit_inputs(edge).iter().enumerate() {
                    if i > 0 {
                        out.push(' ');
                    }
                    let path = self.node_path_decanonicalized(node);
                    append_shell_escaped(&path, posix, out);
                }
                return true;
            }
            "in_newline" => {
                for (i, &node) in self.edge_explicit_inputs(edge).iter().enumerate() {
                    if i > 0 {
                        out.push('\n');
                    }
                    let path = self.node_path_decanonicalized(node);
                    append_shell_escaped(&path, posix, out);
                }
                return true;
            }
            "out" => {
                for (i, &node) in self.edge_explicit_outputs(edge).iter().enumerate() {
                    if i > 0 {
                        out.push(' ');
                    }
                    let path = self.node_path_decanonicalized(node);
                    append_shell_escaped(&path, posix, out);
                }
                return true;
            }
            _ => {}
        }

        let Some(var) = self.bindings.vars.get(name) else {
            return false;
        };

        let ei = edge.0 as usize;
        if let Some(span) = self.bindings.lookup_range(self.edge_bindings[ei], var) {
            self.append_eval_for_edge(edge, span, out, depth + 1, false);
            return true;
        }

        let rule = self.edge_rule[ei];
        if let Some(span) = self
            .bindings
            .lookup_range(self.rules[rule.0 as usize].bindings, var)
        {
            self.append_eval_for_edge(edge, span, out, depth + 1, true);
            return true;
        }

        if let Some(val) = self.bindings.lookup_scope_var(self.edge_scope[ei], name) {
            out.push_str(val);
            return true;
        }
        false
    }

    fn append_eval_for_edge(
        &self,
        edge: EdgeId,
        span: EvalSpan,
        out: &mut String,
        depth: u8,
        in_rule: bool,
    ) {
        if let Some(lit) = self.bindings.evals.as_single_literal(span) {
            out.push_str(lit);
            return;
        }
        let ei = edge.0 as usize;
        for (kind, text) in self.bindings.evals.tokens(span) {
            match kind {
                TokenKind::Literal => out.push_str(text),
                TokenKind::Variable => {
                    if in_rule {
                        self.append_edge_var(edge, text, out, depth);
                    } else if let Some(val) =
                        self.bindings.lookup_scope_var(self.edge_scope[ei], text)
                    {
                        out.push_str(val);
                    }
                }
            }
        }
    }
}

pub struct GraphBuilder {
    pub paths: PathArena,
    pub bindings: BindingStore,
    pub rules: Vec<RuleDef>,
    rule_names: HashMap<String, RuleId>,
    pub pools: Vec<PoolDef>,
    pool_names: HashMap<String, PoolId>,
    pub defaults: Vec<NodeId>,
    pub manifest_files: Vec<String>,
    pub path_style: PathStyle,

    node_in_edge: Vec<OptionalEdgeId>,
    node_flags: Vec<u8>,

    edge_rule: Vec<RuleId>,
    edge_scope: Vec<ScopeId>,
    edge_pool: Vec<PoolId>,
    edge_flags: Vec<u8>,
    edge_bindings: Vec<BindingRange>,
    edge_io: Vec<EdgeIoCounts>,
    edge_in_offsets: Vec<u32>,
    edge_inputs: Vec<NodeId>,
    edge_out_offsets: Vec<u32>,
    edge_outputs: Vec<NodeId>,

    validation_offsets: HashMap<EdgeId, (u32, u32)>,
    validation_nodes: Vec<NodeId>,
}

impl GraphBuilder {
    pub fn new(path_style: PathStyle) -> Self {
        let mut rule_names = HashMap::new();
        rule_names.insert(String::from("phony"), RuleId::PHONY);
        let rules = vec![RuleDef {
            name: String::from("phony"),
            bindings: BindingRange::EMPTY,
        }];

        let mut pool_names = HashMap::new();
        pool_names.insert(String::new(), PoolId::DEFAULT);
        pool_names.insert(String::from("console"), PoolId::CONSOLE);
        let pools = vec![
            PoolDef {
                name: String::new(),
                depth: 0,
            },
            PoolDef {
                name: String::from("console"),
                depth: 1,
            },
        ];

        Self {
            paths: PathArena::default(),
            bindings: BindingStore::new(),
            rules,
            rule_names,
            pools,
            pool_names,
            defaults: Vec::new(),
            manifest_files: Vec::new(),
            path_style,
            node_in_edge: Vec::new(),
            node_flags: Vec::new(),
            edge_rule: Vec::new(),
            edge_scope: Vec::new(),
            edge_pool: Vec::new(),
            edge_flags: Vec::new(),
            edge_bindings: Vec::new(),
            edge_io: Vec::new(),
            edge_in_offsets: vec![0],
            edge_inputs: Vec::new(),
            edge_out_offsets: vec![0],
            edge_outputs: Vec::new(),
            validation_offsets: HashMap::new(),
            validation_nodes: Vec::new(),
        }
    }

    pub fn intern_node(&mut self, path: &str) -> NodeId {
        let (canonical, slash_bits) = canonicalize_path_with_slash_bits(path, self.path_style);
        let (id, inserted) = self.paths.intern(&canonical);
        if inserted {
            self.node_in_edge.push(OptionalEdgeId::NONE);
            self.node_flags.push(0);
            if slash_bits != 0 {
                self.paths.set_slash_bits(id, slash_bits);
            }
        }
        id
    }

    pub fn add_rule(&mut self, name: String, bindings: BindingRange) -> Result<RuleId, GraphError> {
        if self.rule_names.contains_key(&name) {
            return Err(GraphError::DuplicateRule(name));
        }
        let id = self.add_scoped_rule(name.clone(), bindings);
        self.rule_names.insert(name, id);
        Ok(id)
    }

    pub fn add_scoped_rule(&mut self, name: String, bindings: BindingRange) -> RuleId {
        let id = RuleId(u16::try_from(self.rules.len()).expect("rule count exceeds u16::MAX"));
        self.rules.push(RuleDef { name, bindings });
        id
    }

    pub fn find_rule(&self, name: &str) -> Option<RuleId> {
        self.rule_names.get(name).copied()
    }

    pub fn add_pool(&mut self, name: String, depth: u32) -> Result<PoolId, GraphError> {
        if self.pool_names.contains_key(&name) {
            return Err(GraphError::DuplicatePool(name));
        }
        let id = PoolId(u16::try_from(self.pools.len()).expect("pool count exceeds u16::MAX"));
        self.pool_names.insert(name.clone(), id);
        self.pools.push(PoolDef { name, depth });
        Ok(id)
    }

    pub fn find_pool(&self, name: &str) -> Option<PoolId> {
        self.pool_names.get(name).copied()
    }

    pub fn add_edge(&mut self, spec: EdgeSpec<'_>) -> Result<EdgeId, GraphError> {
        let edge_id =
            EdgeId(u32::try_from(self.edge_rule.len()).expect("edge count exceeds u32::MAX"));

        for &out in spec
            .explicit_outputs
            .iter()
            .chain(spec.implicit_outputs.iter())
        {
            if self.node_in_edge[out.0 as usize].get().is_some() {
                return Err(GraphError::MultipleRulesGenerate(
                    self.paths.path(out).to_owned(),
                ));
            }
        }

        for &out in spec
            .explicit_outputs
            .iter()
            .chain(spec.implicit_outputs.iter())
        {
            self.node_in_edge[out.0 as usize] = OptionalEdgeId::some(edge_id);
        }

        self.edge_rule.push(spec.rule);
        self.edge_scope.push(spec.scope);
        self.edge_pool.push(spec.pool);
        self.edge_flags.push(spec.flags);
        self.edge_bindings.push(spec.bindings);
        self.edge_io.push(EdgeIoCounts {
            explicit_in: spec.explicit_inputs.len() as u32,
            implicit_in: spec.implicit_inputs.len() as u32,
            order_only_in: spec.order_only_inputs.len() as u32,
            explicit_out: spec.explicit_outputs.len() as u32,
            implicit_out: spec.implicit_outputs.len() as u32,
        });

        self.edge_inputs.extend_from_slice(spec.explicit_inputs);
        self.edge_inputs.extend_from_slice(spec.implicit_inputs);
        self.edge_inputs.extend_from_slice(spec.order_only_inputs);
        self.edge_in_offsets.push(
            u32::try_from(self.edge_inputs.len()).expect("edge input count exceeds u32::MAX"),
        );

        self.edge_outputs.extend_from_slice(spec.explicit_outputs);
        self.edge_outputs.extend_from_slice(spec.implicit_outputs);
        self.edge_out_offsets.push(
            u32::try_from(self.edge_outputs.len()).expect("edge output count exceeds u32::MAX"),
        );

        if !spec.validations.is_empty() {
            let start = u32::try_from(self.validation_nodes.len())
                .expect("validation count exceeds u32::MAX");
            self.validation_nodes.extend_from_slice(spec.validations);
            self.validation_offsets
                .insert(edge_id, (start, spec.validations.len() as u32));
        }

        Ok(edge_id)
    }

    pub fn finish(self) -> Graph {
        let node_count = self.paths.len();
        let edge_count = self.edge_rule.len();

        let mut degrees = vec![0u32; node_count];
        for &node in &self.edge_inputs {
            degrees[node.0 as usize] += 1;
        }

        let mut node_out_offsets = Vec::with_capacity(node_count + 1);
        let mut running = 0u32;
        for &deg in &degrees {
            node_out_offsets.push(running);
            running = running
                .checked_add(deg)
                .expect("outgoing edge count exceeds u32::MAX");
        }
        node_out_offsets.push(running);

        let mut cursor = node_out_offsets[..node_count].to_vec();
        let mut node_out_edges = vec![EdgeId(0); running as usize];
        for e in 0..edge_count {
            let start = self.edge_in_offsets[e] as usize;
            let end = self.edge_in_offsets[e + 1] as usize;
            let edge_id = EdgeId(e as u32);
            for &node in &self.edge_inputs[start..end] {
                let slot = cursor[node.0 as usize] as usize;
                node_out_edges[slot] = edge_id;
                cursor[node.0 as usize] += 1;
            }
        }

        Graph {
            paths: self.paths,
            bindings: self.bindings,
            rules: self.rules,
            pools: self.pools,
            defaults: self.defaults,
            manifest_files: self.manifest_files,
            path_style: self.path_style,
            node_in_edge: self.node_in_edge,
            node_flags: self.node_flags,
            node_out_offsets,
            node_out_edges,
            edge_rule: self.edge_rule,
            edge_scope: self.edge_scope,
            edge_pool: self.edge_pool,
            edge_flags: self.edge_flags,
            edge_bindings: self.edge_bindings,
            edge_weight: vec![0; edge_count],
            edge_io: self.edge_io,
            edge_in_offsets: self.edge_in_offsets,
            edge_inputs: self.edge_inputs,
            edge_out_offsets: self.edge_out_offsets,
            edge_outputs: self.edge_outputs,
            validation_offsets: self.validation_offsets,
            validation_nodes: self.validation_nodes,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn graph_csr_and_lazy_expansion() {
        let mut b = GraphBuilder::new(PathStyle::Posix);
        b.bindings.set_scope_var(ScopeId::ROOT, "cc", "clang");
        b.bindings.set_scope_var(ScopeId::ROOT, "cflags", "-O2");

        let cmd_start = b.bindings.evals.begin();
        b.bindings.evals.push_variable("cc");
        b.bindings.evals.push_literal(cmd_start, " ");
        b.bindings.evals.push_variable("cflags");
        b.bindings.evals.push_literal(cmd_start, " -c ");
        b.bindings.evals.push_variable("in");
        b.bindings.evals.push_literal(cmd_start, " -o ");
        b.bindings.evals.push_variable("out");
        let cmd_span = b.bindings.evals.finish(cmd_start);

        let rb_start = b.bindings.begin_bindings();
        b.bindings.push_binding("command", cmd_span);
        let rb = b.bindings.finish_bindings(rb_start);
        let cc_rule = b.add_rule(String::from("cc"), rb).expect("add cc rule");

        let src = b.intern_node("src/main.cpp");
        let hdr = b.intern_node("src/main.h");
        let gen = b.intern_node("gen/config.h");
        let obj = b.intern_node("obj/main.o");
        let extra = b.intern_node("obj/main.d");
        let val = b.intern_node("check/lint");

        let eb_start = b.bindings.begin_bindings();
        let override_cflags = b.bindings.evals.push_plain("-O3");
        b.bindings.push_binding("cflags", override_cflags);
        let eb = b.bindings.finish_bindings(eb_start);

        let edge = b
            .add_edge(EdgeSpec {
                rule: cc_rule,
                scope: ScopeId::ROOT,
                pool: PoolId::DEFAULT,
                flags: 0,
                bindings: eb,
                explicit_inputs: &[src],
                implicit_inputs: &[hdr],
                order_only_inputs: &[gen],
                explicit_outputs: &[obj],
                implicit_outputs: &[extra],
                validations: &[val],
            })
            .expect("add edge");

        let graph = b.finish();
        assert_eq!(graph.node_count(), 6);
        assert_eq!(graph.edge_count(), 1);
        assert_eq!(graph.node_in_edge(obj), Some(edge));
        assert_eq!(graph.node_in_edge(extra), Some(edge));
        assert_eq!(graph.node_in_edge(src), None);
        assert_eq!(graph.node_out_edges(src), &[edge]);
        assert_eq!(graph.node_out_edges(hdr), &[edge]);
        assert_eq!(graph.node_out_edges(gen), &[edge]);
        assert_eq!(graph.edge_explicit_inputs(edge), &[src]);
        assert_eq!(graph.edge_implicit_inputs(edge), &[hdr]);
        assert_eq!(graph.edge_order_only_inputs(edge), &[gen]);
        assert_eq!(graph.edge_explicit_outputs(edge), &[obj]);
        assert_eq!(graph.edge_implicit_outputs(edge), &[extra]);
        assert_eq!(graph.edge_validations(edge), &[val]);

        let mut expanded = String::new();
        assert!(graph.expand_edge_var(edge, "command", &mut expanded));
        assert_eq!(expanded, "clang -O3 -c src/main.cpp -o obj/main.o");
    }

    #[test]
    fn graph_rejects_duplicate_rule_pool_and_output() {
        let mut b = GraphBuilder::new(PathStyle::Posix);
        assert_eq!(
            b.add_rule(String::from("phony"), BindingRange::EMPTY),
            Err(GraphError::DuplicateRule(String::from("phony")))
        );
        assert_eq!(
            b.add_pool(String::from("console"), 1),
            Err(GraphError::DuplicatePool(String::from("console")))
        );

        let a = b.intern_node("a");
        b.add_edge(EdgeSpec {
            rule: RuleId::PHONY,
            scope: ScopeId::ROOT,
            pool: PoolId::DEFAULT,
            flags: edge_flags::PHONY,
            bindings: BindingRange::EMPTY,
            explicit_inputs: &[],
            implicit_inputs: &[],
            order_only_inputs: &[],
            explicit_outputs: &[a],
            implicit_outputs: &[],
            validations: &[],
        })
        .expect("first edge succeeds");

        let dup = b.add_edge(EdgeSpec {
            rule: RuleId::PHONY,
            scope: ScopeId::ROOT,
            pool: PoolId::DEFAULT,
            flags: edge_flags::PHONY,
            bindings: BindingRange::EMPTY,
            explicit_inputs: &[],
            implicit_inputs: &[],
            order_only_inputs: &[],
            explicit_outputs: &[a],
            implicit_outputs: &[],
            validations: &[],
        });
        assert_eq!(
            dup,
            Err(GraphError::MultipleRulesGenerate(String::from("a")))
        );
    }
}
