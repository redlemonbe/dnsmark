// AF_XDP datapath of dnsmark.
//
// One worker thread per NIC queue, pinned to a NIC-local physical core, owns that queue's
// AF_XDP socket: it writes the query frames straight into the UMEM, submits them on the TX
// ring, and reads the replies from the RX ring.
//
// The XDP eBPF program intercepts UDP packets with src_port=53 (DNS responses) at the NIC
// driver level and redirects them into the AF_XDP ring, bypassing the kernel network stack.

use std::net::IpAddr;
use std::sync::{
    atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    OnceLock, Arc,
};
use std::time::{Duration, Instant};

use parking_lot::Mutex;

use crate::dns::parse_response;
use crate::query::WireQueryPool;
use crate::stats::StatsCollector;

use super::frame::{self, FrameHeader};
use super::loader::XdpHandle;
use super::socket::{
    XskSocket, create_xsk_socket, get_rx_queue_count, iface_index,
    iface_for_server, default_interface,
    is_virtual_interface, parent_interface,
};
use super::umem::{XdpDesc, FRAME_SIZE, SockaddrXdp, mbind_to_node};
use super::socket::AF_XDP;

// Ethernet/IP/UDP header sizes (IPv4 with IHL=5 only; packets with options
// are XDP_PASS'd by the eBPF program and never reach this path).
const ETH_HDR:  usize = 14;
const IPV4_HDR: usize = 20;
const IPV6_HDR: usize = 40;
const UDP_HDR:  usize = 8;

const ETH_P_IP:   u16 = 0x0800;
const ETH_P_IPV6: u16 = 0x86DD;
const PROTO_UDP:   u8 = 17;

// ── Lock-free in-flight table ──────────────────────────────────────────────
//
// Indexed directly by the 16-bit DNS transaction id (65536 slots). Replaces the
// shared `Mutex<HashMap>` whose lock was hammered by every worker on every
// packet (the contention that collapsed throughput). Each slot is an AtomicU64
// holding the send time in ns since `base` (0 = free). Senders store, the
// receiver swaps-to-0 and computes the RTT — fully lock-free, no per-packet lock.
/// Low 48 bits of a sample slot: nanoseconds since `base` (78 hours); the rest is the port.
const SAMPLE_TIME: u64 = (1 << 48) - 1;
/// How long an open-loop latency sample waits for its reply: the longest RTT a ramp records
/// (the kernel flood path has the same 200 ms horizon).
const SAMPLE_HORIZON_NS: u64 = 200_000_000;

pub struct InFlight {
    base:  Instant,
    slots: Box<[AtomicU64]>, // len = 65536
}

impl InFlight {
    pub fn new() -> Self {
        let slots = (0..65536).map(|_| AtomicU64::new(0)).collect::<Vec<_>>().into_boxed_slice();
        InFlight { base: Instant::now(), slots }
    }
    /// Record `id` as sent now. Returns true when the slot still held an unanswered query:
    /// the id space wrapped onto it before its reply or its timeout. That query is gone from
    /// the table, so the caller must account for it (a loss, and one in-flight slot freed) —
    /// otherwise the closed-loop gate shrinks by one for every loss until TX stalls.
    #[inline]
    pub fn insert(&self, id: u16) -> bool {
        let t = (self.base.elapsed().as_nanos() as u64).max(1); // never 0 when occupied
        self.slots[id as usize].swap(t, Ordering::Relaxed) != 0
    }
    /// Latency sample of an open-loop run: `id` was sent now, from source port `sport`.
    /// A worker reuses an id every `65536 / workers` queries - every 4 ms at 1 M q/s - so
    /// the id alone does not say which query a reply answers: a reply slower than that
    /// period was timed against a later query (its RTT came out as RTT modulo the period,
    /// right where a ramp needs to see latency rise). The slot therefore also holds the
    /// source port: a reply is timed against the query it answers, or not at all.
    #[inline]
    pub fn insert_sample(&self, id: u16, sport: u16) {
        let slot = &self.slots[id as usize];
        let t = (self.base.elapsed().as_nanos() as u64 & SAMPLE_TIME).max(1);
        // A sample still waiting for its reply is kept, up to SAMPLE_HORIZON: replacing it
        // would drop every reply slower than the id-reuse period from the histogram, and
        // those are the ones a saturation ramp is looking for. Past the horizon the query is
        // taken for lost and the slot is reused.
        let held = slot.load(Ordering::Relaxed);
        if held != 0 && t.saturating_sub(held & SAMPLE_TIME) < SAMPLE_HORIZON_NS { return; }
        slot.store(t | (sport as u64) << 48, Ordering::Relaxed);
    }
    /// The RTT in microseconds of the sample `id` sent from `sport`, if that is the one the
    /// slot holds.
    #[inline]
    pub fn take_sample(&self, id: u16, sport: u16) -> Option<u64> {
        let slot = &self.slots[id as usize];
        let v = slot.load(Ordering::Relaxed);
        if v == 0 || (v >> 48) as u16 != sport { return None; }
        slot.compare_exchange(v, 0, Ordering::Relaxed, Ordering::Relaxed).ok()?;
        let now = self.base.elapsed().as_nanos() as u64 & SAMPLE_TIME;
        Some(now.saturating_sub(v & SAMPLE_TIME) / 1000)
    }
    /// Mark `id` received; returns RTT in microseconds if it was outstanding.
    #[inline]
    pub fn take(&self, id: u16) -> Option<u64> {
        let prev = self.slots[id as usize].swap(0, Ordering::Relaxed);
        if prev == 0 { return None; }
        let now = self.base.elapsed().as_nanos() as u64;
        Some(now.saturating_sub(prev) / 1000)
    }
    /// Expire slots older than `timeout`; returns the count of expired (timed-out) slots.
    /// A timed-out query is a loss, not a completion: callers count it via `inc_timeout()`
    /// and never record it into the latency histogram (the histogram holds real response
    /// latencies only). No caller needs the per-slot age, so none is computed or returned.
    pub fn sweep_expired(&self, timeout: Duration) -> usize {
        let now = self.base.elapsed().as_nanos() as u64;
        let to  = timeout.as_nanos() as u64;
        let mut n = 0usize;
        for s in self.slots.iter() {
            let v = s.load(Ordering::Relaxed);
            if v != 0 && now.saturating_sub(v) > to
                && s.compare_exchange(v, 0, Ordering::Relaxed, Ordering::Relaxed).is_ok()
            {
                n += 1;
            }
        }
        n
    }
    /// Drain ALL non-zero slots (end-of-run); returns the count. Queries still in flight
    /// at end-of-run are losses (no response arrived), counted via `inc_timeout()`.
    pub fn drain_all(&self) -> usize {
        let mut n = 0usize;
        for s in self.slots.iter() {
            if s.swap(0, Ordering::Relaxed) != 0 {
                n += 1;
            }
        }
        n
    }
}

