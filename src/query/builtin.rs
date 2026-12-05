use std::sync::atomic::{AtomicUsize, Ordering};
use super::{QueryEntry, QuerySource};

static CORPUS: &str = include_str!("../../assets/builtin_corpus.txt");

pub struct BuiltinQuerySource {
    entries: Vec<QueryEntry>,
    index:   AtomicUsize,
}

impl BuiltinQuerySource {
    pub fn new() -> Self {
        let entries: Vec<QueryEntry> = CORPUS
            .lines()
            .filter_map(|line| super::parse_corpus_line(line).expect("built-in corpus"))
            .collect();
        Self { entries, index: AtomicUsize::new(0) }
    }
}

impl QuerySource for BuiltinQuerySource {
    fn next(&self) -> QueryEntry {
        let idx = self.index.fetch_add(1, Ordering::Relaxed) % self.entries.len();
        self.entries[idx].clone()
    }
    fn all_wire_pairs(&self) -> Vec<(String, u16)> {
        self.entries.iter().map(|e| (e.name.clone(), e.qtype)).collect()
    }
}
