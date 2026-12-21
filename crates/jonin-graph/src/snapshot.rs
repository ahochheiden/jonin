use std::fmt;
use std::fs;
use std::io;
use std::path::Path;

use hashbrown::HashMap;

use crate::binding::{BindingEntry, BindingRange, BindingStore, VarArena};
use crate::eval::{EvalArena, EvalSpan, EvalToken};
use crate::graph::{EdgeIoCounts, Graph, PoolDef, RuleDef};
use crate::id::{EdgeId, NodeId, OptionalEdgeId, PoolId, RuleId, ScopeId, VarId};
use crate::path::{PathArena, PathStyle};

pub const MAGIC: [u8; 8] = *b"JONIN_G\0";
pub const FORMAT_VERSION: u32 = 2;
pub const HEADER_BYTES: usize = 16;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SnapshotError {
    InvalidMagic,
    UnsupportedVersion(u32),
    Truncated,
    InvalidUtf8,
    InvalidData(&'static str),
}

impl fmt::Display for SnapshotError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidMagic => write!(f, "invalid snapshot magic"),
            Self::UnsupportedVersion(v) => write!(f, "unsupported snapshot version {v}"),
            Self::Truncated => write!(f, "unexpected end of snapshot"),
            Self::InvalidUtf8 => write!(f, "invalid UTF-8 in snapshot"),
            Self::InvalidData(msg) => write!(f, "invalid snapshot data: {msg}"),
        }
    }
}

impl std::error::Error for SnapshotError {}

pub fn write_snapshot(graph: &Graph, path: &Path) -> io::Result<()> {
    let encoded = encode_snapshot(graph);
    fs::write(path, encoded)
}

pub fn read_snapshot(path: &Path) -> io::Result<Result<Graph, SnapshotError>> {
    let bytes = fs::read(path)?;
    Ok(decode_snapshot(&bytes))
}

pub fn encode_snapshot(graph: &Graph) -> Vec<u8> {
    let mut w = Writer::with_capacity(
        HEADER_BYTES
            + graph.paths.raw_bytes().len()
            + graph.node_count() * 16
            + graph.edge_count() * 48,
    );
    w.bytes(&MAGIC);
    w.u32(FORMAT_VERSION);
    let style_byte = match graph.path_style {
        PathStyle::Posix => 0u32,
        PathStyle::Windows => 1u32,
    };
    w.u32(style_byte);

    w.byte_slice(graph.paths.raw_bytes());
    w.u32_slice(graph.paths.raw_ends());
    let non_zero_slash: Vec<(u32, u64)> = graph
        .paths
        .raw_slash_bits()
        .iter()
        .enumerate()
        .filter_map(|(i, &b)| (b != 0).then_some((i as u32, b)))
        .collect();
    w.u32(non_zero_slash.len() as u32);
    for (nid, bits) in non_zero_slash {
        w.u32(nid);
        w.u64(bits);
    }

    w.byte_slice(graph.bindings.vars.raw_bytes());
    w.u32_slice(graph.bindings.vars.raw_ends());

    w.byte_slice(graph.bindings.evals.raw_text());
    w.u32(graph.bindings.evals.raw_tokens().len() as u32);
    for tok in graph.bindings.evals.raw_tokens() {
        w.u32(tok.start);
        w.u32(tok.len_and_kind);
    }

    w.u32(graph.bindings.entries.len() as u32);
    for entry in &graph.bindings.entries {
        w.u32(entry.var.0);
        w.u32(entry.value.start);
        w.u32(entry.value.len);
    }

    let scope_count = graph.bindings.scope_count();
    w.u32(scope_count as u32);
    for s in 0..scope_count {
        let sid = ScopeId(s as u32);
        let parent = graph.bindings.scope_parent(sid).map_or(u32::MAX, |p| p.0);
        w.u32(parent);
        let entries = graph.bindings.scope_bindings(sid);
        w.u32(entries.len() as u32);
        for &(var, span) in entries {
            w.u32(var.0);
            w.u32(span.start);
            w.u32(span.len);
        }
    }

    w.u32(graph.rules.len() as u32);
    for rule in &graph.rules {
        w.str(&rule.name);
        w.u32(rule.bindings.start);
        w.u32(rule.bindings.len);
    }

    w.u32(graph.pools.len() as u32);
    for pool in &graph.pools {
        w.str(&pool.name);
        w.u32(pool.depth);
    }

    w.u32(graph.defaults.len() as u32);
    for &n in &graph.defaults {
        w.u32(n.0);
    }

    w.u32(graph.manifest_files.len() as u32);
    for mf in &graph.manifest_files {
        w.str(mf);
    }

    w.u32(graph.node_in_edge.len() as u32);
    for &opt in &graph.node_in_edge {
        w.u32(opt.get().map_or(u32::MAX, |e| e.0));
    }
    w.byte_slice(&graph.node_flags);
    w.u32_slice(&graph.node_out_offsets);
    w.u32(graph.node_out_edges.len() as u32);
    for &e in &graph.node_out_edges {
        w.u32(e.0);
    }

    w.u32(graph.edge_count() as u32);
    for i in 0..graph.edge_count() {
        w.u16(graph.edge_rule[i].0);
        w.u32(graph.edge_scope[i].0);
        w.u16(graph.edge_pool[i].0);
        w.u8(graph.edge_flags[i]);
        w.u32(graph.edge_bindings[i].start);
        w.u32(graph.edge_bindings[i].len);
        let io = graph.edge_io[i];
        w.u32(io.explicit_in);
        w.u32(io.implicit_in);
        w.u32(io.order_only_in);
        w.u32(io.explicit_out);
        w.u32(io.implicit_out);
    }

    w.u32_slice(&graph.edge_in_offsets);
    w.u32(graph.edge_inputs.len() as u32);
    for &n in &graph.edge_inputs {
        w.u32(n.0);
    }
    w.u32_slice(&graph.edge_out_offsets);
    w.u32(graph.edge_outputs.len() as u32);
    for &n in &graph.edge_outputs {
        w.u32(n.0);
    }

    w.u32(graph.validation_offsets.len() as u32);
    for (&edge, &(start, len)) in &graph.validation_offsets {
        w.u32(edge.0);
        w.u32(start);
        w.u32(len);
    }
    w.u32(graph.validation_nodes.len() as u32);
    for &n in &graph.validation_nodes {
        w.u32(n.0);
    }

    w.buf
}

