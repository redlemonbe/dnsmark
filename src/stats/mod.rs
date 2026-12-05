pub mod oom_guard;
pub mod snapshot;

use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::time::Instant;

use hdrhistogram::Histogram;
use parking_lot::Mutex;

pub use snapshot::StatsSnapshot;

/// What [`StatsCollector::reset_window`] does with the queries in flight when the
/// measurement window opens.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowCarry {
    /// Open loop: nothing in flight that the window has to account for.
    None,
    /// Closed loop whose losses all end up as timeouts (UDP): derive it from the counters.
    Derived,
    /// Closed loop that counts its in-flight queries itself (TCP, DoT, DoQ).
    Counted,
}

pub struct StatsCollector {
    pub sent: AtomicU64,
    pub completed: AtomicU64,
    pub timeouts: AtomicU64,
    pub errors: AtomicU64,
    pub rcode_noerror: AtomicU64,
    pub rcode_nxdomain: AtomicU64,
    pub rcode_servfail: AtomicU64,
    pub rcode_refused: AtomicU64,
    pub rcode_other: AtomicU64,
    /// Queries a stream transport (TCP, DoT, DoQ) has in flight: sent, and neither answered
    /// nor timed out nor failed. Counted rather than derived, because a connection that dies
    /// counts its queries as errors and the derivation would miss them. One atomic pair per
    /// query, which those transports can afford (the UDP paths cannot, and do not use it).
    in_flight:       AtomicI64,
    histogram:       Mutex<Histogram<u64>>,
    /// `--ramp`: the latencies of every measured step, kept when the per-step histogram is
    /// cleared, so the final report has the run's percentiles and not an empty histogram.
    ramp_total:      Mutex<Histogram<u64>>,
    /// `--verify-unique`: one 64-bit hash per query name actually sent.
    name_hashes:     Mutex<Vec<u64>>,
    inflight_sum:    AtomicU64,
    inflight_count:  AtomicU64,
    inflight_max:    AtomicU64,
    /// Monotone offset (ns since collector creation) of the last TX completion.
    /// Set via inc_sent_n() using start.elapsed(). Never a UNIX timestamp.
    last_egress_ns:  AtomicU64,
    /// Offset (ns from creation) when the current measurement window started
    /// (set by reset_window() after warm-up); 0 = since creation.
    window_start_ns: AtomicU64,
    /// Monotone clock captured at creation — anchors last_egress_ns.
    start:           Instant,
}

impl StatsCollector {
    pub fn new() -> Self {
        Self {
            sent: AtomicU64::new(0),
            completed: AtomicU64::new(0),
            timeouts: AtomicU64::new(0),
            errors: AtomicU64::new(0),
            rcode_noerror: AtomicU64::new(0),
            rcode_nxdomain: AtomicU64::new(0),
            rcode_servfail: AtomicU64::new(0),
            rcode_refused: AtomicU64::new(0),
            rcode_other: AtomicU64::new(0),
            inflight_sum:    AtomicU64::new(0),
            inflight_count:  AtomicU64::new(0),
            inflight_max:    AtomicU64::new(0),
            last_egress_ns:  AtomicU64::new(0),
            window_start_ns: AtomicU64::new(0),
            in_flight:       AtomicI64::new(0),
            start:           Instant::now(),
            name_hashes:     Mutex::new(Vec::new()),
            ramp_total: Mutex::new(
                Histogram::new_with_bounds(1, 60_000_000, 3).expect("create HDR histogram"),
            ),
            histogram: Mutex::new(
                Histogram::new_with_bounds(1, 60_000_000, 3)
                    .expect("create HDR histogram"),
            ),
        }
    }

    /// Count N queries handed to the transport (a TX-ring submission on AF_XDP, an accepted
    /// send on a socket) and record the timestamp
    /// as a monotone offset from self.start — no UNIX clock, no reconstruction.
    pub fn inc_sent_n(&self, n: usize) {
        self.sent.fetch_add(n as u64, Ordering::Relaxed);
        let elapsed_ns = self.start.elapsed().as_nanos() as u64;
        self.last_egress_ns.store(elapsed_ns, Ordering::Relaxed);
    }

