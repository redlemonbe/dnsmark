use std::io;
use std::net::SocketAddr;
use std::os::unix::io::AsRawFd;
use std::sync::{
    atomic::{AtomicBool, AtomicU64, Ordering},
    Arc,
};
use std::time::{Duration, Instant};

use crate::query::{WireQueryPool, MAX_QUERY};
use crate::stats::{LocalStats, StatsCollector};

/// Maximum DNS-over-UDP packet size we accept.
const MAX_MSG_SIZE: usize = 512;
/// Timeout sweep interval.
const TIMEOUT_CHECK_INTERVAL: Duration = Duration::from_millis(10);
/// Once the run is over, how long a worker keeps collecting replies to queries already sent
/// (bounded by the query timeout). Without it every query in flight at the last instant was
/// reported as lost: `lost` was about clients x max-outstanding on every run, loss or not.
const DRAIN_GRACE: Duration = Duration::from_secs(1);

// ─── Shared (TX/RX-split) in-flight table ──────────────────────────────────────
//
// One AtomicU64 slot per 16-bit DNS id (65536 slots) → the id IS the index, so a
// lock-free store/swap needs no id tag and never collides. The TX thread stores the
// send timestamp; the RX thread swaps it out to compute the RTT. This lets TX flood at
// full sendmmsg speed on one core while a dedicated RX core drains responses promptly
// (accurate RTT + completion count) — fixing the ramp's ~440k self-cap (#14) and the RX
// under-count (#5), both of which came from draining RX in the TX thread.
struct SharedInFlight {
    slots: Box<[AtomicU64]>,
}

impl SharedInFlight {
    fn new() -> Self {
        Self { slots: (0..65536).map(|_| AtomicU64::new(0)).collect() }
    }
    /// Record the send time for `id`. `send_ns` is forced non-zero (0 = empty slot);
    /// the 1 ns floor is far below measurement resolution.
    #[inline]
    fn insert(&self, id: u16, send_ns: u64) {
        // Only into a free slot. Past ~327 k q/s per thread the 16-bit id space wraps inside
        // the 200 ms latency horizon; overwriting gave the older reply the newer send time,
        // i.e. an RTT that is too short, exactly at the rates a ramp is looking for. The
        // query that finds its slot taken is simply not sampled.
        let _ = self.slots[id as usize]
            .compare_exchange(0, send_ns.max(1), Ordering::Relaxed, Ordering::Relaxed);
    }
    /// Match a response `id` to its send time, returning the RTT (ns) or None if the slot
    /// was empty (already taken, or the id was reused before the response arrived).
    #[inline]
    fn take(&self, id: u16, recv_ns: u64) -> Option<u64> {
        let s = self.slots[id as usize].swap(0, Ordering::Relaxed);
        if s != 0 { Some(recv_ns.saturating_sub(s)) } else { None }
    }
    /// Free the entries older than `timeout_ns` (sent before `now_ns - timeout_ns`).
    ///
    /// It returns nothing on purpose: in an open loop a freed slot is a latency sample that
    /// never came back, not a loss (loss is `sent - completed`, from the rcode counts), and
    /// the one caller dropped the count. Counting them made a reply that arrived after the
    /// horizon both a timeout and a completion.
    fn sweep(&self, now_ns: u64, timeout_ns: u64) {
        for s in self.slots.iter() {
            let v = s.load(Ordering::Relaxed);
            if v != 0 && now_ns.saturating_sub(v) >= timeout_ns {
                let _ = s.compare_exchange(v, 0, Ordering::Relaxed, Ordering::Relaxed);
            }
        }
    }
}

// ─── Throughput worker (max_outstanding == 0 / flood mode) ───────────────────
//
// Active only when max_outstanding == 0 (open loop). One sendmmsg per 64 queries on the
// worker thread, a second thread draining replies with recvmmsg. No in-flight window and no
// per-query timestamp: latency is only sampled (per batch) under --ramp. Not the mode to
// measure latency with: that is the closed loop below.

const TX_BATCH: usize = 64;         // sendmmsg batch size
/// `UDP_SEGMENT` (linux/udp.h): the payload of one send is cut into datagrams of this size.
const UDP_SEGMENT: u64 = 103;

/// Sends a batch of prepared queries, handing each run of consecutive equal-length queries to
/// the kernel as ONE segmented send (UDP GSO) instead of one datagram each.
///
/// The datagrams on the wire are the same; what changes is that the run crosses the socket,
/// IP, queueing and driver layers once. Those layers are where a kernel-UDP run spends its
/// time (the worker CPUs are 91-95 % in the kernel, dnsmark's own code 1-4 %). Measured, X710,
/// 16 queues, median of 3: 4.48 -> 5.74 M q/s at 64 clients, 4.11 -> 5.38 M at 256.
///
/// Falls back for good, on this thread, to one datagram per query the first time the kernel
/// or the device refuses a segmented send.
struct SegmentedSend {
    on: bool,
    msgs: Vec<libc::mmsghdr>,
    /// One control message per run: cmsghdr { len, level, type } then the u16 segment size.
    ctl: Vec<[u64; 3]>,
    runs: [usize; TX_BATCH],
    /// Scratch for `runs_of`, kept here rather than built on the stack per send: it was a
    /// kilobyte zeroed for every batch.
    spans: [(usize, usize); TX_BATCH],
}

impl SegmentedSend {
    fn new(on: bool) -> Self {
        // SAFETY: mmsghdr is plain old data; all-zero is a valid (empty) value.
        let msgs = (0..TX_BATCH).map(|_| unsafe { std::mem::zeroed() }).collect();
        // cmsg_len = CMSG_LEN(2) = 18, cmsg_level = SOL_UDP, cmsg_type = UDP_SEGMENT.
        let ctl = vec![[18u64, libc::SOL_UDP as u64 | (UDP_SEGMENT << 32), 0]; TX_BATCH];
        Self { on, msgs, ctl, runs: [0; TX_BATCH], spans: [(0, 0); TX_BATCH] }
    }

    /// Runs of consecutive equal lengths in `lens`, as (start, count).
    fn runs_of(lens: impl Iterator<Item = usize>, out: &mut [(usize, usize)]) -> usize {
        let (mut k, mut prev) = (0usize, usize::MAX);
        for (i, l) in lens.enumerate() {
            if k > 0 && l == prev { out[k - 1].1 += 1; } else { out[k] = (i, 1); k += 1; }
            prev = l;
        }
        k
    }