// Per-NUMA-node core cursors (#15-P2 multi-NIC fix). Each NIC pins to ITS OWN node's
// local cores starting at 0, so dual fibre on two nodes (X710@node1 + X520@node0) uses
// each node's local cores INDEPENDENTLY — the old single global cursor pushed the 2nd
// NIC's workers onto the remote node (QPI-bound), capping combined egress well below the
// 2×10G line rate. NICs on the SAME node share that node's cursor (no oversubscription).
const MAX_NUMA_NODES: usize = 8;
#[allow(clippy::declare_interior_mutable_const)]
static NODE_CORE_IDX: [std::sync::atomic::AtomicUsize; MAX_NUMA_NODES] = {
    const Z: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    [Z; MAX_NUMA_NODES]
};

/// Config the engine hands to the unified workers (set before start_xdp_receive_path).
pub struct UnifiedCfg {
    pub wire_pool:       Arc<WireQueryPool>,
    pub qps_per_worker:  Arc<AtomicU64>,
    pub max_outstanding: usize,
    /// NIC of every AF_XDP stack of this run (multi-NIC, --compare), this one included.
    pub run_ifaces:      Vec<String>,
    pub ramp:            bool,  // ramp mode → sample RTTs in firehose for the p50 SLO gate
    /// `-q`: the start-up notes of the datapath are not printed.
    pub quiet:           bool,
    /// `--verify`: checks every reply's question section against the names this run
    /// sent. `None` leaves the RX path exactly as it was.
    pub verifier:        Option<Arc<crate::verify::ReplyVerifier>>,
}
// Per-interface unified configs. Multi-NIC runs one engine::run per NIC, each with its
// OWN qps_per_worker (its own ramp controller); a single global config made both NICs'
// workers read the FIRST NIC's qps, so the two ramp controllers fought (dual-NIC --ramp
// declared saturation at ~1.25M). Keyed by iface so each stack uses its own pacing.
static UNIFIED_CFGS: OnceLock<Mutex<std::collections::HashMap<String, Arc<UnifiedCfg>>>> =
    OnceLock::new();

/// Called by the engine (per NIC) before `start_xdp_receive_path`: what the workers of
/// `iface` (RX+TX, one thread per queue/core) send and at which rate.
pub fn set_unified_cfg(iface: String, cfg: UnifiedCfg) {
    UNIFIED_CFGS.get_or_init(|| Mutex::new(std::collections::HashMap::new()))
        .lock().insert(iface, Arc::new(cfg));
}

/// Look up the unified config for `iface`. Falls back to the sole entry when there is
/// exactly one (single-NIC, or a virtual→parent iface rename) so existing behaviour holds.
fn unified_cfg_for(iface: &str) -> Option<Arc<UnifiedCfg>> {
    let m = UNIFIED_CFGS.get()?.lock();
    if let Some(c) = m.get(iface) { return Some(c.clone()); }
    if m.len() == 1 { return m.values().next().cloned(); }
    None
}

/// Sums the verify counts of every interface of this run. Each NIC has its own pool,
/// its own nonce and therefore its own verifier; a run with `--verify` off returns
/// zeroes.
pub fn verify_counts_all() -> crate::verify::VerifyCounts {
    let mut total = crate::verify::VerifyCounts::default();
    let Some(m) = UNIFIED_CFGS.get() else { return total };
    for cfg in m.lock().values() {
        if let Some(v) = cfg.verifier.as_ref() {
            let c = v.counts();
            total.checked += c.checked;
            total.foreign_nonce += c.foreign_nonce;
            total.duplicate += c.duplicate;
            total.out_of_range += c.out_of_range;
            total.unparsable += c.unparsable;
        }
    }
    total
}

const TX_BATCH: usize = 64;