    /// Discard everything counted so far and open a fresh measurement window.
    /// Called after a warm-up period so steady-state numbers exclude XSK bind,
    /// ring fill and NIC ramp.
    ///
    /// `carry` says what happens to the queries in flight at this instant (see
    /// [`WindowCarry`]): where they can be counted, they stay counted as sent, because their
    /// replies are about to be counted as completed. Zeroing `sent` under them made
    /// `completed` exceed `sent` and hid up to one full window of real loss.
    ///
    /// What is left: `in_flight` is read here and now, while `sent` and `completed` are
    /// folded by the workers every 10 ms, so the three disagree by up to one fold. The
    /// residue shows up in the report as a counter skew, it is not silenced.
    pub fn reset_window(&self, carry: WindowCarry) {
        self.window_start_ns.store(self.start.elapsed().as_nanos() as u64, Ordering::Relaxed);
        let carried = match carry {
            WindowCarry::None => 0,
            // UDP closed loop: a query that does not come back is counted as a timeout, so
            // what is in flight is what has neither a reply nor a timeout.
            WindowCarry::Derived => self.sent.load(Ordering::Relaxed)
                .saturating_sub(self.completed.load(Ordering::Relaxed))
                .saturating_sub(self.timeouts.load(Ordering::Relaxed)),
            WindowCarry::Counted => self.in_flight.load(Ordering::Relaxed).max(0) as u64,
        };
        for a in [&self.sent, &self.completed, &self.timeouts, &self.errors,
                  &self.rcode_noerror, &self.rcode_nxdomain, &self.rcode_servfail,
                  &self.rcode_refused, &self.rcode_other,
                  &self.inflight_sum, &self.inflight_count, &self.inflight_max] {
            a.store(0, Ordering::Relaxed);
        }
        self.sent.store(carried, Ordering::Relaxed);
        // `reset`, not `clear`: `clear` keeps the recorded minimum and maximum, and the
        // window then reported the warm-up extremes as its own.
        self.histogram.lock().reset();
        self.ramp_total.lock().reset();
        self.name_hashes.lock().clear();
    }

    /// Seconds since the measurement window opened, `None` while it has not (warm-up, or a
    /// ramp, which has no single window).
    pub fn window_open_secs(&self) -> Option<f64> {
        let w = self.window_start_ns.load(Ordering::Relaxed);
        if w == 0 { return None; }
        Some((self.start.elapsed().as_nanos() as u64).saturating_sub(w) as f64 / 1e9)
    }

    /// `--verify-unique`: hand over a worker's batch of name hashes (the batch is emptied).
    pub fn add_name_hashes(&self, batch: &mut Vec<u64>) {
        if !batch.is_empty() { self.name_hashes.lock().append(batch); }
    }

    /// `--verify-unique`: how many distinct query names were sent (by 64-bit hash of the
    /// question section). `None` when nothing was recorded. Sorts in place: call once, at
    /// the end of the run.
    pub fn distinct_names(&self) -> Option<u64> {
        let mut h = self.name_hashes.lock();
        if h.is_empty() { return None; }
        h.sort_unstable();
        Some(1 + h.windows(2).filter(|w| w[0] != w[1]).count() as u64)
    }

    #[cfg(feature = "xdp")]
    pub fn inc_timeout(&self) {
        self.timeouts.fetch_add(1, Ordering::Relaxed);
    }

    /// Bulk-increment completed counter (throughput path, no RTT recorded).
    /// Bulk-record completions by parsed rcode (throughput path; no latency sample).
    pub fn record_rcodes(&self, noerror: u64, nxdomain: u64, servfail: u64, refused: u64, other: u64) {
        let total = noerror + nxdomain + servfail + refused + other;
        if total == 0 { return; }
        self.completed.fetch_add(total, Ordering::Relaxed);
        if noerror  > 0 { self.rcode_noerror.fetch_add(noerror,  Ordering::Relaxed); }
        if nxdomain > 0 { self.rcode_nxdomain.fetch_add(nxdomain, Ordering::Relaxed); }
        if servfail > 0 { self.rcode_servfail.fetch_add(servfail, Ordering::Relaxed); }
        if refused  > 0 { self.rcode_refused.fetch_add(refused,  Ordering::Relaxed); }
        if other    > 0 { self.rcode_other.fetch_add(other,      Ordering::Relaxed); }
    }