    /// Send the first `want` queries (`iovecs[i]` is query i, `plain[i]` the one-datagram
    /// message for it). Returns how many queries the kernel took, or `sendmmsg`'s negative
    /// return with `errno` set.
    fn send(&mut self, fd: i32, iovecs: &mut [libc::iovec], plain: &mut [libc::mmsghdr], want: usize) -> isize {
        if self.on {
            let spans = &mut self.spans;
            let k = Self::runs_of(iovecs[..want].iter().map(|v| v.iov_len), spans);
            if k < want {
                for (j, &(start, n)) in spans[..k].iter().enumerate() {
                    let h = &mut self.msgs[j].msg_hdr;
                    // SAFETY: start + n <= want <= iovecs.len().
                    h.msg_iov = unsafe { iovecs.as_mut_ptr().add(start) };
                    h.msg_iovlen = n as _;
                    if n > 1 {
                        self.ctl[j][2] = iovecs[start].iov_len as u64; // u16 at CMSG_DATA, little endian
                        h.msg_control = self.ctl[j].as_mut_ptr() as *mut libc::c_void;
                        h.msg_controllen = std::mem::size_of::<[u64; 3]>() as _;
                    } else {
                        h.msg_control = std::ptr::null_mut();
                        h.msg_controllen = 0 as _;
                    }
                    self.runs[j] = n;
                }
                // SAFETY: the k messages point at live iovecs and control buffers owned by
                // the caller and by self for the duration of the call.
                let r = unsafe { libc::sendmmsg(fd, self.msgs.as_mut_ptr(), k as libc::c_uint, libc::MSG_DONTWAIT as _) };
                if r > 0 { return self.runs[..r as usize].iter().sum::<usize>() as isize; }
                if r == 0 { return 0; }
                // A refusal to segment (old kernel, no checksum offload on the device, a
                // run too large): this path does not segment, send plainly from now on. Any
                // other error (a full buffer, a pending ICMP error on the socket) is the
                // caller's to count, and says nothing about segmentation.
                let refused = matches!(io::Error::last_os_error().raw_os_error(),
                    Some(libc::EINVAL | libc::EIO | libc::EOPNOTSUPP | libc::ENOPROTOOPT | libc::EMSGSIZE));
                if !refused { return r as isize; }
                self.on = false;
            }
        }
        // SAFETY: `plain[..want]` each point at one live iovec.
        (unsafe { libc::sendmmsg(fd, plain.as_mut_ptr(), want as libc::c_uint, libc::MSG_DONTWAIT as _) }) as isize
    }
}

const FLUSH_STATS: usize = 16;      // flush local counters to Arc<StatsCollector> every N batches

#[allow(clippy::too_many_arguments)]
fn throughput_udp_tx(
    fds: &[i32],
    wire_pool: Arc<WireQueryPool>,
    stats: Arc<StatsCollector>,
    shutdown: Arc<AtomicBool>,
    qps_per_worker: Arc<AtomicU64>,
    clients_total: usize,
    gso: bool,
    track_latency: bool, // ramp: rate-pace to qps_per_worker + record send time. flood: false.
    in_flight: Arc<SharedInFlight>,
    base: Instant,
    verify_unique: bool,
) {
    let mut name_hashes: Vec<u64> = Vec::new(); // --verify-unique only
    // TX buffers (allocated once)
    let mut tx_flat: Vec<u8> = vec![0u8; TX_BATCH * MAX_QUERY];
    let mut tx_iovecs: Vec<libc::iovec> = (0..TX_BATCH)
        .map(|i| libc::iovec {
            iov_base: unsafe { tx_flat.as_mut_ptr().add(i * MAX_QUERY) as *mut libc::c_void },
            iov_len:  MAX_QUERY,
        })
        .collect();
    let mut tx_msgs: Vec<libc::mmsghdr> = tx_iovecs
        .iter_mut()
        .map(|iov| {
            let mut m: libc::mmsghdr = unsafe { std::mem::zeroed() };
            m.msg_hdr.msg_iov    = iov as *mut libc::iovec;
            m.msg_hdr.msg_iovlen = 1;
            m
        })
        .collect();

    let mut seg = SegmentedSend::new(gso);
    let mut local_sent: u64 = 0;
    let mut next_id:  u16   = rand::random();
    let mut tmpl_idx: usize = wire_pool.new_cursor(rand::random());
    let mut batch_ctr: usize = 0;
    let mut next_batch = Instant::now();
    let mut last_qps: u64 = 0;
    let mut batch_interval = Duration::ZERO;

    loop {
        if shutdown.load(Ordering::Relaxed) { break; }

        // Pacing (ramp): is a batch due now?
        // -Q applies in flood mode too (it used to be honoured only under --ramp).
        let due;
        {
            let qps = qps_per_worker.load(Ordering::Relaxed);
            if qps != last_qps {
                // `qps` is the rate of the whole run; this thread carries `fds.len()` of its
                // `clients_total` clients and sends TX_BATCH queries at a time.
                batch_interval = super::send_interval(qps, clients_total)
                    .mul_f64(TX_BATCH as f64 / fds.len().max(1) as f64);
                next_batch = Instant::now();
                last_qps = qps;
            }
            // qps==0 (burst phase) floods; qps>0 sends only when the next slot is due.
            due = qps == 0 || Instant::now() >= next_batch;
        }

        if due {
            let batch_start_id = next_id;
            for i in 0..TX_BATCH {
                let slot = &mut tx_flat[i * MAX_QUERY..(i + 1) * MAX_QUERY];
                let qlen = wire_pool.write_with_index(tmpl_idx, next_id, slot);
                tx_iovecs[i].iov_len  = qlen;
                // msg_iov / msg_iovlen are set once, where tx_msgs is built: `tx_iovecs`
                // never reallocates, and `SegmentedSend::send` writes only into its own
                // messages. Re-posting them here was two stores per query, per batch.
                tmpl_idx = tmpl_idx.wrapping_add(1);
                next_id  = next_id.wrapping_add(1);
            }

            // Timestamp just before the send syscall (per-batch granularity in ramp mode).
            let send_ns = if track_latency { base.elapsed().as_nanos() as u64 } else { 0 };
            // One batch per socket, round-robin: every client (source port) carries load.
            let fd = fds[batch_ctr % fds.len()];
            let sent = seg.send(fd, &mut tx_iovecs, &mut tx_msgs, TX_BATCH);
            // Ids and names of what the kernel did not take are not consumed (they used to
            // advance by a whole batch even on a partial send), and a refused batch is an
            // error unless the socket buffer was simply full.
            let unsent = TX_BATCH - sent.max(0) as usize;
            next_id = next_id.wrapping_sub(unsent as u16);
            tmpl_idx = tmpl_idx.wrapping_sub(unsent);
            if sent < 0 && io::Error::last_os_error().kind() != io::ErrorKind::WouldBlock {
                stats.inc_error();
            }
            if sent > 0 {
                local_sent += sent as u64;
                if verify_unique {
                    for i in 0..sent as usize {
                        let q = &tx_flat[i * MAX_QUERY + 12..i * MAX_QUERY + tx_iovecs[i].iov_len];
                        name_hashes.push(crate::stats::name_hash(q));
                    }
                }
                if track_latency {
                    // Register each sent id with this batch's send time; the RX thread
                    // matches the response and records the RTT.
                    let mut id = batch_start_id;
                    for _ in 0..sent as usize {
                        in_flight.insert(id, send_ns);
                        id = id.wrapping_add(1);
                    }
                }
            }

            batch_ctr += 1;
            if last_qps > 0 {
                next_batch += batch_interval;
                let now = Instant::now();
                if next_batch < now { next_batch = now; } // behind: no burst-catch-up
            }
        }

        if batch_ctr % FLUSH_STATS == 0 && local_sent > 0 {
            stats.inc_sent_n(local_sent as usize);
            local_sent = 0;
            stats.add_name_hashes(&mut name_hashes);
        }
    }
    if local_sent > 0 { stats.inc_sent_n(local_sent as usize); }
    stats.add_name_hashes(&mut name_hashes);
}