/// One worker per NIC queue, pinned to one NIC-local physical core, owning the
/// entire AF_XDP socket: it generates+TXes queries, reclaims TX completions, drains
/// RX responses and records stats — all in a single loop, no shared per-packet state,
/// no Mutex on the rings, no second thread stealing the physical core via HT.
#[allow(clippy::too_many_arguments)]
fn xdp_unified_worker(
    mut sock:         XskSocket,
    hdr:              FrameHeader,
    sa:               SockaddrXdp,
    wire_pool:        Arc<WireQueryPool>,
    stats:            Arc<StatsCollector>,
    shutdown:         Arc<AtomicBool>,
    qps_per_worker:   Arc<AtomicU64>,
    rate_shares:      usize,
    worker_id:        usize,
    num_workers:      usize,
    max_outstanding:  usize,
    timeout_dur:      Duration,
    in_flight:        Arc<InFlight>,
    global_in_flight: Arc<AtomicUsize>,
    firehose:         bool,
    track_latency:    bool,
    verifier:         Option<Arc<crate::verify::ReplyVerifier>>,
) {
    // 1/64 of ids are latency-sampled in ramp/firehose (enough for percentiles, cheap).
    const LAT_SAMPLE_MASK: u16 = 0x3F;
    let area = sock.umem.ptr_at(0);
    let fd   = sock.fd;
    let nw      = num_workers.max(1);
    let id_span = (65536usize / nw).max(1);
    let id_base = ((worker_id % nw) * id_span) as u16;
    // SHARED in-flight table (#15-P1 fix): every worker inserts its own (globally unique,
    // disjoint-range) ids and ANY worker can match ANY reply that RSS scattered onto its
    // queue. The table is a 65536-slot lock-free atomic array, so cross-queue matching is a
    // single atomic swap per reply (no mutex). This is what makes round-trip == the server's
    // real reply rate once the RETA spreads RX across all worker queues. `global_in_flight`
    // (shared atomic) carries the max_outstanding backpressure; in firehose (max_outstanding
    // == 0) it is never touched, so the TX hot path keeps zero shared per-packet state.
    let mut id_ctr:   usize = 0;
    let mut tmpl_idx: usize = wire_pool.new_cursor(worker_id);
    const FLUSH_N: usize = 1024;
    // "sent" = descriptors submitted to the TX ring, flushed to the collector in batches.
    let mut sub_acc: usize = 0;
    // stall detection (egress vs submitted)
    let mut stall_sub:    usize = 0;
    let mut stall_egr:    usize = 0;
    let mut stall_warned: bool  = false;
    let mut stall_window  = std::time::Instant::now();

    // Cycle the UDP source port over a wide range so that the SERVER's RSS spreads the queries
    // over all its RX queues (a fixed port per worker gave as many flows as workers, and the
    // receiver collapsed onto a few queues). A reply is matched by DNS id in the shared
    // in-flight table, so it may come back on any of our queues.
    const SPORT_BASE: u16 = 10000;
    // A prime, so that the pair (DNS id, source port) of a worker - both advance by one per
    // query - only repeats after id_span x 2039 queries: the latency sample below is keyed on
    // that pair.
    const SPORT_SPREAD: usize = 2039;
    let mut sport_ctr: usize = worker_id.wrapping_mul(257);

    let mut descs:    Vec<XdpDesc> = Vec::with_capacity(TX_BATCH);
    let mut ids_to_register: Vec<u16> = Vec::with_capacity(TX_BATCH);
    let mut sports_to_register: Vec<u16> = Vec::with_capacity(TX_BATCH);
    let mut rx_addrs: Vec<u64>     = Vec::with_capacity(2048);
    let mut last_timeout = Instant::now();

    // Firehose RX: count responses by rcode locally (NO in_flight match, NO shared
    // per-packet state) and flush in batches. This is the #15-P1 throughput path —
    // each worker drains its own RSS-assigned RX queue and the per-queue counts sum
    // to the server's real reply rate, while the TX hot path stays contention-free.
    // (Latency is not measured in firehose — open-loop; use closed-loop for p50.)
    let mut rc_no=0u64; let mut rc_nx=0u64; let mut rc_sf=0u64; let mut rc_rf=0u64; let mut rc_ot=0u64;
    let mut rc_acc: usize = 0;
    const RC_FLUSH: usize = 4096;

    // qps pacing as a token bucket (0 = unlimited flood). Tokens accrue at the
    // target rate independently of how fast this loop spins, so the send rate is
    // exact even though the worker also drains RX every iteration (a fixed
    // "1 packet when due" cadence collapsed to the loop's iteration rate).
    let mut tokens: f64 = 0.0;
    let mut last_refill = Instant::now();
    // Closed loop, run over: stop sending, keep receiving until what is in flight has come
    // back or the grace period ends - as the kernel transport does. Breaking at once counted
    // every query still in flight as a timeout.
    let mut drain_until: Option<Instant> = None;
    // Iterations in a row with nothing submitted and nothing completed (see the kick below).
    let mut idle_spins: u32 = 0;

    loop {
        let mut draining = false;
        if shutdown.load(Ordering::Relaxed) {
            if firehose { break; }
            let now = Instant::now();
            let until = *drain_until.get_or_insert(now + timeout_dur.min(Duration::from_secs(1)));
            if now >= until || global_in_flight.load(Ordering::Relaxed) == 0 { break; }
            draining = true;
        }

        // 1) Reclaim TX completions → recycle frames; count EGRESS (DMA done).
        let done = sock.umem.comp.dequeue_all();
        let done_now = done.len();
        if done_now > 0 {
            sock.tx_pool.extend_from_slice(&done);
            stall_egr += done_now;
        }
        // stall detection: every 2 s, warn if egress << submitted
        if stall_window.elapsed().as_secs() >= 2 {
            if !stall_warned && stall_sub >= 1024 && stall_egr < stall_sub / 5 {
                let pct = stall_egr * 100 / stall_sub.max(1);
                eprintln!(
                    "\x1b[33m[dnsmark] WARN: XDP TX stalling — {} submitted, \
                    {} egressed ({}% not transmitted). \
                    Reload the NIC driver: it does not recover by itself.\x1b[0m",
                    stall_sub, stall_egr, pct
                );
                stall_warned = true;
            }
            if worker_id == 0 {
                if let Some(st) = super::socket::read_xsk_statistics(fd) {
                    tracing::debug!(
                        "XSK q0: tx_invalid_descs={} tx_ring_empty={} \
                         rx_dropped={} rx_invalid={} rx_fill_empty={} rx_ring_full={} \
                         | submitted_2s={} completed_2s={}",
                        st.tx_invalid_descs, st.tx_ring_empty_descs,
                        st.rx_dropped, st.rx_invalid_descs,
                        st.rx_fill_ring_empty_descs, st.rx_ring_full,
                        stall_sub, stall_egr,
                    );
                }
            }
            stall_sub = 0; stall_egr = 0;
            stall_window = std::time::Instant::now();
        }

        // 2) Decide how many to TX this iteration (rate / backpressure gate).
        let qps = qps_per_worker.load(Ordering::Relaxed);
        let mut headroom = if qps > 0 {
            let now = Instant::now();
            tokens = (tokens + now.duration_since(last_refill).as_secs_f64() * qps as f64 / rate_shares as f64)
                .min(TX_BATCH as f64);
            last_refill = now;
            // Spent below, by what was actually submitted: a pass that could send nothing
            // (window full, TX ring full, no free frame) used to lose its tokens, and -Q
            // undershot without a trace.
            tokens.floor() as usize
        } else {
            TX_BATCH
        };
        if draining { headroom = 0; }
        // The window is shared by every worker: reserve this batch's share of it atomically.
        // Reading the counter, sending, then adding let 16 workers each see the same room and
        // each fill it (up to 1,024 in flight for a window of 100).
        let mut reserved = 0usize;
        if max_outstanding > 0 && headroom > 0 {
            let mut cur = global_in_flight.load(Ordering::Relaxed);
            loop {
                let room = max_outstanding.saturating_sub(cur).min(headroom);
                if room == 0 { break; }
                match global_in_flight.compare_exchange_weak(cur, cur + room, Ordering::Relaxed, Ordering::Relaxed) {
                    Ok(_) => { reserved = room; break; }
                    Err(seen) => cur = seen,
                }
            }
            headroom = reserved;
        }
        let mut submitted = 0usize;

        // 3) TX a batch straight into UMEM (one SIMD copy, one produce_tx, one kick).
        if headroom > 0 {
            descs.clear();
            ids_to_register.clear();
            sports_to_register.clear();
            let take = headroom.min(sock.tx_pool.len());
            for _ in 0..take {
                if let Some(addr) = sock.tx_pool.pop() {
                    let id = id_base.wrapping_add((id_ctr % id_span) as u16); id_ctr += 1;
                    // SAFETY: addr is a frame offset from this worker's own pool; the
                    //         UMEM slice is mapped and owned solely by this thread.
                    let buf = unsafe {
                        std::slice::from_raw_parts_mut(area.add(addr as usize), FRAME_SIZE as usize)
                    };
                    let dns_len = wire_pool.write_with_index(tmpl_idx, id, &mut buf[hdr.outer()..]);
                    tmpl_idx += 1;
                    let total = hdr.write_header(buf, dns_len);
                    let sport = SPORT_BASE + (sport_ctr % SPORT_SPREAD) as u16;
                    sport_ctr = sport_ctr.wrapping_add(1);
                    hdr.set_src_port(buf, sport);
                    descs.push(XdpDesc { addr, len: total as u32, options: 0 });
                    ids_to_register.push(id);
                    sports_to_register.push(sport);
                }
            }
            if !descs.is_empty() {
                let enq = sock.tx.produce_tx(&descs);
                submitted = enq;
                if enq < descs.len() {
                    for d in &descs[enq..] { sock.tx_pool.push(d.addr); }
                }
                if enq > 0 {
                    // Always kick: no RX-driven NAPI on a generator (see xdp_tx_batch_inline).
                    unsafe {
                        libc::sendto(
                            fd, std::ptr::null(), 0, libc::MSG_DONTWAIT,
                            &sa as *const SockaddrXdp as *const libc::sockaddr,
                            std::mem::size_of::<SockaddrXdp>() as libc::socklen_t,
                        );
                    }
                    // global_in_flight gates max_outstanding: it MUST be accurate, so
                    // increment per batch (not sharded). It is skipped entirely in flood
                    // mode (max_outstanding==0). stats.sent stays sharded (no gate role).
                    // Timestamp AFTER the kick: comparable to dnsperf which timestamps
                    // at sendmsg(), not at buffer preparation.
                    // Closed-loop: register ALL ids for matching/RTT + backpressure.
                    // Ramp (firehose + track_latency): register a 1/64 SAMPLE so the ramp's
                    // p50 SLO gate has RTTs without the cross-core cost of matching every
                    // packet (throughput is still counted per-queue on RX). Pure flood
                    // (firehose, no ramp): register nothing — responses are counted, not matched.
                    if !firehose {
                        let mut evicted = 0usize;
                        for &id in ids_to_register.iter().take(enq) {
                            if in_flight.insert(id) { evicted += 1; }
                        }
                        if evicted > 0 && max_outstanding > 0 {
                            // Ids reused while still pending: those queries are lost.
                            crate::transport::atomic_saturating_sub(&global_in_flight, evicted);
                            for _ in 0..evicted { stats.inc_timeout(); }
                        }
                        if max_outstanding > 0 {
                            stats.record_inflight(global_in_flight.load(Ordering::Relaxed));
                        }
                    } else if track_latency {
                        for (&id, &sport) in ids_to_register.iter().zip(&sports_to_register).take(enq) {
                            if id & LAT_SAMPLE_MASK == 0 { in_flight.insert_sample(id, sport); }
                        }
                    }
                    stall_sub       += enq;
                    sub_acc += enq;
                    // Closed loop: counted at once, like its replies - a batch of up to 1,023
                    // sends per worker flushed across the opening of the window showed up as
                    // that many queries lost. Open loop: in batches, the rate is the point.
                    if !firehose || sub_acc >= FLUSH_N { stats.inc_sent_n(sub_acc); sub_acc = 0; }
                    // backpressure gate only — NOT stats.sent
                }
            }
        }

        if qps > 0 { tokens -= submitted as f64; }
        // What was reserved in the window and not submitted goes back to it.
        if reserved > submitted {
            crate::transport::atomic_saturating_sub(&global_in_flight, reserved - submitted);
        }
        // Nothing submitted and nothing completed for a while, with descriptors still in the
        // TX ring: in copy mode the kernel only transmits inside sendto(), and the only kick
        // was the one that follows a successful submit - a ring left full by a refused kick
        // was never drained again.
        if submitted == 0 && done_now == 0 {
            idle_spins += 1;
            if idle_spins >= 4096 {
                idle_spins = 0;
                if sock.tx.pending() > 0 {
                    // SAFETY: zero-length sendto on this worker's own socket: the TX wake-up.
                    unsafe {
                        libc::sendto(
                            fd, std::ptr::null(), 0, libc::MSG_DONTWAIT,
                            &sa as *const SockaddrXdp as *const libc::sockaddr,
                            std::mem::size_of::<SockaddrXdp>() as libc::socklen_t,
                        );
                    }
                }
            }
        } else {
            idle_spins = 0;
        }

        // 4) Drain RX responses → count (firehose) or match (closed-loop) → refill fill ring.
        let rxds = sock.rx.consume_rx();
        if !rxds.is_empty() {
            rx_addrs.clear();
            let mut completed = 0usize;
            for desc in &rxds {
                let frame = unsafe { sock.umem.frame(desc.addr, desc.len as usize) };
                if let Some((id, rcode, dport, dns_off)) = parse_dns_from_frame(frame) {
                    // `--verify` only: one decode and one bit per reply, so the default
                    // path is byte for byte what it was.
                    if let Some(v) = verifier.as_ref() {
                        v.observe(&frame[dns_off..]);
                    }
                    if firehose {
                        // Count by rcode, no match: this queue's share of the server's replies.
                        match rcode { 0 => rc_no+=1, 3 => rc_nx+=1, 2 => rc_sf+=1, 5 => rc_rf+=1, _ => rc_ot+=1 }
                        rc_acc += 1;
                        // Ramp: record the 1/64-sampled RTTs so the p50 SLO gate has data.
                        if track_latency && id & LAT_SAMPLE_MASK == 0 {
                            if let Some(rtt_us) = in_flight.take_sample(id, dport) { stats.record_latency_us(rtt_us); }
                        }
                    } else if let Some(rtt_us) = in_flight.take(id) {
                        stats.record_response(rcode, rtt_us); completed += 1;
                    }
                }
                rx_addrs.push(desc.addr);
            }
            sock.umem.fill.enqueue_batch(&rx_addrs);
            if firehose {
                if rc_acc >= RC_FLUSH {
                    stats.record_rcodes(rc_no, rc_nx, rc_sf, rc_rf, rc_ot);
                    rc_no=0; rc_nx=0; rc_sf=0; rc_rf=0; rc_ot=0; rc_acc=0;
                }
            } else if completed > 0 && max_outstanding > 0 {
                crate::transport::atomic_saturating_sub(&global_in_flight, completed);
            }
        } else if sock.umem.fill.needs_wakeup() {
            unsafe {
                libc::recvfrom(fd, std::ptr::null_mut(), 0, libc::MSG_DONTWAIT,
                    std::ptr::null_mut(), std::ptr::null_mut());
            }
        }

        // 5) Expire timed-out queries every 10 ms.
        // A timed-out query is a loss (no response arrived within the timeout): count
        // it, but do not record it as a completion or a latency sample. The histogram
        // holds real response latencies only — slow responses still count (default
        // timeout is 3 s), genuine timeouts do not pollute the latency distribution.
        // Shared table: only worker 0 sweeps it (one scan, no double-counting across workers).
        // Closed loop only: an open loop keeps no record of what it sent (a ramp keeps latency
        // samples, which are not a loss count: they used to be reported as timeouts). The
        // clock is read inside the branch: every other worker, and every firehose run, paid a
        // clock_gettime per loop pass for a value nothing read.
        let now = if worker_id == 0 && !firehose { Instant::now() } else { last_timeout };
        if worker_id == 0 && !firehose && now.duration_since(last_timeout) >= Duration::from_millis(10) {
            let expired = in_flight.sweep_expired(timeout_dur);
            if expired > 0 {
                for _ in 0..expired {
                    stats.inc_timeout();
                }
                if max_outstanding > 0 {
                    crate::transport::atomic_saturating_sub(&global_in_flight, expired);
                }
            }
            last_timeout = now;
        }
    }
    // End-of-run: queries still in flight never got a response → losses.
    // Only worker 0 drains the SHARED table (others would find it already empty).
    if worker_id == 0 && !firehose {
        let remaining = in_flight.drain_all();
        for _ in 0..remaining {
            stats.inc_timeout();
        }
    }
    // Every worker flushes its OWN remaining sent + response accumulators.
    if sub_acc > 0 { stats.inc_sent_n(sub_acc); }
    if rc_acc > 0 { stats.record_rcodes(rc_no, rc_nx, rc_sf, rc_rf, rc_ot); }
}

