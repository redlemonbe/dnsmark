use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};

use anyhow::Context;

use super::{QueryEntry, QuerySource};

pub struct FileQuerySource {
    entries: Vec<QueryEntry>,
    index: AtomicUsize,
}

impl FileQuerySource {
    pub fn load(path: &Path) -> anyhow::Result<Self> {
        let content = std::fs::read_to_string(path)
            .with_context(|| format!("read query file {}", path.display()))?;
        let mut entries: Vec<QueryEntry> = Vec::new();
        for (n, line) in content.lines().enumerate() {
            match super::parse_corpus_line(line) {
                Ok(Some(entry)) => entries.push(entry),
                Ok(None) => {}
                Err(e) => anyhow::bail!("query file {}, line {}: {e}", path.display(), n + 1),
            }
        }
        if entries.is_empty() {
            anyhow::bail!("query file {} contains no valid entries", path.display());
        }
        Ok(Self { entries, index: AtomicUsize::new(0) })
    }
}

impl QuerySource for FileQuerySource {
    fn next(&self) -> QueryEntry {
        let len = self.entries.len();
        let idx = self.index.fetch_add(1, Ordering::Relaxed) % len;
        self.entries[idx].clone()
    }

    fn all_wire_pairs(&self) -> Vec<(String, u16)> {
        self.entries.iter().map(|e| (e.name.clone(), e.qtype)).collect()
    }
}