// ─── Throughput RX worker (dedicated drain thread, paired with the TX worker) ───
//
// Drains the socket continuously on its own core so responses are timestamped promptly
// (accurate RTT) and every response is counted (no under-count), regardless of how hard
// the TX thread floods. Blocks with a 200 ms recvmmsg timeout so it parks when idle yet
// still polls the shutdown flag.
fn throughput_udp_rx(
    fds: &[i32],
    stats: Arc<StatsCollector>,
    shutdown: Arc<AtomicBool>,
    in_flight: Arc<SharedInFlight>,
    track_latency: bool,
    base: Instant,
    timeout_ns: u64,
) {
    const RX_BATCH: usize = 256;
    let mut rx_flat: Vec<u8> = vec![0u8; RX_BATCH * MAX_MSG_SIZE];
    let mut rx_iovecs: Vec<libc::iovec> = (0..RX_BATCH)
        .map(|i| libc::iovec {
            iov_base: unsafe { rx_flat.as_mut_ptr().add(i * MAX_MSG_SIZE) as *mut libc::c_void },
            iov_len:  MAX_MSG_SIZE,
        })
        .collect();
    let mut rx_msgs: Vec<libc::mmsghdr> = rx_iovecs
        .iter_mut()
        .map(|iov| {
            let mut m: libc::mmsghdr = unsafe { std::mem::zeroed() };
            m.msg_hdr.msg_iov    = iov as *mut libc::iovec;
            m.msg_hdr.msg_iovlen = 1;
            m
        })
        .collect();

    // Per-thread batch (rcodes, latency samples, timeouts): the shared histogram lock is
    // taken on flush, not once per reply (same convoy as #20 otherwise, in ramp mode).
    let mut ls = LocalStats::new();
    let mut since_flush: usize = 0;
    let mut last_sweep = Instant::now();
    // Latency-hygiene horizon (ramp only): a slot older than this can't be a valid sample for a
    // primed server (sub-ms RTTs; the DSD stops the moment p50 exceeds a few × the floor), so a
    // reply that old is an id-reuse alias or an effective loss — not latency. Capping the
    // timeout at 200 ms clears such slots before they can alias the histogram, killing the
    // residual p99 spikes, without touching loss accounting (lost = sent − completed, computed
    // from RX rcode counts, is independent of these slots).
    let lat_horizon_ns = timeout_ns.min(200_000_000);

    // poll() before draining: its timeout is honoured even when zero datagrams arrive
    // (unlike recvmmsg's, which blocks forever on an empty queue), so the thread parks
    // when idle yet still polls the shutdown flag every 200 ms.
    let mut pfds: Vec<libc::pollfd> = fds.iter()
        .map(|&fd| libc::pollfd { fd, events: libc::POLLIN, revents: 0 })
        .collect();
    let mut drain_until: Option<Instant> = None;
    loop {
        // Run over (TX has stopped): keep counting replies until the sockets stay silent for
        // 20 ms or the grace period ends, so replies already on their way are not lost.
        let stopping = shutdown.load(Ordering::Relaxed);
        if stopping {
            let now = Instant::now();
            let grace = Duration::from_nanos(timeout_ns).min(DRAIN_GRACE);
            if now >= *drain_until.get_or_insert(now + grace) { break; }
        }
        // Sweep stale in-flight slots every 10 ms (ramp/latency only). Without it, at LOW
        // per-worker rates the 16-bit id space wraps only every several SECONDS, so the slot
        // of a lost (or pre-measurement warm-up/prime) query lingers — and a late/duplicate
        // reply then matches it, recording a fictitious multi-hundred-ms / multi-second RTT
        // that poisons p95/p99. Sweeping at the timeout horizon clears those, so the tail
        // reflects real server+network latency (the fast id-wrap already self-cleans at high
        // rate, which is why only the low/mid steps were affected).
        if track_latency && last_sweep.elapsed() >= TIMEOUT_CHECK_INTERVAL {
            let now_ns = base.elapsed().as_nanos() as u64;
            in_flight.sweep(now_ns, lat_horizon_ns);
            ls.flush(&stats);
            last_sweep = Instant::now();
        }
        let wait_ms = if stopping { 20 } else { 200 };
        let pr = unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, wait_ms) };
        if pr <= 0 {
            if stopping { break; }
            continue; // timeout / EINTR → re-check shutdown
        }
        for pfd in pfds.iter() {
            // poll() reports POLLERR, POLLHUP and POLLNVAL whether or not they were asked
            // for, and a connected UDP socket gets POLLERR from an ICMP port-unreachable.
            // Skipping the fd without reading the error left it pending, so poll() returned
            // at once for ever: the receive thread burned a whole core and the run reported
            // nothing. getsockopt(SO_ERROR) consumes it.
            if pfd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
                let mut err: libc::c_int = 0;
                let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
                // SAFETY: fd is one of this thread's sockets; err and len are a live c_int
                // and its size, which is what SO_ERROR writes.
                unsafe {
                    libc::getsockopt(pfd.fd, libc::SOL_SOCKET, libc::SO_ERROR,
                        &mut err as *mut libc::c_int as *mut libc::c_void, &mut len);
                }
                // Only what this thread actually consumed: the send path shares the fd and
                // usually takes the error first (it returns ECONNREFUSED), and counting it
                // on both sides would show two errors for one ICMP.
                if err == 0 { continue; }
                ls.inc_error();
                static SOCK_ERR_WARNED: std::sync::atomic::AtomicBool =
                    std::sync::atomic::AtomicBool::new(false);
                if !SOCK_ERR_WARNED.swap(true, Ordering::Relaxed) {
                    eprintln!(
                        "[dnsmark] warning: a socket reported error {err} (an ICMP port \
                         unreachable looks like this: nothing is listening on the target \
                         port). Those count as errors, not as timeouts.");
                }
                continue;
            }
            if pfd.revents & libc::POLLIN == 0 { continue; }
            let n = unsafe {
                libc::recvmmsg(pfd.fd, rx_msgs.as_mut_ptr(), RX_BATCH as libc::c_uint,
                    libc::MSG_DONTWAIT as _, std::ptr::null_mut())
            };
            if n <= 0 { continue; }
            let recv_ns = base.elapsed().as_nanos() as u64; // one clock read per batch
            #[allow(clippy::needless_range_loop)]
            for i in 0..n as usize {
                let len = (rx_msgs[i].msg_len as usize).min(MAX_MSG_SIZE);
                let off = i * MAX_MSG_SIZE;
                let buf = &rx_flat[off..off + len];
                // A datagram that is not a DNS response (too short, QR = 0) is not a completed
                // query: it was counted as one, under "other".
                let Some(resp) = crate::dns::response::parse_response(buf) else {
                    ls.inc_error();
                    continue;
                };
                ls.record_rcode(resp.rcode);
                // `resp.id` is the id this datagram was parsed with; it was being read out of
                // the buffer a second time, and the `len >= 2` guard could not be false (a
                // parsed response is at least a 12-byte header).
                if track_latency {
                    if let Some(rtt_ns) = in_flight.take(resp.id, recv_ns) {
                        // A match older than the horizon is an id-reuse alias or a very late
                        // reply: it stays a completion (counted above) but is not a latency
                        // sample. It is not a timeout either — it used to be counted as both.
                        if rtt_ns <= lat_horizon_ns {
                            ls.record_latency_us((rtt_ns / 1000).max(1));
                        }
                    }
                }
            }
            since_flush += 1;
            if since_flush >= FLUSH_STATS {
                ls.flush(&stats);
                since_flush = 0;
            }
        }
    }
    ls.flush(&stats);
}

