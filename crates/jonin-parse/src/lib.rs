use std::fmt;

use jonin_graph::Graph;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseError {
    pub line: usize,
    pub message: String,
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "line {}: {}", self.line, self.message)
    }
}

impl std::error::Error for ParseError {}

/// Parse a Ninja manifest snippet into a [`Graph`].
pub fn parse_str(_input: &str) -> Result<Graph, ParseError> {
    Ok(Graph::new())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_manifest_parses() {
        let graph = parse_str("").expect("empty manifest should parse");
        assert_eq!(graph.node_count(), 0);
        assert_eq!(graph.edge_count(), 0);
    }
}
