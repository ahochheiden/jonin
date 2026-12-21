pub mod dyndep;
pub mod lexer;
pub mod parser;

use jonin_graph::{Graph, PathStyle};

pub use dyndep::{parse_dyndep_bytes, parse_dyndep_file, DyndepEntry};
pub use lexer::{Lexer, ParseError, Token};
pub use parser::{DiskFileReader, FileReader, ManifestParser};

pub fn parse_str(input: &str) -> Result<Graph, ParseError> {
    let reader = DiskFileReader;
    ManifestParser::new(&reader, PathStyle::NATIVE).parse_bytes("input", input.as_bytes())
}

pub fn parse_file(path: &str) -> Result<Graph, ParseError> {
    let reader = DiskFileReader;
    ManifestParser::new(&reader, PathStyle::NATIVE).parse_file(path)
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