// ─── Closed-loop datapath — dnsperf-faithful single thread per worker ────────────
//
// Clean-room reimplementation of how DNS-OARC dnsperf runs its kernel-UDP closed loop (NOT a
// copy): ONE thread per worker that, in a single loop, FILLS the pipe up to `max_outstanding`
// (dnsperf's -q gate, rate-limited to `qps_per_worker` when set) and then DRAINS replies with
// one batched `recvmmsg`, matching each by its DNS id (the id IS the index into a local slot
// table → O(1), no collisions). Because send and recv live in the same thread, the in-flight
// table and the outstanding counter are plain locals — no Arc/atomic bouncing a cache line per
// packet, and no second thread oversubscribing the cores. The earlier two-thread split paid
// both of those costs and topped out ~30 % under dnsperf at saturation; this matches it. RTTs
// past the timeout are id-reuse aliases / effective losses → counted, not put in the histogram.
/// In-flight queries of one client socket, indexed by the 16-bit DNS id.
///
/// Ids are handed out sequentially, so the pending queries always lie in the id window
/// `[oldest, oldest + window)` in send order. Expiring timeouts therefore only walks from
/// `oldest` to the first query that is still young, instead of scanning all 65,536 slots
/// (512 KB) of every socket on every 10 ms tick.
struct InFlightIds {
    /// Send timestamp (ns since the worker's `base`) per id; 0 = empty.
    slots: Vec<u64>,
    oldest: u16,
    /// Number of ids in the window, 0..=65536.
    window: u32,
}

impl InFlightIds {
    fn new() -> Self {
        Self { slots: vec![0u64; 65536], oldest: 0, window: 0 }
    }

    /// Record `id` as sent at `send_ns`. Ids must be tracked in increasing (wrapping) order;
    /// gaps are allowed.
    /// Returns true when the id space wrapped onto a query that was still pending: that
    /// query is evicted and the caller accounts for it as a timeout.
    #[inline]
    fn track(&mut self, id: u16, send_ns: u64) -> bool {
        if self.window == 0 {
            self.oldest = id;
        } else if self.window == 65536 {
            // Full wrap: `id` is the oldest id itself; its slot is reused just below.
            self.oldest = self.oldest.wrapping_add(1);
        }
        let slot = &mut self.slots[id as usize];
        let evicted = *slot != 0;
        *slot = send_ns.max(1);
        // The window is the id SPAN from `oldest` to `id`, not a count of calls: an id that
        // was skipped (never tracked) must not leave later queries outside the window, where
        // `expire` would never find them.
        self.window = id.wrapping_sub(self.oldest) as u32 + 1;
        evicted
    }

    /// A reply for `id` arrived: its send timestamp, or None if nothing was pending.
    #[inline]
    fn answer(&mut self, id: u16) -> Option<u64> {
        let slot = &mut self.slots[id as usize];
        if *slot == 0 { return None; }
        let sent = *slot;
        *slot = 0;
        Some(sent)
    }

    /// Drop every query sent at least `timeout_ns` before `now_ns`; returns how many.
    fn expire(&mut self, now_ns: u64, timeout_ns: u64) -> usize {
        let mut expired = 0;
        while self.window > 0 {
            let slot = &mut self.slots[self.oldest as usize];
            if *slot != 0 {
                if now_ns.saturating_sub(*slot) < timeout_ns { break; }
                *slot = 0;
                expired += 1;
            }
            self.oldest = self.oldest.wrapping_add(1);
            self.window -= 1;
        }
        expired
    }
}

/// One client of the closed loop: a connected UDP socket (its own source port, hence its own
/// flow for the target's RSS / SO_REUSEPORT hashing) with its private in-flight table and
/// `max_outstanding` gate.
struct ClosedLoopClient {
    fd: i32,
    in_flight: InFlightIds,
    outstanding: usize,
    next_id: u16,
    next_send: Instant,
}