// ── Frame parser ──────────────────────────────────────────────────────────

/// Parse a raw Ethernet frame and return the DNS response ID + rcode,
/// or None if the frame is not a valid DNS response.
/// Cores one AF_XDP stack may use: those of the NIC's node among `allowed` (which is already
/// inside the process affinity mask), and, when the mask holds none of them, the mask's own
/// cores - with `true` to say so. Never a core outside the mask (#27).
pub(crate) fn xdp_core_pool(
    allowed: &[usize],
    nic_node: Option<usize>,
    node_of: impl Fn(usize) -> Option<usize>,
) -> (Vec<usize>, bool) {
    if nic_node.is_none() { return (allowed.to_vec(), false); }
    let local: Vec<usize> = allowed.iter().copied().filter(|&c| node_of(c) == nic_node).collect();
    if local.is_empty() { (allowed.to_vec(), !allowed.is_empty()) } else { (local, false) }
}

#[cfg(test)]
mod core_pool_tests {
    use super::xdp_core_pool;

    /// Cores 0-7 on node 0, 8-15 on node 1.
    fn node_of(cpu: usize) -> Option<usize> { Some(cpu / 8) }

    #[test]
    fn the_nics_own_node_is_preferred_and_the_mask_is_never_left() {
        let mask: Vec<usize> = (4..12).collect(); // half of each node
        assert_eq!(xdp_core_pool(&mask, Some(1), node_of), (vec![8, 9, 10, 11], false));
        assert_eq!(xdp_core_pool(&mask, Some(0), node_of), (vec![4, 5, 6, 7], false));
    }