pub fn decode_snapshot(bytes: &[u8]) -> Result<Graph, SnapshotError> {
    let mut r = Reader::new(bytes);
    let magic = r.take(8)?;
    if magic != MAGIC {
        return Err(SnapshotError::InvalidMagic);
    }
    let version = r.u32()?;
    if version != FORMAT_VERSION {
        return Err(SnapshotError::UnsupportedVersion(version));
    }
    let path_style = match r.u32()? {
        0 => PathStyle::Posix,
        1 => PathStyle::Windows,
        _ => return Err(SnapshotError::InvalidData("unknown path style")),
    };

    let path_bytes = r.byte_vec()?;
    let path_ends = r.u32_vec()?;
    validate_arena_ends(&path_bytes, &path_ends)?;
    let mut paths = PathArena::from_raw(path_bytes, path_ends);
    let node_count = paths.len();
    let slash_count = r.u32()? as usize;
    for _ in 0..slash_count {
        let nid = r.u32()?;
        if nid as usize >= node_count {
            return Err(SnapshotError::InvalidData(
                "slash bits node id out of bounds",
            ));
        }
        let bits = r.u64()?;
        paths.set_slash_bits(NodeId(nid), bits);
    }

    let var_bytes = r.byte_vec()?;
    let var_ends = r.u32_vec()?;
    validate_arena_ends(&var_bytes, &var_ends)?;
    let vars = VarArena::from_raw(var_bytes, var_ends);

    let eval_text = r.byte_vec()?;
    let eval_str = std::str::from_utf8(&eval_text).map_err(|_| SnapshotError::InvalidUtf8)?;
    let tok_count = r.u32()? as usize;
    let tok_raw = r.take(tok_count.checked_mul(8).ok_or(SnapshotError::Truncated)?)?;
    let mut eval_tokens = Vec::with_capacity(tok_count);
    for &chunk in tok_raw.as_chunks::<8>().0 {
        let start = u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
        let len_and_kind = u32::from_le_bytes([chunk[4], chunk[5], chunk[6], chunk[7]]);
        let tok = EvalToken {
            start,
            len_and_kind,
        };
        let start_u = start as usize;
        let end = start_u
            .checked_add(tok.len())
            .ok_or(SnapshotError::InvalidData("eval token overflow"))?;
        if end > eval_text.len()
            || !eval_str.is_char_boundary(start_u)
            || !eval_str.is_char_boundary(end)
        {
            return Err(SnapshotError::InvalidData("eval token out of bounds"));
        }
        eval_tokens.push(tok);
    }
    let evals = EvalArena::from_raw(eval_text, eval_tokens);

    let entry_count = r.u32()? as usize;
    let entries_raw = r.take(
        entry_count
            .checked_mul(12)
            .ok_or(SnapshotError::Truncated)?,
    )?;
    let mut entries = Vec::with_capacity(entry_count);
    for &chunk in entries_raw.as_chunks::<12>().0 {
        let var = VarId(u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]));
        let start = u32::from_le_bytes([chunk[4], chunk[5], chunk[6], chunk[7]]);
        let len = u32::from_le_bytes([chunk[8], chunk[9], chunk[10], chunk[11]]);
        validate_eval_span(start, len, evals.raw_tokens().len())?;
        entries.push(BindingEntry {
            var,
            value: EvalSpan { start, len },
        });
    }

    let scope_count = r.u32()? as usize;
    if scope_count == 0 {
        return Err(SnapshotError::InvalidData("missing root scope"));
    }
    let mut scope_parents = Vec::with_capacity(scope_count);
    let mut scope_bindings = Vec::with_capacity(scope_count);
    for _ in 0..scope_count {
        let parent_raw = r.u32()?;
        let parent = if parent_raw == u32::MAX {
            None
        } else {
            if parent_raw as usize >= scope_count {
                return Err(SnapshotError::InvalidData("scope parent out of bounds"));
            }
            Some(ScopeId(parent_raw))
        };
        let len = r.u32()? as usize;
        let mut table = Vec::with_capacity(len);
        for _ in 0..len {
            let var = VarId(r.u32()?);
            let start = r.u32()?;
            let span_len = r.u32()?;
            validate_eval_span(start, span_len, evals.raw_tokens().len())?;
            table.push((
                var,
                EvalSpan {
                    start,
                    len: span_len,
                },
            ));
        }
        scope_parents.push(parent);
        scope_bindings.push(table);
    }
    let bindings = BindingStore::from_parts(vars, evals, entries, scope_parents, scope_bindings);

    let rule_count = r.u32()? as usize;
    let mut rules = Vec::with_capacity(rule_count);
    for _ in 0..rule_count {
        let name = r.string()?;
        let start = r.u32()?;
        let len = r.u32()?;
        validate_range(start, len, bindings.entries.len(), "rule binding range")?;
        rules.push(RuleDef {
            name,
            bindings: BindingRange { start, len },
        });
    }

    let pool_count = r.u32()? as usize;
    let mut pools = Vec::with_capacity(pool_count);
    for _ in 0..pool_count {
        let name = r.string()?;
        let depth = r.u32()?;
        pools.push(PoolDef { name, depth });
    }

    let default_count = r.u32()? as usize;
    let mut defaults = Vec::with_capacity(default_count);
    for _ in 0..default_count {
        let id = r.u32()?;
        if id as usize >= node_count {
            return Err(SnapshotError::InvalidData("default node out of bounds"));
        }
        defaults.push(NodeId(id));
    }

    let manifest_count = r.u32()? as usize;
    let mut manifest_files = Vec::with_capacity(manifest_count);
    for _ in 0..manifest_count {
        manifest_files.push(r.string()?);
    }

    let in_edge_count = r.u32()? as usize;
    if in_edge_count != node_count {
        return Err(SnapshotError::InvalidData("node_in_edge length mismatch"));
    }
    let in_edge_raw = r.take(
        in_edge_count
            .checked_mul(4)
            .ok_or(SnapshotError::Truncated)?,
    )?;
    let mut node_in_edge = Vec::with_capacity(in_edge_count);
    for &chunk in in_edge_raw.as_chunks::<4>().0 {
        let raw = u32::from_le_bytes(chunk);
        node_in_edge.push(if raw == u32::MAX {
            OptionalEdgeId::NONE
        } else {
            OptionalEdgeId::some(EdgeId(raw))
        });
    }
    let node_flags = r.byte_vec()?;
    if node_flags.len() != node_count {
        return Err(SnapshotError::InvalidData("node_flags length mismatch"));
    }
    let node_out_offsets = r.u32_vec()?;
    if node_out_offsets.len() != node_count + 1 {
        return Err(SnapshotError::InvalidData(
            "node_out_offsets length mismatch",
        ));
    }
    let out_edges_len = r.u32()? as usize;
    let out_edges_raw = r.take(
        out_edges_len
            .checked_mul(4)
            .ok_or(SnapshotError::Truncated)?,
    )?;
    let mut node_out_edges = Vec::with_capacity(out_edges_len);
    for &chunk in out_edges_raw.as_chunks::<4>().0 {
        node_out_edges.push(EdgeId(u32::from_le_bytes(chunk)));
    }
    validate_offsets(&node_out_offsets, out_edges_len)?;

    let edge_count = r.u32()? as usize;
    let mut edge_rule = Vec::with_capacity(edge_count);
    let mut edge_scope = Vec::with_capacity(edge_count);
    let mut edge_pool = Vec::with_capacity(edge_count);
    let mut edge_flags = Vec::with_capacity(edge_count);
    let mut edge_bindings = Vec::with_capacity(edge_count);
    let mut edge_io = Vec::with_capacity(edge_count);
    for _ in 0..edge_count {
        let rule = r.u16()?;
        if usize::from(rule) >= rule_count {
            return Err(SnapshotError::InvalidData("edge rule out of bounds"));
        }
        let scope = r.u32()?;
        if scope as usize >= scope_count {
            return Err(SnapshotError::InvalidData("edge scope out of bounds"));
        }
        let pool = r.u16()?;
        if usize::from(pool) >= pool_count {
            return Err(SnapshotError::InvalidData("edge pool out of bounds"));
        }
        let flags = r.u8()?;
        let b_start = r.u32()?;
        let b_len = r.u32()?;
        validate_range(b_start, b_len, bindings.entries.len(), "edge binding range")?;
        let io = EdgeIoCounts {
            explicit_in: r.u32()?,
            implicit_in: r.u32()?,
            order_only_in: r.u32()?,
            explicit_out: r.u32()?,
            implicit_out: r.u32()?,
        };
        edge_rule.push(RuleId(rule));
        edge_scope.push(ScopeId(scope));
        edge_pool.push(PoolId(pool));
        edge_flags.push(flags);
        edge_bindings.push(BindingRange {
            start: b_start,
            len: b_len,
        });
        edge_io.push(io);
    }

    for &opt in &node_in_edge {
        if let Some(edge) = opt.get() {
            if edge.0 as usize >= edge_count {
                return Err(SnapshotError::InvalidData("node_in_edge out of bounds"));
            }
        }
    }
    for &edge in &node_out_edges {
        if edge.0 as usize >= edge_count {
            return Err(SnapshotError::InvalidData("node_out_edges out of bounds"));
        }
    }

    let edge_in_offsets = r.u32_vec()?;
    if edge_in_offsets.len() != edge_count + 1 {
        return Err(SnapshotError::InvalidData(
            "edge_in_offsets length mismatch",
        ));
    }
    let edge_inputs_len = r.u32()? as usize;
    let edge_inputs_raw = r.take(
        edge_inputs_len
            .checked_mul(4)
            .ok_or(SnapshotError::Truncated)?,
    )?;
    let mut edge_inputs = Vec::with_capacity(edge_inputs_len);
    for &chunk in edge_inputs_raw.as_chunks::<4>().0 {
        let id = u32::from_le_bytes(chunk);
        if id as usize >= node_count {
            return Err(SnapshotError::InvalidData("edge input node out of bounds"));
        }
        edge_inputs.push(NodeId(id));
    }
    validate_offsets(&edge_in_offsets, edge_inputs_len)?;

    let edge_out_offsets = r.u32_vec()?;
    if edge_out_offsets.len() != edge_count + 1 {
        return Err(SnapshotError::InvalidData(
            "edge_out_offsets length mismatch",
        ));
    }
    let edge_outputs_len = r.u32()? as usize;
    let edge_outputs_raw = r.take(
        edge_outputs_len
            .checked_mul(4)
            .ok_or(SnapshotError::Truncated)?,
    )?;
    let mut edge_outputs = Vec::with_capacity(edge_outputs_len);
    for &chunk in edge_outputs_raw.as_chunks::<4>().0 {
        let id = u32::from_le_bytes(chunk);
        if id as usize >= node_count {
            return Err(SnapshotError::InvalidData("edge output node out of bounds"));
        }
        edge_outputs.push(NodeId(id));
    }
    validate_offsets(&edge_out_offsets, edge_outputs_len)?;

    let val_map_len = r.u32()? as usize;
    let mut validation_offsets = HashMap::with_capacity(val_map_len);
    for _ in 0..val_map_len {
        let edge = EdgeId(r.u32()?);
        let start = r.u32()?;
        let len = r.u32()?;
        if edge.0 as usize >= edge_count {
            return Err(SnapshotError::InvalidData("validation edge out of bounds"));
        }
        validation_offsets.insert(edge, (start, len));
    }
    let val_nodes_len = r.u32()? as usize;
    let mut validation_nodes = Vec::with_capacity(val_nodes_len);
    for _ in 0..val_nodes_len {
        let id = r.u32()?;
        if id as usize >= node_count {
            return Err(SnapshotError::InvalidData("validation node out of bounds"));
        }
        validation_nodes.push(NodeId(id));
    }
    for &(start, len) in validation_offsets.values() {
        validate_range(start, len, val_nodes_len, "validation range")?;
    }

    Ok(Graph {
        paths,
        bindings,
        rules,
        pools,
        defaults,
        manifest_files,
        path_style,
        node_in_edge,
        node_flags,
        node_out_offsets,
        node_out_edges,
        edge_rule,
        edge_scope,
        edge_pool,
        edge_flags,
        edge_bindings,
        edge_weight: vec![0; edge_count],
        edge_io,
        edge_in_offsets,
        edge_inputs,
        edge_out_offsets,
        edge_outputs,
        validation_offsets,
        validation_nodes,
    })
}

