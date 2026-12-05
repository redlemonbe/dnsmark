pub mod builtin;
pub mod file;
pub mod random;
pub mod wire;

pub use wire::{WireQueryPool, MAX_QUERY};

#[derive(Debug, Clone)]
pub struct QueryEntry {
    pub name: String,
    pub qtype: u16,
}

/// One line of a query file: `name [type]`. `Ok(None)` for a blank line or a comment (`#`, or
/// `;` as in dnsperf's own files). The type defaults to A; an unknown one is an error, as is
/// a name that cannot be put on the wire.
pub fn parse_corpus_line(line: &str) -> Result<Option<QueryEntry>, String> {
    let line = line.trim();
    if line.is_empty() || line.starts_with('#') || line.starts_with(';') { return Ok(None); }
    let mut parts = line.split_whitespace();
    let name = parts.next().unwrap_or_default().to_string();
    let qtype = match parts.next() {
        None => 1,
        Some(t) => crate::dns::parse_record_type(t).ok_or_else(|| format!("unknown record type {t:?}"))?,
    };
    // `None`: an OPT RR is a fixed 11 bytes behind the question, and what is checked
    // here is the name (RFC 1035 2.3.4, 255 octets), which the option cannot push over.
    wire::check_query(&name, qtype, None)?;
    Ok(Some(QueryEntry { name, qtype }))
}

pub trait QuerySource: Send + Sync {
    fn next(&self) -> QueryEntry;

    /// Pre-build all wire-format templates for the zero-allocation hot path.
    /// FileQuerySource returns its full dataset. Not used for `--random` on UDP / XDP, which
    /// builds a `WireQueryPool::unique_names` pool instead (one new name per query).
    fn all_wire_pairs(&self) -> Vec<(String, u16)>;
}

#[cfg(test)]
mod corpus_line_tests {
    use super::parse_corpus_line;

    #[test]
    fn blank_lines_and_both_comment_styles_are_not_queries() {
        for l in ["", "   ", "\t", "# c", "  # c", "; dnsperf comment", " ;x"] {
            assert!(parse_corpus_line(l).unwrap().is_none(), "{l:?}");
        }
    }

    #[test]
    fn the_type_is_read_by_name_by_number_or_defaults_to_a() {
        let q = |l: &str| parse_corpus_line(l).unwrap().unwrap();
        assert_eq!((q("example.org").name.as_str(), q("example.org").qtype), ("example.org", 1));
        assert_eq!(q("example.org aaaa").qtype, 28);
        assert_eq!(q("example.org HTTPS").qtype, 65);
        assert_eq!(q("example.org TYPE65").qtype, 65);
        assert_eq!(q("example.org 257").qtype, 257);
        assert_eq!(q("example.org sshfp").qtype, 44);
        assert!(parse_corpus_line("example.org +65").is_err() && parse_corpus_line("example.org TYPE").is_err());
    }

    #[test]
    fn an_unknown_type_or_an_impossible_name_is_refused_not_sent_as_something_else() {
        assert!(parse_corpus_line("example.org HTTPSS").is_err());
        assert!(parse_corpus_line(&format!("{}.org A", "a".repeat(64))).is_err());
        let long = vec!["a".repeat(60); 5].join("."); // 304 bytes on the wire
        assert!(parse_corpus_line(&long).is_err());
    }
}