    #[test]
    fn a_mask_without_a_single_core_of_the_nics_node_says_so_rather_than_leaving_it() {
        let mask: Vec<usize> = (0..4).collect();
        assert_eq!(xdp_core_pool(&mask, Some(1), node_of), (vec![0, 1, 2, 3], true));
        // No NUMA information: every allowed core, and nothing to report.
        assert_eq!(xdp_core_pool(&mask, None, node_of), (vec![0, 1, 2, 3], false));
        assert_eq!(xdp_core_pool(&[], Some(1), node_of), (vec![], false));
    }
}

fn parse_dns_from_frame(frame: &[u8]) -> Option<(u16, u8, u16, usize)> {
    if frame.len() < ETH_HDR + 2 { return None; }

    // Skip a single 802.1Q VLAN tag if present (#188 / dnsmark#7). With
    // rx-vlan-offload off the response carries the tag; `l2` is the IP offset.
    let (l2, eth_type) = if u16::from_be_bytes([frame[12], frame[13]]) == 0x8100 {
        if frame.len() < ETH_HDR + 4 { return None; }
        (ETH_HDR + 4, u16::from_be_bytes([frame[16], frame[17]]))
    } else {
        (ETH_HDR, u16::from_be_bytes([frame[12], frame[13]]))
    };
    let ip_hdr_len = match eth_type {
        ETH_P_IP => {
            if frame.len() < l2 + IPV4_HDR { return None; }
            if frame[l2 + 9] != PROTO_UDP { return None; }
            let ihl = ((frame[l2] & 0xF) as usize) * 4;
            if ihl < IPV4_HDR { return None; }
            ihl
        }
        ETH_P_IPV6 => {
            if frame.len() < l2 + IPV6_HDR { return None; }
            if frame[l2 + 6] != PROTO_UDP { return None; }
            IPV6_HDR
        }
        _ => return None,
    };

    let dns_off = l2 + ip_hdr_len + UDP_HDR;
    if frame.len() < dns_off + 12 { return None; }

    // UDP destination port: the source port the query left with.
    let dport = u16::from_be_bytes([frame[l2 + ip_hdr_len + 2], frame[l2 + ip_hdr_len + 3]]);
    parse_response(&frame[dns_off..]).map(|r| (r.id, r.rcode, dport, dns_off))
}

// ── Public API ─────────────────────────────────────────────────────────────

/// Load the XDP program, create AF_XDP sockets (one per NIC queue),
/// spawn the XDP receiver thread, and return the XdpHandle (RAII).
///
/// If `iface` is a virtual interface (Proxmox bridge, vmbr*, veth, ipvlan,
/// macvlan), the function automatically retries on the physical parent. If no
/// parent is found, XDP is disabled and `Err` is returned so the caller can
/// fall back to the standard UDP receive path.
///
/// The receiver thread exits when `shutdown` is set to true.
/// The XdpHandle must stay alive for the duration of the test.
#[allow(clippy::too_many_arguments)]
pub fn start_xdp_receive_path(
    iface:            &str,
    server:           IpAddr,
    server_port:      u16,
    in_flight:        Arc<InFlight>,
    global_in_flight: Arc<AtomicUsize>,
    stats:            Arc<StatsCollector>,
    shutdown:         Arc<AtomicBool>,
    timeout_dur:      Duration,
) -> Result<XdpHandle, String> {
    if is_virtual_interface(iface) {
        match parent_interface(iface) {
            Some(ref parent) => {
                tracing::warn!(
                    virt = %iface, parent = %parent,
                    "XDP: '{}' is a virtual interface — retrying on parent '{}'",
                    iface, parent
                );
                return do_start_xdp_receive_path(
                    parent, server, server_port,
                    in_flight, global_in_flight, stats, shutdown, timeout_dur,
                );
            }
            None => {
                let msg = format!(
                    "XDP: '{}' is a virtual interface (Proxmox bridge / vmbr / veth) \
                     — AF_XDP cannot bind it. \
                     For native XDP use the physical NIC directly.",
                    iface
                );
                tracing::warn!("{msg}");
                return Err(msg);
            }
        }
    }
    do_start_xdp_receive_path(iface, server, server_port, in_flight, global_in_flight, stats, shutdown, timeout_dur)
}