fn validate_arena_ends(bytes: &[u8], ends: &[u32]) -> Result<(), SnapshotError> {
    let text = std::str::from_utf8(bytes).map_err(|_| SnapshotError::InvalidUtf8)?;
    let mut prev = 0usize;
    for &end in ends {
        let end = end as usize;
        if end < prev || end > bytes.len() || !text.is_char_boundary(end) {
            return Err(SnapshotError::InvalidData("arena end offset out of bounds"));
        }
        prev = end;
    }
    Ok(())
}

fn validate_eval_span(start: u32, len: u32, max: usize) -> Result<(), SnapshotError> {
    validate_range(start, len, max, "eval span out of bounds")
}

fn validate_range(
    start: u32,
    len: u32,
    max: usize,
    msg: &'static str,
) -> Result<(), SnapshotError> {
    let end = (start as usize)
        .checked_add(len as usize)
        .ok_or(SnapshotError::InvalidData(msg))?;
    if end > max {
        return Err(SnapshotError::InvalidData(msg));
    }
    Ok(())
}

fn validate_offsets(offsets: &[u32], total: usize) -> Result<(), SnapshotError> {
    let mut prev = 0usize;
    for &off in offsets {
        let off = off as usize;
        if off < prev || off > total {
            return Err(SnapshotError::InvalidData("CSR offset out of bounds"));
        }
        prev = off;
    }
    Ok(())
}