    /// A stream transport sent a query (see `in_flight`).
    #[inline]
    pub fn inc_in_flight(&self) { self.in_flight.fetch_add(1, Ordering::Relaxed); }

    /// `n` of its queries came back, timed out or failed.
    #[inline]
    pub fn dec_in_flight(&self, n: u64) {
        if n > 0 { self.in_flight.fetch_sub(n as i64, Ordering::Relaxed); }
    }

    pub fn inc_error(&self) {
        self.errors.fetch_add(1, Ordering::Relaxed);
    }

    /// Called each TX batch to track outstanding query depth.
    #[cfg(feature = "xdp")]
    #[inline]
    pub fn record_inflight(&self, current: usize) {
        let v = current as u64;
        self.inflight_sum.fetch_add(v, Ordering::Relaxed);
        self.inflight_count.fetch_add(1, Ordering::Relaxed);
        let mut old = self.inflight_max.load(Ordering::Relaxed);
        while v > old {
            match self.inflight_max.compare_exchange_weak(old, v, Ordering::Relaxed, Ordering::Relaxed) {
                Ok(_) => break,
                Err(x) => old = x,
            }
        }
    }

    #[cfg(feature = "xdp")]
    pub fn record_response(&self, rcode: u8, rtt_us: u64) {
        self.completed.fetch_add(1, Ordering::Relaxed);
        match rcode {
            0 => { self.rcode_noerror.fetch_add(1, Ordering::Relaxed); }
            3 => { self.rcode_nxdomain.fetch_add(1, Ordering::Relaxed); }
            2 => { self.rcode_servfail.fetch_add(1, Ordering::Relaxed); }
            5 => { self.rcode_refused.fetch_add(1, Ordering::Relaxed); }
            _ => { self.rcode_other.fetch_add(1, Ordering::Relaxed); }
        }
        let mut h = self.histogram.lock();
        let _ = h.record(rtt_us.max(1));
    }

    /// Record a latency sample only — no completed/rcode bump. The throughput worker
    /// (flood/ramp path) counts completions and rcodes in batches itself, but in ramp
    /// mode it still needs RTTs in the histogram so the p50 SLO has data. Mirrors what
    /// the AF_XDP receiver does at high rate (parking_lot lock, cheap uncontended).
    #[cfg(feature = "xdp")]
    pub fn record_latency_us(&self, rtt_us: u64) {
        let _ = self.histogram.lock().record(rtt_us.max(1));
    }

    /// Per-ramp-step latency window: p50/p95/p99 (microseconds) and sample count for
    /// the RTTs recorded since the last call, then clears the histogram so the next
    /// step measures its own load only. This is what makes `--ramp` emit a
    /// percentiles-vs-load curve (the methodology output).
    ///
    /// `keep`: this was a measured step (not a warm-up): its samples go into the run's total.
    pub fn ramp_step_latency(&self, keep: bool) -> (u64, u64, u64, u64) {
        let mut h = self.histogram.lock();
        if keep { let _ = self.ramp_total.lock().add(&*h); }
        let out = if h.is_empty() {
            (0, 0, 0, 0)
        } else {
            (h.value_at_quantile(0.50), h.value_at_quantile(0.95),
             h.value_at_quantile(0.99), h.len())
        };
        h.reset();
        out
    }

