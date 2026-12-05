//! Checks that a reply answers the query it claims to answer.
//!
//! The firehose RX path counts replies by rcode without matching them to a query:
//! that is what makes it fast, and it is why a server that answered one question
//! with another question's answer would be invisible here. `--random` already
//! writes a run nonce and a per-query counter into every name, so a reply carries
//! the identity of its query in its own question section, and checking it costs
//! one decode and one bit.
//!
//! What it can prove: a reply whose nonce is not this run's did not answer a query
//! of this run, and a counter value seen twice means the same name was answered
//! twice. What it cannot prove: that a reply reached the worker that sent it (RSS
//! scatters replies across queues, so the bitmap is shared and the check is global).

use std::sync::atomic::{AtomicU64, Ordering};

/// Streams the bitmap covers. `WireQueryPool::new_cursor` hands out one per worker,
/// so this is the worker count a run may reach before the check gives up on range.
const MAX_STREAMS: u64 = 32;
/// Queries per stream the bitmap covers: 2^21, about 2.1 M. At 400 000 q/s over
/// eight workers a 20 s run reaches roughly 1 M per stream, so this is ~2x the
/// longest run the bench does. Beyond it the counter is reported out of range
/// rather than silently wrapping onto another query's bit.
const STREAM_BITS: u64 = 21;
/// `new_cursor` shifts the stream number by this much.
const STREAM_SHIFT: u64 = 40;

/// Counts of what the replies of one run looked like.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct VerifyCounts {
    /// Replies whose question was this run's shape and this run's nonce.
    pub checked: u64,
    /// Replies carrying a nonce from no query this run sent.
    pub foreign_nonce: u64,
    /// Replies whose counter had already been answered.
    pub duplicate: u64,
    /// Replies past what the bitmap covers; neither confirmed nor denied.
    pub out_of_range: u64,
    /// Replies whose question section was not the `--random` shape at all.
    pub unparsable: u64,
}

/// A shared, fixed-size record of which queries have been answered.
pub struct ReplyVerifier {
    nonce: u64,
    seen: Vec<AtomicU64>,
    checked: AtomicU64,
    foreign_nonce: AtomicU64,
    duplicate: AtomicU64,
    out_of_range: AtomicU64,
    unparsable: AtomicU64,
}

impl ReplyVerifier {
    /// Builds a verifier for one run nonce. Allocates the bitmap up front (8 MiB),
    /// off the hot path, so `observe` never allocates.
    pub fn new(nonce: u64) -> Self {
        let words = ((MAX_STREAMS << STREAM_BITS) / 64) as usize;
        Self {
            nonce,
            seen: (0..words).map(|_| AtomicU64::new(0)).collect(),
            checked: AtomicU64::new(0),
            foreign_nonce: AtomicU64::new(0),
            duplicate: AtomicU64::new(0),
            out_of_range: AtomicU64::new(0),
            unparsable: AtomicU64::new(0),
        }
    }

    /// Records one reply, given its DNS bytes. Returns nothing: a mismatch is a
    /// count, never a reason to drop a packet or change what the run measures.
    pub fn observe(&self, dns: &[u8]) {
        let Some((nonce, index)) = crate::dns::response::parse_unique_question(dns) else {
            self.unparsable.fetch_add(1, Ordering::Relaxed);
            return;
        };
        if nonce != self.nonce {
            self.foreign_nonce.fetch_add(1, Ordering::Relaxed);
            return;
        }
        let stream = index >> STREAM_SHIFT;
        let within = index & ((1u64 << STREAM_SHIFT) - 1);
        if stream >= MAX_STREAMS || within >= (1u64 << STREAM_BITS) {
            self.out_of_range.fetch_add(1, Ordering::Relaxed);
            return;
        }
        self.checked.fetch_add(1, Ordering::Relaxed);
        let bit = (stream << STREAM_BITS) | within;
        let word = (bit / 64) as usize;
        let mask = 1u64 << (bit % 64);
        if self.seen[word].fetch_or(mask, Ordering::Relaxed) & mask != 0 {
            self.duplicate.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Reads the counts. Safe to call while workers are still observing; the
    /// figures are then a snapshot that may be a few replies behind.
    pub fn counts(&self) -> VerifyCounts {
        VerifyCounts {
            checked: self.checked.load(Ordering::Relaxed),
            foreign_nonce: self.foreign_nonce.load(Ordering::Relaxed),
            duplicate: self.duplicate.load(Ordering::Relaxed),
            out_of_range: self.out_of_range.load(Ordering::Relaxed),
            unparsable: self.unparsable.load(Ordering::Relaxed),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reply(nonce: u64, index: u64) -> Vec<u8> {
        let mut v = vec![0u8; 12];
        let label = format!("{nonce:016x}{index:016x}");
        v.push(label.len() as u8);
        v.extend_from_slice(label.as_bytes());
        v
    }

    #[test]
    fn a_name_answered_twice_is_counted_once_as_a_duplicate() {
        let v = ReplyVerifier::new(7);
        v.observe(&reply(7, 3));
        v.observe(&reply(7, 3));
        let c = v.counts();
        assert_eq!(c.checked, 2);
        assert_eq!(c.duplicate, 1);
        assert_eq!(c.foreign_nonce, 0);
    }

    #[test]
    fn distinct_names_of_distinct_streams_never_collide() {
        let v = ReplyVerifier::new(7);
        for stream in 0..MAX_STREAMS {
            for i in 0..64u64 {
                v.observe(&reply(7, (stream << STREAM_SHIFT) | i));
            }
        }
        let c = v.counts();
        assert_eq!(c.checked, MAX_STREAMS * 64);
        assert_eq!(c.duplicate, 0);
    }

    #[test]
    fn a_reply_from_another_run_is_not_counted_as_answered() {
        let v = ReplyVerifier::new(7);
        v.observe(&reply(8, 1));
        let c = v.counts();
        assert_eq!(c.foreign_nonce, 1);
        assert_eq!(c.checked, 0);
    }

    #[test]
    fn a_counter_past_the_bitmap_is_reported_rather_than_wrapped() {
        let v = ReplyVerifier::new(7);
        v.observe(&reply(7, 1u64 << STREAM_BITS));
        v.observe(&reply(7, MAX_STREAMS << STREAM_SHIFT));
        let c = v.counts();
        assert_eq!(c.out_of_range, 2);
        assert_eq!(c.checked, 0);
    }

    #[test]
    fn a_reply_that_is_not_the_random_shape_is_counted_apart() {
        let v = ReplyVerifier::new(7);
        v.observe(&[0u8; 12]);
        assert_eq!(v.counts().unparsable, 1);
    }
}
