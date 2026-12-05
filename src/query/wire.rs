// Pre-built wire-format DNS query pool — zero-allocation hot path.
//
// Build once at startup; write_next_with_id() in the critical loop copies a
// pre-built template (~30–60 bytes) and patches 2 bytes (the transaction ID).
// No heap allocation, no String parsing, no label-splitting in the hot path.

/// Maximum DNS query wire length we support (standard 512-byte UDP limit).
pub const MAX_QUERY: usize = 512;

/// Pool of pre-built DNS wire queries (transaction ID = 0x00 0x00). The round-robin
/// cursor is **caller-owned** (a per-worker local counter), so worker threads share
/// only the read-only `templates` — no shared atomic, no cross-core cache-line bounce.
pub struct WireQueryPool {
    templates: Vec<Box<[u8]>>,
    /// `--random`: byte offset, inside the single template, of the 16 hex digits that are
    /// rewritten for every query. `None` for file / built-in corpora.
    unique_at: Option<usize>,
    /// Hands each worker its own slice of the cursor space in `--random` mode.
    next_stream: std::sync::atomic::AtomicUsize,
}

/// Bits of a cursor left to the per-worker counter in `--random` mode; the bits above carry
/// the worker's stream number. 2^40 names per worker is ~12 days at 1 M q/s.
const STREAM_SHIFT: u32 = if usize::BITS >= 64 { 40 } else { 20 };

/// See [`WireQueryPool::grouped_by_length`].
const GROUP_BLOCK: usize = 4096;

/// Hex digits rewritten per query (a u64 cursor).
const UNIQUE_DIGITS: usize = 16;

impl WireQueryPool {
    /// Build the pool from (name, qtype) pairs. Panics if `entries` is empty; returns an
    /// error (rather than a panic) for any name that can't be wire-encoded — this runs once
    /// at startup per unique name, so validating here costs nothing on the hot path
    /// (`write_with_index`, called per-packet, only ever copies an already-validated
    /// template).
    pub fn from_pairs(entries: &[(String, u16)], edns: Option<u16>) -> Result<Self, String> {
        assert!(!entries.is_empty(), "WireQueryPool: empty entry list");
        let templates = entries
            .iter()
            .map(|(name, qtype)| build_wire_template(name, *qtype, edns))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Self { templates, unique_at: None, next_stream: std::sync::atomic::AtomicUsize::new(0) })
    }

    /// Reorder the templates so that queries of one wire length follow each other, inside
    /// blocks of [`GROUP_BLOCK`] templates: the kernel-UDP senders hand a run of equal-length
    /// queries to the kernel as one segmented send. Every query is still sent once per pass
    /// over the corpus, and within `GROUP_BLOCK` positions of its place in the file.
    pub fn grouped_by_length(mut self) -> Self {
        if self.unique_at.is_none() {
            for block in self.templates.chunks_mut(GROUP_BLOCK) { block.sort_by_key(|t| t.len()); }
        }
        self
    }

    /// `--random`: a pool that emits a never-repeated name for every query.
    ///
    /// The single template is `<16 hex: run nonce><16 hex: cursor>.<base_domain>`. The
    /// nonce is drawn once per process (two runs do not share names, so the second one
    /// cannot be served from what the first one cached); `write_with_index` overwrites the
    /// cursor half in place, so the hot path still allocates nothing. Cursors come from
    /// [`WireQueryPool::new_cursor`], which gives every worker a disjoint range — names are
    /// distinct by construction, not by luck.
    pub fn unique_names(base_domain: &str, qtype: u16, edns: Option<u16>) -> Result<Self, String> {
        let nonce: u64 = rand::random();
        let name = format!("{:016x}{:016x}.{}", nonce, 0u64, base_domain.trim_end_matches('.'));
        let template = build_wire_template(&name, qtype, edns)?;
        // 12-byte header, 1 length byte, then the 32-digit label: the cursor is its 2nd half.
        let unique_at = 12 + 1 + UNIQUE_DIGITS;
        debug_assert_eq!(template[12] as usize, 2 * UNIQUE_DIGITS);
        Ok(Self {
            templates: vec![template],
            unique_at: Some(unique_at),
            next_stream: std::sync::atomic::AtomicUsize::new(0),
        })
    }

    /// The run nonce of a `--random` pool: the first half of the unique label, which
    /// every query of this run carries and no other run can produce. `None` for a
    /// corpus pool, which has no such label.
    pub fn unique_nonce(&self) -> Option<u64> {
        self.unique_at?;
        crate::dns::response::parse_unique_question(&self.templates[0]).map(|(nonce, _)| nonce)
    }

    /// Starting value for a worker's private cursor (called once per worker, off the hot
    /// path). File / built-in corpora: `hint`, any value will do. `--random`: the start of
    /// a range no other worker will ever enter.
    pub fn new_cursor(&self, hint: usize) -> usize {
        if self.unique_at.is_some() {
            self.next_stream.fetch_add(1, std::sync::atomic::Ordering::Relaxed) << STREAM_SHIFT
        } else {
            hint
        }
    }

    /// Write the template at caller-owned cursor `local_idx` (mod len) into `buf`,
    /// patch the transaction ID, return the bytes written. `buf` must be >= the
    /// template length. The copy is a plain `copy_from_slice`: at these sizes
    /// (30–60 B) it is as fast as — or faster than — a hand-rolled SIMD copy under
    /// `-O3` (the compiler emits `vmovdqu`/`vmovq` inline), with no `unsafe`.
    /// See docs/WHITEPAPER.md §10 for the measurements.
    #[inline]
    pub fn write_with_index(&self, local_idx: usize, id: u16, buf: &mut [u8]) -> usize {
        let idx = local_idx % self.templates.len();
        let tmpl = &self.templates[idx];
        let len = tmpl.len();
        buf[..len].copy_from_slice(tmpl);
        buf[0] = (id >> 8) as u8;
        buf[1] = id as u8;
        if let Some(at) = self.unique_at {
            write_hex16(local_idx as u64, &mut buf[at..at + UNIQUE_DIGITS]);
        }
        len
    }
}