/// Pin the calling thread to a specific logical CPU id.
fn pin_thread_to(cpu: usize) {
    unsafe {
        let mut set: libc::cpu_set_t = std::mem::zeroed();
        libc::CPU_ZERO(&mut set);
        libc::CPU_SET(cpu, &mut set);
        libc::sched_setaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &set);
    }
}

#[allow(clippy::too_many_arguments)]
fn do_start_xdp_receive_path(
    iface:            &str,
    server:           IpAddr,
    server_port:      u16,
    in_flight:        Arc<InFlight>,
    global_in_flight: Arc<AtomicUsize>,
    stats:            Arc<StatsCollector>,
    shutdown:         Arc<AtomicBool>,
    timeout_dur:      Duration,
) -> Result<XdpHandle, String> {
    // #188 / dnsmark#7: AF_XDP zero-copy is unsupported on a VLAN sub-interface (bind fails
    // with errno 95). When the target is reached through one, bind the datapath (program,
    // sockets, queues, NUMA) to the PHYSICAL parent and put the 802.1Q tag on the frames
    // ourselves; `addr_iface` (the routed sub-interface) still gives the source IP and MAC.
    let addr_iface: &str = iface;
    let vlan = frame::vlan_for(addr_iface);
    let phys_owned;
    let iface: &str = match (vlan, super::socket::parent_interface(iface)) {
        (Some(vid), Some(p)) => {
            phys_owned = p;
            tracing::info!("[XDP] VLAN {}: binding physical parent '{}' (addr iface '{}')", vid, phys_owned, addr_iface);
            &phys_owned
        }
        // Without BOTH the VID and the physical parent the datapath stays on the
        // sub-interface, and that is the 1.46 M q/s of #29: one rx queue in sysfs, so one
        // worker, zero-copy refused, generic XDP. It used to happen in silence.
        _ => {
            if frame::looks_like_vlan(addr_iface) {
                tracing::warn!(
                    "[XDP] {} looks like a VLAN sub-interface but {} - the datapath stays on \
                     it: expect one queue, one worker, and a copy-mode bind (see #29). Set \
                     DNSMARK_VLAN=<vid> if /proc/net/vlan is not readable here.",
                    addr_iface,
                    match (frame::vlan_for(addr_iface), super::socket::parent_interface(addr_iface)) {
                        (None, _) => "its VLAN id could not be read",
                        (_, None) => "its physical parent could not be resolved",
                        _ => "the parent switch did not happen",
                    });
            }
            iface
        }
    };

    let ifidx = iface_index(iface)
        .ok_or_else(|| format!("interface {iface} not found"))?;

    let mut handle = XdpHandle::load(iface)?;

    // Ethernet + IPv4 + UDP header of every query frame. Without it nothing can be sent through
    // AF_XDP: that is an error, not a reason to send through the kernel behind `--xdp`.
    let src_mac = frame::local_mac(addr_iface)
        .ok_or_else(|| format!("no MAC address on {addr_iface}"))?;
    // The source address comes from the routed interface, of the target's own family and, in
    // IPv6, of its scope: a link-local target answered from a global address goes nowhere.
    let (src_ip, dst_mac): (IpAddr, [u8; 6]) = match server {
        IpAddr::V4(dst) => (
            IpAddr::V4(frame::local_ipv4(addr_iface)
                .ok_or_else(|| format!("no IPv4 address on {addr_iface}"))?),
            frame::resolve_server_mac(dst).ok_or_else(|| format!(
                "could not resolve the MAC address of {dst} (no ARP reply). Check the link, \
                 or set it: ip neigh replace {dst} lladdr <mac> dev {addr_iface} nud \
                 permanent"))?,
        ),
        IpAddr::V6(dst) => (
            IpAddr::V6(frame::local_ipv6(addr_iface, dst).ok_or_else(|| format!(
                "no IPv6 address of {dst}'s scope on {addr_iface} (a link-local target needs \
                 a link-local source)"))?),
            frame::resolve_server_mac_v6(dst, addr_iface).ok_or_else(|| format!(
                "could not resolve the MAC address of {dst} (no neighbour entry). Check the \
                 link, or set it: ip -6 neigh replace {dst} lladdr <mac> dev {addr_iface} \
                 nud permanent"))?,
        ),
    };
    tracing::info!(
        "[XDP TX] frame header: src={} dst={} dport={} ({}; source port rewritten per frame)",
        src_ip, server, server_port,
        if server.is_ipv6() { "IPv6, UDP checksum computed per frame" } else { "IPv4" });
    let frame_hdr =
        FrameHeader::for_target(src_mac, dst_mac, src_ip, server, 12345, server_port, vlan)?;
    // Registered by the engine under the routed interface (the VLAN sub-interface, if any).
    let unified_cfg = unified_cfg_for(addr_iface).or_else(|| unified_cfg_for(iface))
        .ok_or_else(|| format!("no AF_XDP run configuration for {iface}"))?;

    // If set-up fails half-way, the workers already spawned are waiting for `go`: release them
    // through the shutdown flag instead of leaving them parked for the life of the process.
    struct AbortUnlessStarted<'a>(bool, &'a AtomicBool);
    impl Drop for AbortUnlessStarted<'_> {
        fn drop(&mut self) {
            if !self.0 { self.1.store(true, Ordering::Relaxed); }
        }
    }
    let mut started = AbortUnlessStarted(false, &shutdown);

    let hw_queue_count = get_rx_queue_count(iface);
    let mut n_unified: usize = 0;

    // One busy-poll RX+TX worker per NIC queue, each pinned to its own PHYSICAL core of the
    // NIC's NUMA node (never an SMT sibling: a worker saturates its core, a sibling worker
    // takes throughput away instead of adding it; never a remote node: every DMA and every
    // frame access would cross the interconnect). The number of workers is the number of
    // such cores, not the number of hardware queues: one XSK per queue on a card with more
    // queues than local cores put several workers on each core (measured: 40 workers on 10
    // cores, 265 k q/s against 1.3 M with 10). On a single-node host every core is local.
    // Inside the affinity mask dnsmark was started with: `taskset -c 48-63 dnsmark --xdp`
    // used to pin its workers to the NIC's node whatever the mask said (#27).
    let nic_node = crate::autodetect::numa_node_for_iface(iface);
    let allowed = crate::transport::allowed_cores_for_node(nic_node);
    let (mut core_pool, off_node) = xdp_core_pool(&allowed, nic_node, crate::autodetect::numa_node_for_cpu);
    if core_pool.is_empty() {
        // Nothing to pin to: an unreadable /sys topology, or a mask that holds no core this
        // code recognises. Run unpinned on every CPU rather than spawn no worker at all,
        // which ended the run with zero queries and not one message.
        if !unified_cfg.quiet {
            eprintln!(
                "[dnsmark] note: no usable core found for {iface} (affinity mask or /sys \
                 topology): the AF_XDP worker(s) run unpinned.");
        }
        let n = std::thread::available_parallelism().map(|v| v.get()).unwrap_or(1);
        core_pool = (0..n).collect();
    }
    if off_node && !unified_cfg.quiet {
        eprintln!(
            "[dnsmark] note: no core of {iface}'s NUMA node ({}) is inside the affinity mask this \
             run was started with: the {} core(s) left for its AF_XDP workers are on another \
             node, so every frame crosses the interconnect. Widen the mask, or pin to the \
             NIC's node.",
            nic_node.map(|n| n.to_string()).unwrap_or_else(|| "unknown".into()), core_pool.len());
    }
    // The stacks of one run whose NICs sit on this node share its cores: without the split the
    // first stack took them all and the others got no worker at all - a second target that
    // completed nothing (`--compare --xdp`, or two ports of one card in multi-NIC).
    let stacks_here = {
        let mut seen: Vec<&str> = Vec::new();
        for i in unified_cfg.run_ifaces.iter().map(|s| s.as_str()).chain(std::iter::once(iface)) {
            if !seen.contains(&i) && crate::autodetect::numa_node_for_iface(i) == nic_node { seen.push(i); }
        }
        seen.len().max(1)
    };
    let core_share = (core_pool.len() / stacks_here).max(1);
    let queue_count = (hw_queue_count as usize).min(core_share).max(1) as u32;
    tracing::info!("[XDP] {} HW queues, spawning {} worker(s) (NIC-local physical cores)", hw_queue_count, queue_count);
    // Each worker owns 65536 / workers DNS ids and the window is shared between the workers:
    // above that share, a worker that happens to hold most of the window reuses ids that are
    // still pending (each such reuse is detected and counted as a timeout).
    if unified_cfg.max_outstanding > 65_536 / queue_count as usize {
        eprintln!("[dnsmark] note: --max-outstanding {} with {queue_count} AF_XDP workers: each worker has {} DNS ids; a worker holding more than that in flight reuses pending ids, counted as timeouts.",
            unified_cfg.max_outstanding, 65_536 / queue_count as usize);
    }

    // RSS RX-steering — mode-dependent, this is the #15-P1 fix.
    //
    // Two regimes, because one RETA cannot serve both:
    //
    //  * Closed-loop / latency (max_outstanding > 0): the offered rate is bounded
    //    (≤ a few hundred k), so a SINGLE always-hot RX queue (q0) drains it with
    //    sub-ms p50 — and concentrating the few replies on one queue avoids the
    //    ~10 ms "thinly-spread, rarely-polled" artefact. → `equal 1`.
    //
    //  * Firehose / throughput (max_outstanding == 0): a unified worker spends almost
    //    all its cycles in the TX batch, so the q0 worker drains only ~350k resp/s
    //    while ~5–12M arrive on q0 — every fast server then reports ~3% round-trip
    //    (issue #15-P1, the 14× under-count). Spreading the RETA across ALL bound
    //    worker queues lets every worker drain its own ~1/N share in parallel, so the
    //    aggregate round-trip tracks the server's real reply rate. → `equal queue_count`.
    //
    // TX always spreads across all bound queues regardless. `ethtool -X` rewrites the
    // RETA only (safe around a live zero-copy bind).
    let firehose = unified_cfg.max_outstanding == 0;

    // Workers transmit only once every queue of this NIC is bound. Binding an XSK restarts the
    // NIC's rings, so a worker that started as soon as its own queue was up had its first
    // queries (and their replies) dropped while the remaining queues were being bound.
    let go = Arc::new(AtomicBool::new(false));
    // How many workers were actually started: they share the requested rate between them.
    let n_live = Arc::new(AtomicUsize::new(0));
    let node_idx = nic_node.unwrap_or(0).min(MAX_NUMA_NODES - 1);
    if nic_node.is_some_and(|n| n >= MAX_NUMA_NODES) && !unified_cfg.quiet {
        eprintln!(
            "[dnsmark] note: {iface} is on NUMA node {} and this build tracks {} nodes, so it \
             shares node {}'s core cursor: two NICs that far apart can be given the same \
             cores.",
            nic_node.unwrap_or(0), MAX_NUMA_NODES, MAX_NUMA_NODES - 1);
    }
    for q in 0..queue_count {
        // Per-node cursor: this NIC consumes its OWN node's local cores from 0. Two NICs
        // on different nodes never collide (disjoint core pools); two on the same node
        // share the cursor (no oversubscription). Stop once this node's cores are spent.
        let gi = NODE_CORE_IDX[node_idx].fetch_add(1, Ordering::Relaxed);
        if gi >= core_pool.len() { break; }
        let assigned_core = core_pool[gi];
        let sock = match unsafe { create_xsk_socket(ifidx, q, true) } {
            Ok(s) => { tracing::info!(queue = q, "AF_XDP bound ZERO-COPY"); s }
            Err(zc_err) => match unsafe { create_xsk_socket(ifidx, q, false) } {
                Ok(s) => { tracing::warn!(queue = q, %zc_err, "AF_XDP zero-copy FAILED — fell back to COPY mode (slow)"); s }
                Err(e) => return Err(format!("AF_XDP socket q={q}: {e}")),
            },
        };

        // Migrate this queue's UMEM to the NIC's local node (MAP_POPULATE faulted it
        // on the main thread, usually remote). Zero-copy DMA then stays NUMA-local.
        if let Some(node) = nic_node {
            mbind_to_node(sock.umem.area, sock.umem.area_len, node);
        }

        handle.register_socket(q, sock.fd)?;

        let ifl = in_flight.clone();
        let gif = global_in_flight.clone();
        let st  = stats.clone();
        let sd  = shutdown.clone();

        // One thread per queue owns the WHOLE socket and does RX+TX in one loop,
        // pinned to one NIC-local PHYSICAL core.
        // No thread split, no Mutex, no HT sibling stealing the core.
        {
            let cfg = unified_cfg.clone();
            let hdr = frame_hdr.clone();
            let sa = SockaddrXdp {
                sxdp_family:         AF_XDP as u16,
                sxdp_flags:          0,
                sxdp_ifindex:        ifidx,
                sxdp_queue_id:       q,
                sxdp_shared_umem_fd: 0,
            };
            let core = Some(assigned_core);
            let wp  = cfg.wire_pool.clone();
            let qps = cfg.qps_per_worker.clone();
            let mo  = cfg.max_outstanding;
            let qc  = queue_count as usize;
            n_unified += 1;
            let nl = Arc::clone(&n_live);
            let go = Arc::clone(&go);
            std::thread::Builder::new()
                .name(format!("xdp-worker-q{q}"))
                .spawn(move || {
                    let _live = LiveThread::enter();
                    while !go.load(Ordering::Acquire) && !sd.load(Ordering::Relaxed) {
                        std::thread::sleep(Duration::from_millis(1));
                    }
                    if let Some(c) = core { pin_thread_to(c); }
                    let firehose = mo == 0;
                    let track_latency = cfg.ramp;
                    xdp_unified_worker(sock, hdr, sa, wp, st, sd, qps, nl.load(Ordering::Acquire).max(1), q as usize, qc, mo, timeout_dur, ifl, gif, firehose, track_latency, cfg.verifier.clone());
                })
                .map_err(|e| format!("thread spawn: {e}"))?;
        }

    }

    // RSS is steered AFTER the workers are up, across the queues that actually have one.
    // Written from `queue_count` before the loop, it spread replies over queues the loop
    // then never bound (it stops when this node's cores are spent): those replies were
    // dropped by the NIC and read as server loss.
    let rss_queues = if firehose { (n_unified as u32).max(1) } else { 1 };
    if n_unified > 0 {
        match std::process::Command::new("ethtool")
            .args(["-X", iface, "equal", &rss_queues.to_string()])
            .output()
        {
            Ok(o) if o.status.success() => { handle.restore_rss_on_drop(iface); tracing::info!(
                iface = %iface, rss_queues,
                "[XDP] RSS RX steered across {} queue(s) ({} mode) for parallel draining",
                rss_queues, if firehose { "firehose/throughput" } else { "closed-loop/latency" }
            ) },
            Ok(o) => tracing::warn!(
                iface = %iface,
                "[XDP] ethtool -X equal {} failed: {} - XDP RX may miss RSS-spread responses",
                rss_queues, String::from_utf8_lossy(&o.stderr).trim()
            ),
            Err(e) => tracing::warn!(iface = %iface, "[XDP] ethtool -X spawn failed: {e}"),
        }
    }
    if n_unified < queue_count as usize && !unified_cfg.quiet {
        eprintln!(
            "[dnsmark] note: {} of {}'s {} queues got a worker (this NUMA node's cores are \
             spent). RSS was narrowed to match, so no reply lands on an undrained queue, but \
             the run uses less of the NIC than it could: widen the affinity mask.",
            n_unified, iface, queue_count);
    }
    if n_unified == 0 {
        return Err(format!("no core left for an AF_XDP worker on {iface}: the NIC-local cores are all taken by the other NIC(s) of this run"));
    }
    n_live.store(n_unified, Ordering::Release);
    go.store(true, Ordering::Release);


    started.0 = true;
    Ok(handle)
}