/// Runs the closed loop for every socket in `fds` on the calling thread.
///
/// A client is a socket, not a thread (#20): the thread walks its clients, and for each one
/// fills the pipe up to the gate then drains replies, exactly as the single-socket loop
/// did. `-c 64` on 16 cores is therefore 16 threads x 4 sockets, never 64 busy threads.
#[allow(clippy::too_many_arguments)]
fn closed_loop_unified(
    fds: &[i32],
    wire_pool: Arc<WireQueryPool>,
    stats: Arc<StatsCollector>,
    shutdown: Arc<AtomicBool>,
    qps_per_worker: Arc<AtomicU64>,
    clients_total: usize,
    gso: bool,
    max_outstanding: usize,
    timeout_dur: Duration,
    ramp: bool,
    verbose: bool,
    verify_unique: bool,
) {
    let base = Instant::now();
    let timeout_ns = timeout_dur.as_nanos() as u64;
    let mut name_hashes: Vec<u64> = Vec::new(); // --verify-unique only
    // Per-thread statistics batch, folded into the shared collector on the 10 ms tick below.
    let mut ls = LocalStats::new();
    // Single-thread-owned state → no atomics.
    let mut clients: Vec<ClosedLoopClient> = fds.iter()
        .map(|&fd| ClosedLoopClient {
            fd,
            in_flight: InFlightIds::new(),
            outstanding: 0,
            next_id: rand::random(),
            next_send: Instant::now(),
        })
        .collect();

    let mut tmpl_idx: usize = wire_pool.new_cursor(rand::random());
    let mut seg = SegmentedSend::new(gso);

    // Rate state (per client). Fixed at a steady -Q run; in ramp mode the controller rewrites
    // the target each step, so we re-read it.
    let mut qps = qps_per_worker.load(Ordering::Relaxed);
    let mut step = super::send_interval(qps, clients_total);
    // Each client starts at its own point of the interval. Started together, the clients of
    // a slow run sent in bursts of `-c` queries, and a window of a few intervals held a whole
    // number of bursts: -Q 50 -c 64 measured 53 q/s, -Q 5 -c 8 measured 4.
    for c in clients.iter_mut() { c.next_send += step.mul_f64(rand::random::<f64>()); }

    const RX_BATCH: usize = 256;
    let mut rx_flat: Vec<u8> = vec![0u8; RX_BATCH * MAX_MSG_SIZE];
    let mut rx_iovecs: Vec<libc::iovec> = (0..RX_BATCH)
        .map(|i| libc::iovec {
            iov_base: unsafe { rx_flat.as_mut_ptr().add(i * MAX_MSG_SIZE) as *mut libc::c_void },
            iov_len:  MAX_MSG_SIZE,
        })
        .collect();
    let mut rx_msgs: Vec<libc::mmsghdr> = rx_iovecs.iter_mut()
        .map(|iov| {
            let mut m: libc::mmsghdr = unsafe { std::mem::zeroed() };
            m.msg_hdr.msg_iov = iov as *mut libc::iovec;
            m.msg_hdr.msg_iovlen = 1;
            m
        })
        .collect();

    // TX batch buffers for the unlimited-rate refill: one sendmmsg per refill of the gate
    // instead of one send(2) per query.
    let mut tx_flat: Vec<u8> = vec![0u8; TX_BATCH * MAX_QUERY];
    let mut tx_iovecs: Vec<libc::iovec> = (0..TX_BATCH)
        .map(|i| libc::iovec {
            iov_base: unsafe { tx_flat.as_mut_ptr().add(i * MAX_QUERY) as *mut libc::c_void },
            iov_len:  MAX_QUERY,
        })
        .collect();
    let mut tx_msgs: Vec<libc::mmsghdr> = tx_iovecs.iter_mut()
        .map(|iov| {
            let mut m: libc::mmsghdr = unsafe { std::mem::zeroed() };
            m.msg_hdr.msg_iov = iov as *mut libc::iovec;
            m.msg_hdr.msg_iovlen = 1;
            m
        })
        .collect();

    let mut pfds: Vec<libc::pollfd> = fds.iter()
        .map(|&fd| libc::pollfd { fd, events: libc::POLLIN, revents: 0 })
        .collect();
    let mut last_sweep = Instant::now();
    let mut drain_until: Option<Instant> = None;

    loop {
        // Run over: send nothing more, keep receiving until every client is drained or the
        // grace period ends. What is still unanswered then is a real loss.
        let stopping = shutdown.load(Ordering::Relaxed);
        if stopping {
            let now = Instant::now();
            let until = *drain_until.get_or_insert(now + timeout_dur.min(DRAIN_GRACE));
            if now >= until || clients.iter().all(|c| c.outstanding == 0) { break; }
        }
        if ramp {
            let q = qps_per_worker.load(Ordering::Relaxed);
            if q != qps {
                qps = q;
                step = super::send_interval(q, clients_total);
                let now = Instant::now();
                for c in clients.iter_mut() { c.next_send = now + step.mul_f64(rand::random::<f64>()); }
            }
        }

        let mut idle = true;
        for c in clients.iter_mut() {
            // ── SEND: fill the pipe up to the outstanding gate ──
            if !stopping {
                // Refill the window with one batched send per TX_BATCH queries; a batch shares
                // one send timestamp, taken just before the syscall. Unlimited rate: the whole
                // gap. Paced: every query whose time has come - one at a low rate, several
                // once the interval is shorter than a pass of this loop. (The paced path used
                // to be one send(2) per query: a paced run, and so every ramp step, topped
                // out well under what the same loop does unlimited.)
                while c.outstanding < max_outstanding {
                    let room = (max_outstanding - c.outstanding).min(TX_BATCH);
                    let want = if qps == 0 { room } else {
                        let now = Instant::now();
                        if now < c.next_send { break; } // not due yet
                        // More than 2 ms late is a stall, not jitter: restart the schedule
                        // instead of sending the backlog as one burst. Below that the queries
                        // that are due all go, which is what holds the offered rate at -Q.
                        if now.duration_since(c.next_send) > Duration::from_millis(2) { c.next_send = now; }
                        let late = now.duration_since(c.next_send).as_nanos() / step.as_nanos().max(1);
                        (late as usize + 1).min(room)
                    };
                    for i in 0..want {
                        let slot = &mut tx_flat[i * MAX_QUERY..(i + 1) * MAX_QUERY];
                        tx_iovecs[i].iov_len = wire_pool.write_with_index(
                            tmpl_idx.wrapping_add(i), c.next_id.wrapping_add(i as u16), slot);
                    }
                    let send_ns = base.elapsed().as_nanos() as u64;
                    let sent = seg.send(c.fd, &mut tx_iovecs, &mut tx_msgs, want);
                    if sent <= 0 {
                        let e = io::Error::last_os_error();
                        if e.kind() != io::ErrorKind::WouldBlock { ls.inc_error(); }
                        break; // send buffer full: go and drain, retry on the next pass
                    }
                    let sent = sent as usize;
                    for i in 0..sent {
                        // The id space wraps every 65,536 sends of a client, which can be
                        // sooner than the timeout. A slot still occupied then holds a query
                        // older than a full wrap that the 10 ms sweep has not reaped yet: it is
                        // evicted as a timeout, not overwritten (which leaked `outstanding`
                        // and dropped the query from the statistics). A reply to it, if one
                        // ever comes, matches whatever holds the slot by then: there is no
                        // generation tag in a table indexed by id.
                        if c.in_flight.track(c.next_id.wrapping_add(i as u16), send_ns) {
                            c.outstanding = c.outstanding.saturating_sub(1);
                            ls.add_timeouts(1);
                        }
                        c.outstanding += 1;
                        if verify_unique {
                            let q = &tx_flat[i * MAX_QUERY + 12..i * MAX_QUERY + tx_iovecs[i].iov_len];
                            name_hashes.push(crate::stats::name_hash(q));
                        }
                    }
                    ls.add_sent(sent as u64);
                    // Ids and names of the unsent tail are not consumed: they go out next time.
                    c.next_id = c.next_id.wrapping_add(sent as u16);
                    tmpl_idx = tmpl_idx.wrapping_add(sent);
                    idle = false;
                    if qps > 0 { c.next_send += step.saturating_mul(sent as u32); }
                    if sent < want { break; }
                }
            }

            // ── RECV: drain replies in one batched syscall, match by id ──
            let n = unsafe {
                libc::recvmmsg(c.fd, rx_msgs.as_mut_ptr(), RX_BATCH as libc::c_uint,
                    libc::MSG_DONTWAIT as _, std::ptr::null_mut())
            };
            if n > 0 {
                idle = false;
                let recv_ns = base.elapsed().as_nanos() as u64;
                #[allow(clippy::needless_range_loop)]
                for i in 0..n as usize {
                    let len = (rx_msgs[i].msg_len as usize).min(MAX_MSG_SIZE);
                    let off = i * MAX_MSG_SIZE;
                    let buf = &rx_flat[off..off + len];
                    // A reply is a DNS header with QR set (what the flood path requires too):
                    // anything else on this socket is an error, not a completion.
                    if len < 12 || buf[2] & 0x80 == 0 { ls.inc_error(); continue; }
                    let id = u16::from_be_bytes([buf[0], buf[1]]);
                    let rcode = buf[3] & 0x0f;
                    if let Some(s) = c.in_flight.answer(id) {
                        c.outstanding = c.outstanding.saturating_sub(1);
                        let rtt_ns = recv_ns.saturating_sub(s);
                        if rtt_ns <= timeout_ns {
                            ls.record_response(rcode, (rtt_ns / 1000).max(1));
                        } else {
                            // late / id-reuse alias: count the reply, but its RTT is not a sample.
                            ls.record_rcode(rcode);
                        }
                        if verbose { tracing::debug!(id, rcode, "response"); }
                    }
                }
            }
        }

        // ── Every 10 ms: unanswered queries are losses (free their slots); publish stats ──
        if last_sweep.elapsed() >= TIMEOUT_CHECK_INTERVAL {
            let now_ns = base.elapsed().as_nanos() as u64;
            for c in clients.iter_mut() {
                let freed = c.in_flight.expire(now_ns, timeout_ns);
                if freed > 0 {
                    ls.add_timeouts(freed as u64);
                    c.outstanding = c.outstanding.saturating_sub(freed);
                }
            }
            ls.flush(&stats);
            stats.add_name_hashes(&mut name_hashes);
            last_sweep = Instant::now();
        }

        // ── Idle handling when no client sent and nothing arrived ──
        if idle {
            if qps > 0 && !stopping {
                // Rate-gated: spin (no syscall) and loop — the recvmmsg of the next pass drains
                // replies promptly, so pacing stays exact AND latency stays tight. A poll() here
                // has a 1 ms floor that throttles sub-ms pacing to ~1k q/s/client.
                std::hint::spin_loop();
            } else {
                // Unlimited, every gate full, nothing arrived yet: wait for a reply on any of
                // this thread's sockets (don't busy-spin).
                unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, 1); }
            }
        }
    }
    ls.flush(&stats);
    stats.add_name_hashes(&mut name_hashes);
}