/// `v` as 16 lowercase hex digits, most significant first. No allocation, no formatting
/// machinery: this runs once per query in `--random` mode.
#[inline]
fn write_hex16(v: u64, out: &mut [u8]) {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    for (i, b) in out.iter_mut().enumerate().take(UNIQUE_DIGITS) {
        *b = HEX[((v >> (60 - 4 * i)) & 0xf) as usize];
    }
}

/// Whether `name` / `qtype` can be put on the wire at all.
pub fn check_query(name: &str, qtype: u16, edns: Option<u16>) -> Result<(), String> {
    build_wire_template(name, qtype, edns).map(|_| ())
}

/// Build a wire-format DNS query with ID = 0x00 0x00. Errors instead of producing an
/// oversized or malformed template — the only guard against this used to be a
/// `debug_assert!`, compiled out in `--release` (the profile this tool actually ships and is
/// tested with), so a query name from a `-d` corpus that wire-encoded past `MAX_QUERY` bytes
/// would silently build an oversized template, then panic later — mid-run, in the hot path,
/// abort-on-panic (`Cargo.toml`'s `[profile.release]`) taking the whole benchmark down —
/// the first time that template got copied into a caller's fixed-size buffer.
fn build_wire_template(name: &str, qtype: u16, edns: Option<u16>) -> Result<Box<[u8]>, String> {
    let mut buf = Vec::with_capacity(MAX_QUERY);
    buf.extend_from_slice(&[0x00, 0x00]); // ID placeholder
    buf.extend_from_slice(&0x0100u16.to_be_bytes()); // flags: RD=1
    buf.extend_from_slice(&1u16.to_be_bytes()); // QDCOUNT = 1
    buf.extend_from_slice(&[0, 0, 0, 0]); // ANCOUNT = NSCOUNT = 0
    buf.extend_from_slice(&(edns.is_some() as u16).to_be_bytes()); // ARCOUNT: the OPT RR, if any
    let trimmed = name.trim_end_matches('.');
    for label in trimmed.split('.') {
        if label.is_empty() {
            continue;
        }
        let b = label.as_bytes();
        // RFC 1035 §3.1: a label is at most 63 octets. This isn't just a size cap — a
        // length byte >= 64 sets one of the top two bits, which the wire format reserves
        // for a compression-pointer prefix, so a receiver would misparse an over-length
        // label as the start of a pointer rather than reject it as a literal label.
        if b.len() > 63 {
            return Err(format!(
                "query name {name:?}: label {label:?} is {} bytes, DNS labels are limited \
                 to 63 (RFC 1035 §3.1)",
                b.len()
            ));
        }
        buf.push(b.len() as u8);
        buf.extend_from_slice(b);
    }
    buf.push(0x00); // root label
    // RFC 1035 2.3.4: a name is at most 255 octets on the wire, length bytes and root included.
    if buf.len() - 12 > 255 {
        return Err(format!("query name {name:?}: {} bytes on the wire, DNS names are limited to 255 (RFC 1035 2.3.4)", buf.len() - 12));
    }
    buf.extend_from_slice(&qtype.to_be_bytes());
    buf.extend_from_slice(&1u16.to_be_bytes()); // QCLASS = IN
    if let Some(bufsize) = edns {
        buf.extend_from_slice(&crate::dns::opt_rr(bufsize));
    }
    // 12 + 255 + 4 + 11 = 282 bytes at most: always inside a MAX_QUERY buffer.
    debug_assert!(buf.len() <= MAX_QUERY);
    Ok(buf.into_boxed_slice())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_id_patch() {
        let pool = WireQueryPool::from_pairs(&[("example.com".to_string(), 1)], None).unwrap();
        let mut buf = [0u8; MAX_QUERY];
        let len = pool.write_with_index(0, 0xBEEF, &mut buf);
        assert_eq!(buf[0], 0xBE);
        assert_eq!(buf[1], 0xEF);
        assert!(len > 12); // at least header + qname + qtype + qclass
    }

    #[test]
    fn the_cursor_walks_the_templates_in_order_and_wraps() {
        let pool = WireQueryPool::from_pairs(&[
            ("a.com".to_string(), 1),
            ("b.com".to_string(), 1),
        ], None).unwrap();
        let query = |idx: usize| {
            let mut buf = [0u8; MAX_QUERY];
            let n = pool.write_with_index(idx, 7, &mut buf);
            buf[..n].to_vec()
        };
        assert_ne!(query(0), query(1), "two names, two queries");
        assert_eq!(query(2), query(0), "the third call is the first name again");
        assert_eq!(&query(1)[12..18], b"\x01b\x03com", "and the second one is b.com");
    }

    #[test]
    fn wire_format_structure() {
        let pool = WireQueryPool::from_pairs(&[("www.example.com".to_string(), 1)], None).unwrap();
        let mut buf = [0u8; MAX_QUERY];
        let len = pool.write_with_index(0, 0x0042, &mut buf);
        // Header: ID + flags + counts = 12 bytes
        assert!(len >= 12);
        // QR=0 (query), RD=1
        assert_eq!(buf[2], 0x01);
        assert_eq!(buf[3], 0x00);
        // QDCOUNT = 1
        assert_eq!(u16::from_be_bytes([buf[4], buf[5]]), 1);
    }

    #[test]
    fn oversized_label_rejected_not_panicked() {
        // 64 bytes: one over the RFC 1035 §3.1 label limit.
        let label = "a".repeat(64);
        let name = format!("{label}.example.com");
        let err = build_wire_template(&name, 1, None).unwrap_err();
        assert!(err.contains("63"), "error should cite the RFC limit: {err}");
    }

    #[test]
    fn max_length_label_accepted() {
        // Exactly 63 bytes must still succeed — the boundary, not just past it.
        let label = "a".repeat(63);
        let name = format!("{label}.example.com");
        assert!(build_wire_template(&name, 1, None).is_ok());
    }

    #[test]
    fn a_name_longer_than_255_octets_is_rejected_not_sent() {
        // Ten labels of 63 bytes: each one valid, the name is not (RFC 1035 2.3.4).
        let name = (0..10).map(|_| "a".repeat(63)).collect::<Vec<_>>().join(".");
        let err = build_wire_template(&name, 1, None).unwrap_err();
        assert!(err.contains("255"), "{err}");
        // 253 characters in four labels is the longest name there is: 255 octets on the wire.
        let longest = format!("{0}.{0}.{0}.{1}", "a".repeat(63), "a".repeat(61));
        assert_eq!(build_wire_template(&longest, 1, None).unwrap().len(), 12 + 255 + 4);
    }

    #[test]
    fn from_pairs_propagates_the_first_bad_name_as_an_error_not_a_panic() {
        let bad = "a".repeat(64);
        let entries = vec![("example.com".to_string(), 1), (bad, 1)];
        assert!(WireQueryPool::from_pairs(&entries, None).is_err());
    }

    /// The question section of a query written by the pool, as a parser would see it.
    fn qname_of(buf: &[u8], len: usize) -> Vec<u8> {
        buf[12..len - 4].to_vec()
    }

    #[test]
    fn random_mode_never_emits_the_same_name_twice_across_workers() {
        let pool = WireQueryPool::unique_names("bench.invalid.", 1, None).unwrap();
        let mut buf = [0u8; MAX_QUERY];
        let mut seen = std::collections::HashSet::new();
        const WORKERS: usize = 16;
        const PER_WORKER: usize = 20_000; // far more than the 4,096-name pool it replaces
        for _ in 0..WORKERS {
            let mut cursor = pool.new_cursor(12345);
            for q in 0..PER_WORKER {
                let len = pool.write_with_index(cursor, q as u16, &mut buf);
                cursor = cursor.wrapping_add(1);
                assert!(seen.insert(qname_of(&buf, len)), "name emitted twice");
            }
        }
        assert_eq!(seen.len(), WORKERS * PER_WORKER);
    }

    #[test]
    fn a_random_name_is_a_well_formed_query_under_the_base_domain() {
        let pool = WireQueryPool::unique_names("bench.invalid.", 28, None).unwrap();
        let mut buf = [0u8; MAX_QUERY];
        let len = pool.write_with_index(pool.new_cursor(0), 0xBEEF, &mut buf);
        assert_eq!(&buf[..2], &[0xBE, 0xEF]);
        assert_eq!(buf[12], 32, "one 32-digit label");
        assert!(buf[13..45].iter().all(|b| b.is_ascii_hexdigit()));
        assert_eq!(&buf[45..len - 4], b"\x05bench\x07invalid\x00");
        assert_eq!(u16::from_be_bytes([buf[len - 4], buf[len - 3]]), 28);
    }

    #[test]
    fn two_runs_do_not_share_random_names() {
        let a = WireQueryPool::unique_names("bench.invalid.", 1, None).unwrap();
        let b = WireQueryPool::unique_names("bench.invalid.", 1, None).unwrap();
        let (mut ba, mut bb) = ([0u8; MAX_QUERY], [0u8; MAX_QUERY]);
        let la = a.write_with_index(a.new_cursor(0), 0, &mut ba);
        let lb = b.write_with_index(b.new_cursor(0), 0, &mut bb);
        assert_ne!(qname_of(&ba, la), qname_of(&bb, lb));
    }

    #[test]
    fn a_file_corpus_is_left_untouched_by_the_cursor() {
        let pool = WireQueryPool::from_pairs(&[("www.example.com".to_string(), 1)], None).unwrap();
        let (mut b1, mut b2) = ([0u8; MAX_QUERY], [0u8; MAX_QUERY]);
        let l1 = pool.write_with_index(pool.new_cursor(7), 1, &mut b1);
        let l2 = pool.write_with_index(pool.new_cursor(7).wrapping_add(1), 1, &mut b2);
        assert_eq!(pool.new_cursor(7), 7);
        assert_eq!(&b1[..l1], &b2[..l2]);
    }

    #[test]
    fn grouping_by_length_keeps_every_query_once_and_puts_equal_lengths_together() {
        let names: Vec<(String, u16)> = (0..300)
            .map(|i| (format!("{}{}.example", "x".repeat(i % 7), i), 1u16)).collect();
        let plain = WireQueryPool::from_pairs(&names, None).unwrap();
        let grouped = WireQueryPool::from_pairs(&names, None).unwrap().grouped_by_length();
        let all = |p: &WireQueryPool| {
            let mut v: Vec<Vec<u8>> = (0..300).map(|i| {
                let mut b = [0u8; MAX_QUERY];
                let n = p.write_with_index(i, 0, &mut b);
                b[..n].to_vec()
            }).collect();
            let lens: Vec<usize> = v.iter().map(|q| q.len()).collect();
            v.sort();
            (v, lens)
        };
        let (plain_set, _) = all(&plain);
        let (grouped_set, lens) = all(&grouped);
        assert_eq!(plain_set, grouped_set, "same queries, each once");
        assert!(lens.windows(2).all(|w| w[0] <= w[1]), "one block: lengths never go back down");
    }

    /// A query the way nearly every real resolver sends one (RFC 6891).
    #[test]
    fn an_edns_query_carries_exactly_one_opt_rr_and_says_so_in_its_header() {
        let pool = WireQueryPool::from_pairs(&[("www.example.com".to_string(), 1)], Some(1232)).unwrap();
        let mut buf = [0u8; MAX_QUERY];
        let len = pool.write_with_index(0, 0x0042, &mut buf);
        assert_eq!(u16::from_be_bytes([buf[10], buf[11]]), 1, "ARCOUNT counts the OPT RR");
        assert_eq!(&buf[len - 11..len], &crate::dns::opt_rr(1232), "an OPT RR, last");
        assert_eq!(buf[len - 9], 41, "TYPE = OPT");
        assert_eq!(u16::from_be_bytes([buf[len - 8], buf[len - 7]]), 1232, "the advertised size");
        assert_eq!(buf[len - 6] & 0x80, 0, "the DO bit stays clear");
    }

    /// Without the option the bytes are the ones every earlier release sent, so a figure
    /// measured before it stays comparable.
    #[test]
    fn without_edns_a_query_is_the_bytes_it_always_was() {
        let entries = [("www.example.com".to_string(), 1)];
        let (mut pb, mut eb) = ([0u8; MAX_QUERY], [0u8; MAX_QUERY]);
        let pl = WireQueryPool::from_pairs(&entries, None).unwrap().write_with_index(0, 7, &mut pb);
        let el = WireQueryPool::from_pairs(&entries, Some(1232)).unwrap().write_with_index(0, 7, &mut eb);
        assert_eq!(el, pl + 11, "11 bytes of OPT RR, and nothing else");
        assert_eq!(pb[..10], eb[..10], "same header down to ARCOUNT");
        assert_eq!(u16::from_be_bytes([pb[10], pb[11]]), 0, "no OPT, no ARCOUNT");
        assert_eq!(pb[12..pl], eb[12..pl], "and the same question");
    }

    /// --random rewrites 16 hex digits in place inside the template: the OPT RR sits behind
    /// the question, so that offset must not move.
    #[test]
    fn a_random_edns_query_still_rewrites_its_name_in_place() {
        let pool = WireQueryPool::unique_names("bench.invalid.", 1, Some(1232)).unwrap();
        let mut buf = [0u8; MAX_QUERY];
        let cursor = pool.new_cursor(0);
        let len = pool.write_with_index(cursor, 0xBEEF, &mut buf);
        assert_eq!(buf[12], 32, "one 32-digit label");
        assert!(buf[13..45].iter().all(|b| b.is_ascii_hexdigit()));
        assert_eq!(&buf[45..len - 15], b"\x05bench\x07invalid\x00");
        assert_eq!(&buf[len - 11..len], &crate::dns::opt_rr(1232));
        let first = buf[13..45].to_vec();
        pool.write_with_index(cursor.wrapping_add(1), 0xBEEF, &mut buf);
        assert_ne!(first, buf[13..45].to_vec(), "a new name every query");
    }
}