    pub fn snapshot(&self, elapsed_secs: f64) -> StatsSnapshot {
        let sent      = self.sent.load(Ordering::Relaxed);
        let completed = self.completed.load(Ordering::Relaxed);
        let avg_qps   = if elapsed_secs > 0.0 { completed as f64 / elapsed_secs } else { 0.0 };

        // send_qps uses the real egress window — monotone offset from self.start.
        // last_egress_ns = self.start.elapsed().as_nanos() at the last inc_sent_n().
        // Covers the full TX window including in-flight drain after run end.
        // NO UNIX timestamp, NO now-based reconstruction, NO subtraction.
        let send_qps = {
            let last_ns = self.last_egress_ns.load(Ordering::Relaxed);
            let win0 = self.window_start_ns.load(Ordering::Relaxed);
            if last_ns > win0 {
                let egress_secs = (last_ns - win0) as f64 / 1_000_000_000.0;
                if egress_secs > 0.1 { sent as f64 / egress_secs }
                else                  { sent as f64 / elapsed_secs }
            } else {
                if elapsed_secs > 0.0 { sent as f64 / elapsed_secs } else { 0.0 }
            }
        };

        // A ramp reports the latencies of its measured steps; what is left in the per-step
        // histogram by then is the last step's warm-down.
        let (current, total) = (self.histogram.lock(), self.ramp_total.lock());
        let h = if total.is_empty() { &*current } else { &*total };
        let (min_us, avg_us, p50, p95, p99, p999, max_us) = if !h.is_empty() {
            (
                h.min(),
                h.mean(),
                h.value_at_quantile(0.50),
                h.value_at_quantile(0.95),
                h.value_at_quantile(0.99),
                h.value_at_quantile(0.999),
                h.max(),
            )
        } else {
            (0, 0.0, 0, 0, 0, 0, 0)
        };
        let ifl_count = self.inflight_count.load(Ordering::Relaxed);
        let ifl_mean  = if ifl_count > 0 {
            self.inflight_sum.load(Ordering::Relaxed) as f64 / ifl_count as f64
        } else { 0.0 };
        let ifl_max = self.inflight_max.load(Ordering::Relaxed);

        StatsSnapshot {
            queries_sent:       sent,
            queries_completed:  completed,
            queries_lost:       sent.saturating_sub(completed),
            timeouts:           self.timeouts.load(Ordering::Relaxed),
            errors:             self.errors.load(Ordering::Relaxed),
            rcode_noerror:      self.rcode_noerror.load(Ordering::Relaxed),
            rcode_nxdomain:     self.rcode_nxdomain.load(Ordering::Relaxed),
            rcode_servfail:     self.rcode_servfail.load(Ordering::Relaxed),
            rcode_refused:      self.rcode_refused.load(Ordering::Relaxed),
            rcode_other:        self.rcode_other.load(Ordering::Relaxed),
            run_time_s:         elapsed_secs,
            send_qps,
            avg_qps,
            min_us,
            avg_us,
            p50_us:  p50,
            p95_us:  p95,
            p99_us:  p99,
            p999_us: p999,
            max_us,
            inflight_mean: ifl_mean,
            inflight_max:  ifl_max,
            wire_qps:      None,
            server_rx_qps: None,
            server_rx_avg_bytes: None,
            link_mbps:           None,
            generator_nic_drops: None,
            distinct_names:      None,
            ramp_capacity:       None,
        }
    }
}