// ─── Public async entry point ─────────────────────────────────────────────────

/// Number of worker threads that drive `clients` UDP sockets.
///
/// One per usable physical core unless `-T` says otherwise, and never more than there are
/// clients. `-c` counts sockets (source ports, flows); it does not create threads — a
/// busy-polling thread per client past the core count is what made throughput collapse (#20).
pub fn worker_threads_for(clients: usize, requested: Option<usize>, cores: usize) -> usize {
    requested.unwrap_or(cores).max(1).min(clients.max(1))
}

/// How many of the `clients` sockets thread number `thread` owns when they are dealt
/// round-robin over `threads` threads (sizes differ by at most one; they sum to `clients`).
pub fn sockets_of_thread(clients: usize, threads: usize, thread: usize) -> usize {
    clients / threads + usize::from(thread < clients % threads)
}

/// A socket bound to a source port whose replies arrive on one of the worker's own queues
/// (see `rss.rs`). `None` when no such port can be had: the caller binds as usual.
fn bind_on_own_queue(server: std::net::SocketAddrV4, place: &crate::rss::RxPlace) -> Option<std::net::UdpSocket> {
    // The local address the kernel routes to this target from: it is part of the hash.
    let probe = std::net::UdpSocket::bind((std::net::Ipv4Addr::UNSPECIFIED, 0)).ok()?;
    probe.connect(server).ok()?;
    let SocketAddr::V4(local) = probe.local_addr().ok()? else { return None };
    drop(probe);
    let (start, mut tried) = (rand::random::<u16>(), 0u32);
    while let Some(port) = place.port(server, *local.ip(), start, &mut tried) {
        match std::net::UdpSocket::bind((std::net::Ipv4Addr::UNSPECIFIED, port)) {
            Ok(socket) => return Some(socket),
            Err(e) if e.kind() == io::ErrorKind::AddrInUse => continue,
            Err(_) => return None,
        }
    }
    None
}

fn open_client_socket(server_addr: SocketAddr, place: Option<&crate::rss::RxPlace>) -> io::Result<std::net::UdpSocket> {
    let placed = match (place, server_addr) {
        (Some(place), SocketAddr::V4(server)) => bind_on_own_queue(server, place),
        _ => None,
    };
    let socket = match placed {
        Some(socket) => socket,
        None => std::net::UdpSocket::bind(super::wildcard_for(&server_addr))?,
    };
    socket.connect(server_addr)?;
    // SAFETY: `fd` is the live socket just created; the option value is a c_int of the
    // advertised size, and the read-back writes into a c_int of the length it is given.
    let asked: libc::c_int = 8 * 1024 * 1024;
    let effective = unsafe {
        let sz = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
        let fd = socket.as_raw_fd();
        libc::setsockopt(fd, libc::SOL_SOCKET, libc::SO_SNDBUF, &asked as *const _ as *const libc::c_void, sz);
        libc::setsockopt(fd, libc::SOL_SOCKET, libc::SO_RCVBUF, &asked as *const _ as *const libc::c_void, sz);
        let mut got: libc::c_int = 0;
        let mut len = sz;
        let rc = libc::getsockopt(fd, libc::SOL_SOCKET, libc::SO_RCVBUF, &mut got as *mut _ as *mut libc::c_void, &mut len);
        if rc == 0 { Some(got) } else { None }
    };
    // The kernel clamps to net.core.rmem_max and reports twice what it granted. A clamped
    // receive buffer drops replies the server did send, which the run then reports as loss
    // with no cause: say it once, at the start, rather than leaving it to be guessed.
    if let Some(got) = effective {
        if (got as i64) < 2 * asked as i64 {
            static CLAMP_WARNED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
            if !CLAMP_WARNED.swap(true, Ordering::Relaxed) {
                eprintln!(
                    "[dnsmark] note: the kernel granted {} KiB of receive buffer per socket, not the \
                     {} KiB asked for (net.core.rmem_max). Replies can be dropped there under load and \
                     counted as loss: sysctl -w net.core.rmem_max={}",
                    got / 2 / 1024, asked / 1024, asked);
            }
        }
    }
    Ok(socket)
}