/// Find the outbound interface for a DNS server IP.
pub fn iface_for_benchmark(server: std::net::IpAddr) -> String {
    iface_for_server(server)
        .or_else(default_interface)
        .unwrap_or_else(|| "eth0".to_string())
}

/// Wait until the target answers plain kernel-UDP queries again after an AF_XDP run.
///
/// Closing the AF_XDP sockets and detaching the program restarts the NIC's queues, and the
/// kernel does part of it after the process has let go: for 0.1 s (closed loop) to 0.55 s
/// (flood) after dnsmark exited, kernel UDP queries to the target got no answer at all
/// (measured on an X710, 32 sockets probing every 10 ms). A command chained right behind - a
/// kernel-UDP run, dnsperf - lost its whole first window there, and a 3 s closed-loop run with
/// the default 3 s timeout then completed nothing. So dnsmark does not return before the link
/// answers: every probe socket answered on two rounds in a row, or `max` elapsed.
///
/// Returns false when it gave up. The probe queries are sent after the measurement window.
pub fn wait_until_link_answers(server: std::net::SocketAddr, query: &[u8], max: Duration) -> bool {
    const SOCKETS: usize = 16;
    const ROUND: Duration = Duration::from_millis(20);
    let socks: Vec<std::net::UdpSocket> = (0..SOCKETS).filter_map(|_| {
        let s = std::net::UdpSocket::bind(crate::transport::wildcard_for(&server)).ok()?;
        s.connect(server).ok()?;
        s.set_nonblocking(true).ok()?;
        Some(s)
    }).collect();
    if socks.is_empty() { return false; }
    let deadline = Instant::now() + max;
    let mut buf = [0u8; 2048];
    let mut full_rounds = 0;
    while Instant::now() < deadline {
        for s in &socks { let _ = s.send(query); }
        std::thread::sleep(ROUND);
        let answered = socks.iter().filter(|s| {
            let mut any = false;
            while s.recv(&mut buf).is_ok() { any = true; }
            any
        }).count();
        if answered == socks.len() {
            full_rounds += 1;
            if full_rounds == 2 { return true; }
        } else {
            full_rounds = 0;
        }
    }
    false
}