/// 64-bit FNV-1a of a query's question section (name + type + class), for `--verify-unique`.
#[inline]
pub fn name_hash(question: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in question {
        h ^= b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// Index of an rcode in the five per-rcode counters (NOERROR, NXDOMAIN, SERVFAIL, REFUSED, other).
#[inline]
fn rcode_slot(rcode: u8) -> usize {
    match rcode { 0 => 0, 3 => 1, 2 => 2, 5 => 3, _ => 4 }
}

/// Statistics owned by ONE worker thread and folded into the shared [`StatsCollector`] in
/// batches.
///
/// The closed-loop UDP workers used to call `StatsCollector::record_response` once per
/// reply, i.e. take the process-wide histogram mutex millions of times per second. Past
/// ~16 workers that lock convoys (#20: 4.0 M futex + 3.2 M sched_yield syscalls per 3 s at
/// 32 clients, throughput divided by four). A worker now records into this plain,
/// unshared struct and calls [`LocalStats::flush`] on its 10 ms housekeeping tick, so the
/// shared lock and the shared counters are touched ~100 times per second per worker
/// instead of once per packet.
pub struct LocalStats {
    sent: u64,
    timeouts: u64,
    errors: u64,
    rcodes: [u64; 5],
    hist: Histogram<u64>,
}

impl LocalStats {
    pub fn new() -> Self {
        Self {
            sent: 0,
            timeouts: 0,
            errors: 0,
            rcodes: [0; 5],
            // Same bounds as the shared histogram, so `flush` is a plain bucket-wise add.
            hist: Histogram::new_with_bounds(1, 60_000_000, 3).expect("create HDR histogram"),
        }
    }

    #[inline]
    pub fn inc_sent(&mut self) { self.sent += 1; }

    #[inline]
    pub fn add_sent(&mut self, n: u64) { self.sent += n; }

    #[inline]
    pub fn add_timeouts(&mut self, n: u64) { self.timeouts += n; }

    #[inline]
    pub fn inc_error(&mut self) { self.errors += 1; }

    #[inline]
    pub fn inc_errors(&mut self, n: u64) { self.errors += n; }

    /// A reply matched to its query: one completion, one latency sample.
    #[inline]
    pub fn record_response(&mut self, rcode: u8, rtt_us: u64) {
        self.rcodes[rcode_slot(rcode)] += 1;
        let _ = self.hist.record(rtt_us.max(1));
    }

    /// A latency sample alone (the completion is counted separately).
    #[inline]
    pub fn record_latency_us(&mut self, rtt_us: u64) {
        let _ = self.hist.record(rtt_us.max(1));
    }

    /// A reply that counts as a completion but whose RTT is not a valid sample.
    #[inline]
    pub fn record_rcode(&mut self, rcode: u8) {
        self.rcodes[rcode_slot(rcode)] += 1;
    }

    /// Fold everything recorded since the last flush into `shared`, then start a new batch.
    pub fn flush(&mut self, shared: &StatsCollector) {
        if self.sent > 0 { shared.sent.fetch_add(self.sent, Ordering::Relaxed); self.sent = 0; }
        if self.timeouts > 0 { shared.timeouts.fetch_add(self.timeouts, Ordering::Relaxed); self.timeouts = 0; }
        if self.errors > 0 { shared.errors.fetch_add(self.errors, Ordering::Relaxed); self.errors = 0; }
        let [a, b, c, d, e] = self.rcodes;
        shared.record_rcodes(a, b, c, d, e);
        self.rcodes = [0; 5];
        if !self.hist.is_empty() {
            let _ = shared.histogram.lock().add(&self.hist);
            self.hist.reset();
        }
    }
}

#[cfg(test)]
mod local_stats_tests {
    use super::*;

    #[test]
    fn a_worker_batch_reaches_the_collector_only_when_flushed() {
        let shared = StatsCollector::new();
        let mut local = LocalStats::new();
        for _ in 0..1000 { local.inc_sent(); }
        for i in 0..990u64 { local.record_response(0, 100 + i); }
        local.record_response(3, 250);
        local.record_rcode(2);
        local.add_timeouts(7);
        local.inc_error();

        // Nothing shared is written on the per-packet path.
        let before = shared.snapshot(1.0);
        assert_eq!(before.queries_sent, 0);
        assert_eq!(before.queries_completed, 0);
        assert_eq!(before.p50_us, 0);

        local.flush(&shared);
        let after = shared.snapshot(1.0);
        assert_eq!(after.queries_sent, 1000);
        assert_eq!(after.queries_completed, 992);
        assert_eq!(after.rcode_noerror, 990);
        assert_eq!(after.rcode_nxdomain, 1);
        assert_eq!(after.rcode_servfail, 1);
        assert_eq!(shared.timeouts.load(Ordering::Relaxed), 7);
        assert_eq!(shared.errors.load(Ordering::Relaxed), 1);
        assert!(after.p50_us >= 100 && after.p50_us <= 1100, "p50 = {}", after.p50_us);

        // A flushed batch is not counted twice.
        local.flush(&shared);
        assert_eq!(shared.snapshot(1.0).queries_sent, 1000);
        assert_eq!(shared.snapshot(1.0).queries_completed, 992);
    }
}

#[cfg(test)]
mod distinct_names_tests {
    use super::*;

    #[test]
    fn the_distinct_name_count_sees_through_repeats() {
        let shared = StatsCollector::new();
        assert_eq!(shared.distinct_names(), None);
        let mut a: Vec<u64> = [b"\x01a\x00", b"\x01b\x00", b"\x01a\x00"].iter().map(|q| name_hash(*q)).collect();
        let mut b: Vec<u64> = vec![name_hash(b"\x01c\x00"), name_hash(b"\x01b\x00")];
        shared.add_name_hashes(&mut a);
        shared.add_name_hashes(&mut b);
        assert!(a.is_empty() && b.is_empty());
        assert_eq!(shared.distinct_names(), Some(3)); // a, b, c out of 5 queries
    }
}

#[cfg(test)]
mod window_tests {
    use super::*;

    #[test]
    fn a_query_in_flight_when_the_window_opens_is_counted_with_its_reply() {
        let st = StatsCollector::new();
        st.inc_sent_n(100);
        st.record_rcodes(90, 0, 0, 0, 0);
        st.timeouts.fetch_add(4, Ordering::Relaxed);
        st.reset_window(WindowCarry::Derived); // 6 queries are in flight
        st.inc_sent_n(50);
        st.record_rcodes(55, 0, 0, 0, 0); // 5 of the 6, and the 50 new ones
        let snap = st.snapshot(1.0);
        assert_eq!((snap.queries_sent, snap.queries_completed, snap.queries_lost), (56, 55, 1));
    }

    #[test]
    fn a_stream_window_carries_the_queries_its_connections_hold() {
        let st = StatsCollector::new();
        st.inc_sent_n(100);
        for _ in 0..100 { st.inc_in_flight(); }
        st.record_rcodes(94, 0, 0, 0, 0);
        st.dec_in_flight(94);
        // A connection died with 3 of the remaining 6 on it: errors, not timeouts - which is
        // why this count cannot be derived from the counters the way a UDP loop derives it.
        st.errors.fetch_add(3, Ordering::Relaxed);
        st.dec_in_flight(3);
        st.reset_window(WindowCarry::Counted); // 3 still in flight
        st.inc_sent_n(50);
        st.record_rcodes(52, 0, 0, 0, 0); // 2 of the 3, and the 50 new ones
        st.dec_in_flight(3);
        let snap = st.snapshot(1.0);
        assert_eq!((snap.queries_sent, snap.queries_completed, snap.queries_lost), (53, 52, 1));
    }

    #[test]
    fn an_open_loop_window_starts_from_zero() {
        let st = StatsCollector::new();
        st.inc_sent_n(100);
        st.record_rcodes(40, 0, 0, 0, 0);
        st.reset_window(WindowCarry::None);
        assert_eq!(st.snapshot(1.0).queries_sent, 0);
    }

    #[test]
    fn a_ramp_reports_the_latencies_of_its_measured_steps_not_an_empty_histogram() {
        let st = StatsCollector::new();
        st.histogram.lock().record(900).unwrap();          // warm-up sample
        assert_eq!(st.ramp_step_latency(false).3, 1);
        for v in [100u64, 200, 300] { st.histogram.lock().record(v).unwrap(); }
        assert_eq!(st.ramp_step_latency(true).3, 3);       // measured step, then cleared
        let snap = st.snapshot(1.0);
        assert_eq!((snap.min_us, snap.max_us), (100, 300));
    }

    #[test]
    fn the_latency_extremes_of_a_window_do_not_include_the_warm_up() {
        let st = StatsCollector::new();
        st.histogram.lock().record(5).unwrap();
        st.histogram.lock().record(90_000).unwrap();
        st.reset_window(WindowCarry::None);
        st.histogram.lock().record(300).unwrap();
        let snap = st.snapshot(1.0);
        assert_eq!((snap.min_us, snap.max_us), (300, 300));
    }
}