/// One UDP worker THREAD driving `n_sockets` clients, pinned to worker core `worker_id`.
#[allow(clippy::too_many_arguments)]
pub async fn run_udp_worker(
    server_addr: SocketAddr,
    wire_pool: Arc<WireQueryPool>,
    stats: Arc<StatsCollector>,
    shutdown: Arc<AtomicBool>,
    timeout_ms: u64,
    qps_per_worker: Arc<AtomicU64>,
    clients_total: usize,
    gso: bool,
    verbose: bool,
    worker_id: usize,
    n_sockets: usize,
    max_outstanding: usize,
    ramp: bool,
    verify_unique: bool,
    rx_place: Option<crate::rss::RxPlace>,
) {
    let mut sockets = Vec::with_capacity(n_sockets);
    for _ in 0..n_sockets.max(1) {
        match open_client_socket(server_addr, rx_place.as_ref()) {
            Ok(s) => sockets.push(s),
            Err(e) => {
                // A run with fewer clients than -c is not the run that was asked for.
                eprintln!("[dnsmark] error: cannot open a client socket to {server_addr}: {e}. Stopping the run.");
                stats.inc_error();
                shutdown.store(true, Ordering::Relaxed);
                return;
            }
        }
    }
    if sockets.is_empty() { return; }
    let fds: Vec<i32> = sockets.iter().map(|s| s.as_raw_fd()).collect();
    let timeout_dur = Duration::from_millis(timeout_ms);

    tokio::task::spawn_blocking(move || {
        let _socks = sockets; // keep the fds open until both loops below have returned
        if max_outstanding == 0 {
            // Flood / ramp: split TX and RX across two threads so the TX thread floods at
            // full sendmmsg speed on its pinned core while a dedicated RX thread drains
            // responses promptly (accurate RTT + completion count). Draining RX in the TX
            // thread capped the ramp at ~440k (#14) and under-counted completions (#5); the
            // split lets the ramp reach the server's real saturation knee with a p50 SLO.
            // The pair shares ONE id sequence and ONE in-flight table across the thread's
            // sockets, so a reply is matched whichever socket it comes back on.
            let in_flight = Arc::new(SharedInFlight::new());
            let base = Instant::now(); // single clock shared by TX send_ns and RX recv_ns
            let track = ramp;
            let rx_if = Arc::clone(&in_flight);
            let rx_stats = Arc::clone(&stats);
            let rx_shutdown = Arc::clone(&shutdown);
            let rx_timeout_ns = timeout_dur.as_nanos() as u64;
            let rx_fds = fds.clone();
            let rx = std::thread::spawn(move || {
                // RX floats (unpinned): it is lighter than TX and the OS keeps it off the
                // TX core; a fixed pin would risk colliding with another worker's TX core.
                throughput_udp_rx(&rx_fds, rx_stats, rx_shutdown, rx_if, track, base, rx_timeout_ns);
            });
            super::pin_to_cpu(worker_id);
            throughput_udp_tx(&fds, wire_pool, stats, shutdown, qps_per_worker, clients_total, gso, track, in_flight, base,
                verify_unique);
            let _ = rx.join();
        } else {
            // Closed-loop / latency mode — dnsperf-faithful: send-fill up to the outstanding
            // gate, then one batched recvmmsg drain, per client, in one loop on one thread. No
            // second thread and no shared atomics (the in-flight tables + outstanding counters
            // are locals).
            super::pin_to_cpu(worker_id);
            closed_loop_unified(&fds, wire_pool, stats, shutdown, qps_per_worker, clients_total, gso,
                max_outstanding, timeout_dur, ramp, verbose, verify_unique);
        }
    }).await.ok();
}

#[cfg(test)]
mod client_socket_tests {
    use super::*;

    #[test]
    fn a_placed_socket_is_bound_to_a_port_that_hashes_to_its_own_queue() {
        // Loopback has no RSS: the map is given, and the test checks the port that was bound.
        let key: Vec<u8> = (0..40u8).map(|i| i.wrapping_mul(37).wrapping_add(11)).collect();
        let map = std::sync::Arc::new(crate::rss::RssMap::for_tests(key, (0..128u32).map(|i| i % 8).collect()));
        let server = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let SocketAddr::V4(addr) = server.local_addr().unwrap() else { unreachable!() };
        for queue in [0u32, 5] {
            let place = crate::rss::RxPlace { map: map.clone(), queues: vec![queue] };
            let client = open_client_socket(SocketAddr::V4(addr), Some(&place)).unwrap();
            let SocketAddr::V4(local) = client.local_addr().unwrap() else { unreachable!() };
            assert_eq!(map.queue_for(*addr.ip(), *local.ip(), addr.port(), local.port()), queue);
        }
    }

    #[test]
    fn a_client_socket_reaches_an_ipv6_target_as_well_as_an_ipv4_one() {
        for bind in ["127.0.0.1:0", "[::1]:0"] {
            let Ok(server) = std::net::UdpSocket::bind(bind) else { continue }; // no IPv6 here
            server.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            let client = open_client_socket(server.local_addr().unwrap(), None).expect(bind);
            client.send(b"ping").expect(bind);
            let mut buf = [0u8; 8];
            assert_eq!(server.recv(&mut buf).expect(bind), 4);
        }
    }
}

#[cfg(test)]
mod segmented_send_tests {
    use super::*;

    #[test]
    fn consecutive_queries_of_one_length_form_one_run() {
        let mut out = [(0usize, 0usize); TX_BATCH];
        let k = SegmentedSend::runs_of([40usize, 40, 40, 41, 40, 40].into_iter(), &mut out);
        assert_eq!(&out[..k], &[(0, 3), (3, 1), (4, 2)]);
        assert_eq!(SegmentedSend::runs_of(std::iter::empty(), &mut out), 0);
    }

    /// Over loopback: every query of a segmented batch arrives as its own datagram, intact.
    #[test]
    fn a_segmented_batch_arrives_as_one_datagram_per_query() {
        let rx = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        rx.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let tx = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        tx.connect(rx.local_addr().unwrap()).unwrap();
        let lens = [30usize, 30, 30, 30, 33, 30, 30];
        let mut flat = vec![0u8; lens.len() * MAX_QUERY];
        for (i, &l) in lens.iter().enumerate() {
            for b in &mut flat[i * MAX_QUERY..i * MAX_QUERY + l] { *b = i as u8 + 1; }
        }
        let mut iov: Vec<libc::iovec> = lens.iter().enumerate().map(|(i, &l)| libc::iovec {
            iov_base: unsafe { flat.as_mut_ptr().add(i * MAX_QUERY) as *mut libc::c_void }, iov_len: l,
        }).collect();
        let mut plain: Vec<libc::mmsghdr> = iov.iter_mut().map(|v| {
            let mut m: libc::mmsghdr = unsafe { std::mem::zeroed() };
            m.msg_hdr.msg_iov = v as *mut libc::iovec; m.msg_hdr.msg_iovlen = 1; m
        }).collect();
        let mut seg = SegmentedSend::new(true);
        let sent = seg.send(tx.as_raw_fd(), &mut iov, &mut plain, lens.len());
        assert_eq!(sent, lens.len() as isize);
        let mut got: Vec<(usize, u8)> = Vec::new();
        let mut buf = [0u8; 600];
        for _ in 0..lens.len() {
            let n = rx.recv(&mut buf).expect("a datagram per query");
            assert!(buf[..n].iter().all(|&b| b == buf[0]), "one query per datagram, not a mix");
            got.push((n, buf[0]));
        }
        got.sort_by_key(|&(_, tag)| tag);
        let want: Vec<(usize, u8)> = lens.iter().enumerate().map(|(i, &l)| (l, i as u8 + 1)).collect();
        assert_eq!(got, want);
    }
}

