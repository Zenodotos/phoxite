//! The decoded summaries read last, by content hash.

use std::collections::HashMap;
use std::sync::Arc;

use crate::summary::FileSummary;

/// The encoded size one generation holds before the older one is dropped.
const GENERATION: usize = 2 << 20;

type Entries = HashMap<[u8; 32], (Arc<FileSummary>, usize)>;

/// Two generations: a summary asked for again moves to the recent one, and
/// what wasn't asked for since the last turn is dropped with the older one.
#[derive(Default)]
pub(super) struct SummaryCache {
    recent: Entries,
    older: Entries,
    size: usize,
}

impl SummaryCache {
    pub(super) fn get(&mut self, hash: &[u8; 32]) -> Option<Arc<FileSummary>> {
        if let Some((summary, _)) = self.recent.get(hash) {
            return Some(summary.clone());
        }
        let (summary, size) = self.older.remove(hash)?;
        self.insert(*hash, summary.clone(), size);
        Some(summary)
    }

    pub(super) fn insert(&mut self, hash: [u8; 32], summary: Arc<FileSummary>, size: usize) {
        if self.size >= GENERATION {
            self.older = std::mem::take(&mut self.recent);
            self.size = 0;
        }
        if self.recent.insert(hash, (summary, size)).is_none() {
            self.size += size;
        }
    }
}