/// Datapath threads still running. They are detached, and they flush their last batch of
/// counters (up to 1,023 sent and 4,095 replies each) when they see the shutdown flag: the
/// final snapshot must wait for them or it under-reports.
static LIVE_THREADS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

struct LiveThread;
impl LiveThread {
    fn enter() -> Self { LIVE_THREADS.fetch_add(1, Ordering::SeqCst); LiveThread }
}
impl Drop for LiveThread {
    fn drop(&mut self) { LIVE_THREADS.fetch_sub(1, Ordering::SeqCst); }
}

/// Block until every AF_XDP datapath thread has returned, or `max` has elapsed.
/// Returns false on timeout.
pub fn wait_datapath_threads(max: Duration) -> bool {
    let end = Instant::now() + max;
    while LIVE_THREADS.load(Ordering::SeqCst) > 0 {
        if Instant::now() >= end { return false; }
        std::thread::sleep(Duration::from_millis(2));
    }
    true
}

#[cfg(test)]
mod in_flight_tests {
    use super::InFlight;

    #[test]
    fn reusing_an_id_that_is_still_pending_reports_the_eviction() {
        let t = InFlight::new();
        assert!(!t.insert(7), "a free slot evicts nothing");
        assert!(t.insert(7), "the unanswered query in slot 7 is reported");
        assert!(t.take(7).is_some());
        assert!(!t.insert(7), "an answered slot is free again");
    }
}

#[cfg(test)]
mod sample_tests {
    use super::InFlight;

    #[test]
    fn a_reply_is_timed_against_the_query_it_answers_or_not_at_all() {
        let t = InFlight::new();
        t.insert_sample(64, 10_500);
        // The id comes round again before the first reply is back: the pending sample stays.
        t.insert_sample(64, 10_741);
        assert_eq!(t.take_sample(64, 10_741), None, "the reply of the later query is not a sample");
        assert!(t.take_sample(64, 10_500).is_some(), "the slow reply is timed against its own query");
        assert_eq!(t.take_sample(64, 10_500), None, "once");
        // Free again: the next query with this id is sampled.
        t.insert_sample(64, 10_900);
        assert!(t.take_sample(64, 10_900).is_some());
    }
}