struct Writer {
    buf: Vec<u8>,
}

impl Writer {
    fn with_capacity(cap: usize) -> Self {
        Self {
            buf: Vec::with_capacity(cap),
        }
    }

    fn u8(&mut self, v: u8) {
        self.buf.push(v);
    }

    fn u16(&mut self, v: u16) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    fn u32(&mut self, v: u32) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    fn u64(&mut self, v: u64) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    fn bytes(&mut self, slice: &[u8]) {
        self.buf.extend_from_slice(slice);
    }

    fn byte_slice(&mut self, slice: &[u8]) {
        self.u32(slice.len() as u32);
        self.bytes(slice);
    }

    fn str(&mut self, s: &str) {
        self.byte_slice(s.as_bytes());
    }

    fn u32_slice(&mut self, slice: &[u32]) {
        self.u32(slice.len() as u32);
        for &v in slice {
            self.u32(v);
        }
    }
}

struct Reader<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, pos: 0 }
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8], SnapshotError> {
        let end = self.pos.checked_add(n).ok_or(SnapshotError::Truncated)?;
        if end > self.bytes.len() {
            return Err(SnapshotError::Truncated);
        }
        let slice = &self.bytes[self.pos..end];
        self.pos = end;
        Ok(slice)
    }

    fn u8(&mut self) -> Result<u8, SnapshotError> {
        Ok(self.take(1)?[0])
    }

    fn u16(&mut self) -> Result<u16, SnapshotError> {
        let mut arr = [0u8; 2];
        arr.copy_from_slice(self.take(2)?);
        Ok(u16::from_le_bytes(arr))
    }

    fn u64(&mut self) -> Result<u64, SnapshotError> {
        let mut arr = [0u8; 8];
        arr.copy_from_slice(self.take(8)?);
        Ok(u64::from_le_bytes(arr))
    }

    fn u32(&mut self) -> Result<u32, SnapshotError> {
        let mut arr = [0u8; 4];
        arr.copy_from_slice(self.take(4)?);
        Ok(u32::from_le_bytes(arr))
    }

    fn byte_vec(&mut self) -> Result<Vec<u8>, SnapshotError> {
        let len = self.u32()? as usize;
        Ok(self.take(len)?.to_vec())
    }

    fn string(&mut self) -> Result<String, SnapshotError> {
        let bytes = self.byte_vec()?;
        String::from_utf8(bytes).map_err(|_| SnapshotError::InvalidUtf8)
    }

    fn u32_vec(&mut self) -> Result<Vec<u32>, SnapshotError> {
        let len = self.u32()? as usize;
        let raw = self.take(len.checked_mul(4).ok_or(SnapshotError::Truncated)?)?;
        let mut out = Vec::with_capacity(len);
        for &chunk in raw.as_chunks::<4>().0 {
            out.push(u32::from_le_bytes(chunk));
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::{EdgeSpec, GraphBuilder};

    #[test]
    fn snapshot_roundtrip() {
        let mut b = GraphBuilder::new(PathStyle::Posix);
        b.manifest_files.push(String::from("build.ninja"));
        b.bindings.set_scope_var(ScopeId::ROOT, "cc", "clang");

        let cmd_start = b.bindings.evals.begin();
        b.bindings.evals.push_variable("cc");
        b.bindings.evals.push_literal(cmd_start, " -c ");
        b.bindings.evals.push_variable("in");
        b.bindings.evals.push_literal(cmd_start, " -o ");
        b.bindings.evals.push_variable("out");
        let cmd_span = b.bindings.evals.finish(cmd_start);

        let rb_start = b.bindings.begin_bindings();
        b.bindings.push_binding("command", cmd_span);
        let rb = b.bindings.finish_bindings(rb_start);
        let cc = b.add_rule(String::from("cc"), rb).expect("add cc");

        let src = b.intern_node("src/a.c");
        let obj = b.intern_node("obj/a.o");
        let val = b.intern_node("lint/a");
        b.add_edge(EdgeSpec {
            rule: cc,
            scope: ScopeId::ROOT,
            pool: PoolId::DEFAULT,
            flags: 0,
            bindings: BindingRange::EMPTY,
            explicit_inputs: &[src],
            implicit_inputs: &[],
            order_only_inputs: &[],
            explicit_outputs: &[obj],
            implicit_outputs: &[],
            validations: &[val],
        })
        .expect("add edge");
        b.defaults.push(obj);

        let graph = b.finish();
        let encoded = encode_snapshot(&graph);
        let decoded = decode_snapshot(&encoded).expect("decode snapshot");

        assert_eq!(decoded.node_count(), graph.node_count());
        assert_eq!(decoded.edge_count(), graph.edge_count());
        assert_eq!(decoded.manifest_files, vec!["build.ninja"]);
        assert_eq!(decoded.lookup_top_level_var("cc"), Some("clang"));
        assert_eq!(decoded.defaults, vec![obj]);
        assert_eq!(decoded.edge_validations(EdgeId(0)), &[val]);

        let mut cmd = String::new();
        assert!(decoded.expand_edge_var(EdgeId(0), "command", &mut cmd));
        assert_eq!(cmd, "clang -c src/a.c -o obj/a.o");
    }

    #[test]
    fn snapshot_rejects_bad_header_and_truncation() {
        let mut bad_magic = vec![0u8; HEADER_BYTES];
        bad_magic[..8].copy_from_slice(b"NOTJONIN");
        assert_eq!(
            decode_snapshot(&bad_magic).expect_err("bad magic"),
            SnapshotError::InvalidMagic
        );

        let mut bad_ver = Vec::new();
        bad_ver.extend_from_slice(&MAGIC);
        bad_ver.extend_from_slice(&(FORMAT_VERSION + 1).to_le_bytes());
        bad_ver.extend_from_slice(&0u32.to_le_bytes());
        assert_eq!(
            decode_snapshot(&bad_ver).expect_err("bad version"),
            SnapshotError::UnsupportedVersion(FORMAT_VERSION + 1)
        );

        assert_eq!(
            decode_snapshot(&MAGIC[..4]).expect_err("short magic"),
            SnapshotError::Truncated
        );

        let valid = encode_snapshot(&Graph::new());
        assert_eq!(
            decode_snapshot(&valid[..valid.len() - 1]).expect_err("truncated payload"),
            SnapshotError::Truncated
        );
    }
}