#[cfg(test)]
mod thread_plan_tests {
    use super::*;

    #[test]
    fn more_clients_than_cores_never_means_more_threads_than_cores() {
        for cores in [1usize, 4, 16, 64] {
            for clients in 1usize..=300 {
                let t = worker_threads_for(clients, None, cores);
                assert!(t >= 1 && t <= cores && t <= clients, "c={clients} cores={cores} -> {t}");
            }
        }
        assert_eq!(worker_threads_for(64, None, 16), 16);
        assert_eq!(worker_threads_for(128, None, 16), 16);
        assert_eq!(worker_threads_for(8, None, 16), 8);
    }

    #[test]
    fn an_explicit_thread_count_is_honoured_up_to_the_number_of_clients() {
        assert_eq!(worker_threads_for(64, Some(4), 16), 4);
        assert_eq!(worker_threads_for(2, Some(4), 16), 2);
        assert_eq!(worker_threads_for(64, Some(0), 16), 1);
    }

    #[test]
    fn every_client_gets_exactly_one_socket_whatever_the_thread_count() {
        for threads in 1usize..=64 {
            for clients in threads..=300 {
                let per: Vec<usize> = (0..threads).map(|t| sockets_of_thread(clients, threads, t)).collect();
                assert_eq!(per.iter().sum::<usize>(), clients);
                assert!(per.iter().all(|&n| n >= 1));
                assert!(per.iter().max().unwrap() - per.iter().min().unwrap() <= 1);
            }
        }
    }
}

#[cfg(test)]
mod in_flight_ids_tests {
    use super::*;

    /// Reference behaviour: the full-table scan the window walk replaces.
    fn scan_expire(slots: &mut [u64], now_ns: u64, timeout_ns: u64) -> usize {
        let mut n = 0;
        for s in slots.iter_mut() {
            if *s != 0 && now_ns.saturating_sub(*s) >= timeout_ns { *s = 0; n += 1; }
        }
        n
    }

    #[test]
    fn a_lost_query_times_out_exactly_once_and_only_after_the_timeout() {
        let mut t = InFlightIds::new();
        assert!(!t.track(10, 1_000));
        assert!(!t.track(11, 2_000));
        assert!(!t.track(12, 3_000));
        assert_eq!(t.answer(11), Some(2_000)); // 10 and 12 are never answered
        assert_eq!(t.expire(1_500, 1_000), 0, "nothing is old enough yet");
        assert_eq!(t.expire(2_500, 1_000), 1, "only id 10 has aged out");
        assert_eq!(t.answer(10), None, "a late reply to an expired query matches nothing");
        assert_eq!(t.expire(4_000, 1_000), 1, "then id 12");
        assert_eq!(t.expire(9_000, 1_000), 0, "and never twice");
    }

    #[test]
    fn expiring_by_window_walk_frees_exactly_what_a_full_scan_would() {
        let mut t = InFlightIds::new();
        let mut reference = vec![0u64; 65536];
        let mut id: u16 = 65_000; // start near the end so the run crosses the id wrap
        let mut now: u64 = 1;
        let mut rng: u64 = 0x9e37_79b9_7f4a_7c15;
        let mut next = || { rng ^= rng << 13; rng ^= rng >> 7; rng ^= rng << 17; rng };
        let timeout = 5_000;
        let (mut freed, mut freed_ref) = (0usize, 0usize);
        for step in 0..200_000u32 {
            now += next() % 40;
            let evicted = t.track(id, now);
            assert_eq!(evicted, reference[id as usize] != 0);
            reference[id as usize] = now;
            // answer ~90 % of the recent queries, leave the rest to time out
            if next() % 10 != 0 {
                let back = (next() % 8) as u16;
                let rid = id.wrapping_sub(back);
                let got = t.answer(rid);
                let want = std::mem::take(&mut reference[rid as usize]);
                assert_eq!(got.unwrap_or(0), want);
            }
            id = id.wrapping_add(1);
            if step % 97 == 0 {
                freed += t.expire(now, timeout);
                freed_ref += scan_expire(&mut reference, now, timeout);
                assert_eq!(freed, freed_ref, "step {step}");
                assert_eq!(t.slots, reference, "step {step}");
            }
        }
        assert!(freed > 1_000, "the scenario must actually exercise timeouts ({freed})");
    }

    #[test]
    fn a_skipped_id_does_not_hide_later_queries_from_expiry() {
        let mut t = InFlightIds::new();
        t.track(10, 1_000);
        // id 11 was consumed by a send that failed: never tracked
        t.track(12, 1_000);
        assert_eq!(t.expire(5_000, 1_000), 2, "both lost queries must time out");
        assert_eq!(t.window, 0);
        t.track(13, 6_000);
        assert_eq!(t.expire(9_000, 1_000), 1);
    }

    #[test]
    fn wrapping_the_id_space_onto_a_pending_query_evicts_it() {
        let mut t = InFlightIds::new();
        assert!(!t.track(7, 100)); // never answered
        let mut id: u16 = 8;
        for _ in 0..65_535u32 {
            assert!(!t.track(id, 200));
            assert!(t.answer(id).is_some());
            id = id.wrapping_add(1);
        }
        assert_eq!(id, 7);
        assert!(t.track(7, 300), "the stale query in slot 7 is reported as evicted");
        assert_eq!(t.answer(7), Some(300));
    }
}

#[cfg(test)]
mod shared_in_flight_tests {
    use super::SharedInFlight;

    #[test]
    fn a_pending_query_keeps_its_send_time_when_its_id_is_reused() {
        let t = SharedInFlight::new();
        t.insert(42, 1_000);
        t.insert(42, 9_000); // the id wrapped before the first reply came back
        assert_eq!(t.take(42, 10_000), Some(9_000), "RTT is measured from the first send");
        assert_eq!(t.take(42, 11_000), None, "the second query was not sampled");
        t.insert(42, 12_000);
        assert_eq!(t.take(42, 12_500), Some(500), "a freed slot is usable again");
    }
}
