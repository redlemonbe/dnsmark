// Wire-anchored latency probe (`--wire-latency`).
//
// The problem (whitepaper §7): a generator's reported RTT = server + network + **generator
// software overhead**. The userspace send→recv path on the emitter (syscalls, socket queue,
// scheduling) inflates the number — dnsperf and the normal dnsmark paths all include it, so
// their absolute latency is NOT the server's.
//
// This mode removes the generator overhead by reading **kernel SO_TIMESTAMPING** stamps:
//   - TX timestamp: taken when the kernel hands the query to the NIC driver (read back from
//     the socket error queue, MSG_ERRQUEUE).
//   - RX timestamp: taken in the kernel RX softirq when the reply arrives from the driver
//     (SCM_TIMESTAMPING control message on recvmsg), BEFORE the socket queue / userspace.
// RTT = rx_ts − tx_ts ≈ network round-trip + server processing, with the emitter's userspace
// and socket-queue delay excluded. It prefers RAW HARDWARE stamps when the NIC provides them
// (e.g. ixgbe) and falls back to SOFTWARE (driver-level, available on every NIC incl. virtio).
//
// It is a serial ping-pong (one query in flight) at a paced rate: this measures the *unloaded*
// wire latency — the server's own response time anchored at the wire, free of the open-loop
// queuing that inflates the throughput-mode latency. Use it for the reference latency figure;
// use --ramp / closed-loop for the latency-vs-load curve.

use std::mem;
use std::net::SocketAddr;
use std::os::unix::io::AsRawFd;
use std::time::{Duration, Instant};

use crate::dns::{build_query, parse_response};
use crate::query::QuerySource;
use std::sync::Arc;

// SOF_TIMESTAMPING_* (linux/net_tstamp.h) — not all exposed by the libc crate, define them.
const SOF_TX_HARDWARE: u32 = 1 << 0;
const SOF_TX_SOFTWARE: u32 = 1 << 1;
const SOF_RX_HARDWARE: u32 = 1 << 2;
const SOF_RX_SOFTWARE: u32 = 1 << 3;
const SOF_SOFTWARE:    u32 = 1 << 4;
const SOF_RAW_HARDWARE:u32 = 1 << 6;
const SOF_OPT_ID:      u32 = 1 << 7;
const SOF_OPT_TSONLY:  u32 = 1 << 11;

/// scm_timestamping: three timespecs — [0] software, [1] (deprecated), [2] raw hardware.
#[repr(C)]
#[derive(Clone, Copy)]
struct ScmTimestamping {
    ts: [libc::timespec; 3],
}

#[inline]
fn ts_to_ns(t: &libc::timespec) -> u64 {
    (t.tv_sec as u64).wrapping_mul(1_000_000_000).wrapping_add(t.tv_nsec as u64)
}

/// The stamps the kernel attached to one message, in ns (0 = absent). They are read on two
/// different clocks: `sw` on the system clock, `hw` on the NIC's own.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Stamps {
    sw: u64,
    hw: u64,
}

impl Stamps {
    /// Add what another message of the same packet carries. The kernel reports the software
    /// and the hardware TX stamp of one packet in two separate error-queue messages, the
    /// hardware one later: keeping only the first message meant a hardware pair was never used.
    fn merge(&mut self, other: Stamps) {
        if self.sw == 0 { self.sw = other.sw; }
        if self.hw == 0 { self.hw = other.hw; }
    }
}

/// Round trip from a TX and an RX stamp read on the SAME clock, hardware preferred. Returns
/// (ns, taken from hardware stamps). A hardware stamp minus a software one is the offset
/// between two clocks, not a duration.
fn paired_rtt_ns(tx: Stamps, rx: Stamps) -> Option<(u64, bool)> {
    if tx.hw != 0 && rx.hw > tx.hw { return Some((rx.hw - tx.hw, true)); }
    if tx.sw != 0 && rx.sw > tx.sw { return Some((rx.sw - tx.sw, false)); }
    None
}

/// True when `buf` is a DNS response to the query sent with `id`.
fn answers(buf: &[u8], id: u16) -> bool {
    matches!(parse_response(buf), Some(r) if r.id == id)
}

/// Pull a TX timestamp off the socket error queue. Returns None if none is ready.
unsafe fn read_tx_timestamp(fd: i32) -> Option<Stamps> {
    let mut ctrl = [0u8; 256];
    let mut iov_buf = [0u8; 256];
    let mut iov = libc::iovec { iov_base: iov_buf.as_mut_ptr() as *mut _, iov_len: iov_buf.len() };
    let mut msg: libc::msghdr = mem::zeroed();
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = ctrl.as_mut_ptr() as *mut _;
    msg.msg_controllen = ctrl.len() as _;
    let n = libc::recvmsg(fd, &mut msg, libc::MSG_ERRQUEUE | libc::MSG_DONTWAIT);
    if n < 0 { return None; }
    Some(extract_timestamp(&msg))
}

/// Read SCM_TIMESTAMPING out of a msghdr's control buffer: software ([0]) and raw hardware ([2]).
unsafe fn extract_timestamp(msg: &libc::msghdr) -> Stamps {
    let mut out = Stamps::default();
    let mut cmsg = libc::CMSG_FIRSTHDR(msg);
    while !cmsg.is_null() {
        let c = &*cmsg;
        if c.cmsg_level == libc::SOL_SOCKET && c.cmsg_type == libc::SCM_TIMESTAMPING {
            // SAFETY: the kernel wrote a full scm_timestamping (three timespecs) as this
            // control message's data; CMSG_DATA is not guaranteed aligned, hence read_unaligned.
            let stamps = std::ptr::read_unaligned(libc::CMSG_DATA(cmsg) as *const ScmTimestamping);
            out = Stamps { sw: ts_to_ns(&stamps.ts[0]), hw: ts_to_ns(&stamps.ts[2]) };
        }
        cmsg = libc::CMSG_NXTHDR(msg, cmsg);
    }
    out
}

/// Receive one datagram without blocking: its RX stamps and its length. None if nothing is
/// queued (or the socket reports an error, which reading it clears).
unsafe fn recv_with_timestamp(fd: i32, buf: &mut [u8]) -> Option<(Stamps, usize)> {
    let mut ctrl = [0u8; 256];
    let mut iov = libc::iovec { iov_base: buf.as_mut_ptr() as *mut _, iov_len: buf.len() };
    let mut msg: libc::msghdr = mem::zeroed();
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = ctrl.as_mut_ptr() as *mut _;
    msg.msg_controllen = ctrl.len() as _;
    let n = libc::recvmsg(fd, &mut msg, libc::MSG_DONTWAIT);
    if n <= 0 { return None; }
    Some((extract_timestamp(&msg), n as usize))
}

pub struct WireLatencyResult {
    pub samples: usize,
    /// Samples measured between two raw hardware stamps (the others: software stamps).
    pub hw_samples: usize,
    pub min_us: f64,
    pub p50_us: f64,
    pub p95_us: f64,
    pub p99_us: f64,
    pub max_us: f64,
}

/// Run the wire-latency probe: `count` paced ping-pongs, return the RTT distribution.
pub fn probe(
    server_addr: SocketAddr,
    query_source: Arc<dyn QuerySource>,
    count: usize,
    rate: u64,
    timeout_ms: u64,
    edns: Option<u16>,
) -> Result<WireLatencyResult, String> {
    let bind_addr = if server_addr.is_ipv6() { "[::]:0" } else { "0.0.0.0:0" };
    let socket = std::net::UdpSocket::bind(bind_addr).map_err(|e| format!("bind: {e}"))?;
    socket.connect(server_addr).map_err(|e| format!("connect: {e}"))?;
    let fd = socket.as_raw_fd();

    // Ask for both kinds. The NIC is not reconfigured (SIOCSHWTSTAMP needs CAP_NET_ADMIN, and
    // i40e only hardware-stamps PTP): a raw hardware stamp is used when the driver gives one
    // on BOTH directions, the software stamp otherwise.
    let flags: u32 = SOF_TX_HARDWARE | SOF_RX_HARDWARE | SOF_RAW_HARDWARE
        | SOF_TX_SOFTWARE | SOF_RX_SOFTWARE | SOF_SOFTWARE | SOF_OPT_ID | SOF_OPT_TSONLY;
    let rc = unsafe {
        libc::setsockopt(fd, libc::SOL_SOCKET, libc::SO_TIMESTAMPING,
            &flags as *const u32 as *const libc::c_void,
            mem::size_of::<u32>() as libc::socklen_t)
    };
    if rc != 0 {
        return Err("SO_TIMESTAMPING setsockopt failed (kernel too old?)".into());
    }
    let mut rtts_ns: Vec<u64> = Vec::with_capacity(count);
    let mut hw_samples = 0usize;
    let interval = if rate > 0 { Duration::from_secs_f64(1.0 / rate as f64) } else { Duration::ZERO };

    // A serial ping-pong: one query in flight, the next only after the current reply. Three
    // bounds keep it terminating (#18):
    //   - TX stamp: ready within microseconds; wait a few ms on POLLERR, then skip the sample.
    //   - reply: the per-sample wait is capped so one slow forward cannot freeze the pace.
    //   - whole probe: a wall-clock deadline; on hit, stop and report what was collected.
    let tx_budget = Duration::from_millis(5);
    // The per-sample wait used to be capped at 250 ms whatever -t said, so a target slower
    // than that was reported as not answering. Honour -t, and keep a bound for the whole
    // probe (the deadline below) rather than lying about one sample.
    let reply_wait = Duration::from_millis(timeout_ms.max(1));
    if timeout_ms > 250 {
        eprintln!("   per-sample wait {} ms (from -t): one slow reply can stretch the probe",
            timeout_ms);
    }
    let paced_secs = count as f64 / rate.max(1) as f64;
    let deadline = Instant::now() + Duration::from_secs_f64(paced_secs * 4.0 + 10.0);

    let mut tx_missing = 0usize;
    let mut no_reply = 0usize;
    let mut send_failed = 0usize;
    let mut stale = 0usize;
    let mut unpaired = 0usize;
    let mut sent_total = 0usize;
    let mut next = Instant::now();
    let mut last_report = Instant::now();
    let mut id: u16 = rand::random();
    let mut rxbuf = [0u8; 1500];
    let mut truncated = false;

    for i in 0..count {
        if Instant::now() >= deadline {
            truncated = true;
            eprintln!("\r   stopped at the {:.0}s time budget: {}/{} samples collected",
                paced_secs * 4.0 + 10.0, rtts_ns.len(), count);
            break;
        }
        if last_report.elapsed() >= Duration::from_secs(1) {
            eprint!("\r   {}/{} samples", i, count);
            let _ = std::io::Write::flush(&mut std::io::stderr());
            last_report = Instant::now();
        }
        if interval > Duration::ZERO {
            let now = Instant::now();
            if now < next { std::thread::sleep(next - now); }
            next += interval;
            // Behind by more than 100 ms (one slow reply, a stamp that took its budget):
            // give the backlog up instead of firing the next samples back to back, which
            // would measure a burst and not the rate that was asked for.
            if now.saturating_duration_since(next) > Duration::from_millis(100) { next = now; }
        }
        // Leftovers of earlier samples: a reply that came after its wait had ended, a TX stamp
        // that came after its budget. Paired with THIS query they would give a round trip
        // that never happened.
        while let Some((_, len)) = unsafe { recv_with_timestamp(fd, &mut rxbuf) } {
            let _ = len;
            stale += 1;
        }
        while unsafe { read_tx_timestamp(fd) }.is_some() {}

        let entry = query_source.next();
        let q = build_query(id, &entry.name, entry.qtype, edns);
        let sent_id = id;
        id = id.wrapping_add(1);
        let sent = unsafe { libc::send(fd, q.as_ptr() as *const _, q.len(), 0) };
        sent_total += 1;
        if sent < 0 { send_failed += 1; continue; }

        // TX timestamp off the socket error queue.
        // Every message queued for this packet is merged (software stamp first, hardware later).
        let mut tx_ts = Stamps::default();
        let t_send = Instant::now();
        while tx_ts == Stamps::default() && t_send.elapsed() < tx_budget {
            let mut pe = libc::pollfd { fd, events: libc::POLLERR, revents: 0 };
            unsafe { libc::poll(&mut pe, 1, 1) };
            while let Some(s) = unsafe { read_tx_timestamp(fd) } { tx_ts.merge(s); }
        }
        if tx_ts == Stamps::default() { tx_missing += 1; continue; }

        // The reply to THIS query (matched by DNS id), with its RX timestamp.
        let wait_until = Instant::now() + reply_wait;
        let mut rx_ts = None;
        loop {
            let left = wait_until.saturating_duration_since(Instant::now());
            if left.is_zero() { break; }
            let mut pfd = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
            let pr = unsafe { libc::poll(&mut pfd, 1, left.as_millis().max(1) as i32) };
            if pr <= 0 { break; }
            // A later TX stamp of this packet (the hardware one) also wakes poll: keep it.
            if pfd.revents & libc::POLLERR != 0 {
                while let Some(s) = unsafe { read_tx_timestamp(fd) } { tx_ts.merge(s); }
            }
            match unsafe { recv_with_timestamp(fd, &mut rxbuf) } {
                Some((stamps, len)) if answers(&rxbuf[..len], sent_id) => { rx_ts = Some(stamps); break; }
                Some(_) => stale += 1, // reply to an earlier query, or not a DNS response
                None => {}
            }
        }
        while let Some(s) = unsafe { read_tx_timestamp(fd) } { tx_ts.merge(s); }
        match rx_ts {
            None => no_reply += 1,
            Some(rx) => match paired_rtt_ns(tx_ts, rx) {
                Some((ns, hw)) => { rtts_ns.push(ns); if hw { hw_samples += 1; } }
                None => unpaired += 1,
            },
        }
    }
    if !truncated { eprintln!("\r   {} queries sent            ", sent_total); }

    if rtts_ns.is_empty() {
        return Err(format!(
            "no timestamped round-trips captured out of {sent_total} sends \
             ({send_failed} refused by the socket, {tx_missing} missing a TX stamp, {no_reply} with no reply in {} ms, {stale} late or \
             foreign replies discarded, {unpaired} without a TX/RX stamp pair on one clock): check \
             the target is answering on this path and that the egress NIC supports SO_TIMESTAMPING",
            reply_wait.as_millis()
        ));
    }
    if no_reply * 5 > sent_total.max(1) {
        eprintln!("  note: {no_reply}/{sent_total} sends got no reply within {} ms \
                   (likely cache misses forwarded upstream: warm the cache for a clean wire figure)",
                   reply_wait.as_millis());
    }
    if stale > 0 {
        eprintln!("  note: {stale} late or foreign replies discarded (not paired with another query)");
    }
    rtts_ns.sort_unstable();
    let n = rtts_ns.len();
    let pct = |p: f64| rtts_ns[((n as f64 * p) as usize).min(n - 1)] as f64 / 1000.0;
    Ok(WireLatencyResult {
        samples: n,
        hw_samples,
        min_us: rtts_ns[0] as f64 / 1000.0,
        p50_us: pct(0.50),
        p95_us: pct(0.95),
        p99_us: pct(0.99),
        max_us: rtts_ns[n - 1] as f64 / 1000.0,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn response(id: u16) -> Vec<u8> {
        let mut m = vec![0u8; 12];
        m[..2].copy_from_slice(&id.to_be_bytes());
        m[2] = 0x81; // QR + RD
        m[3] = 0x80; // RA
        m
    }

    #[test]
    fn a_reply_to_an_earlier_query_is_not_paired_with_the_current_one() {
        assert!(answers(&response(41), 41));
        assert!(!answers(&response(40), 41));
    }

    #[test]
    fn a_query_echoed_back_is_not_a_reply() {
        let mut echo = response(41);
        echo[2] = 0x01; // QR clear
        assert!(!answers(&echo, 41));
        assert!(!answers(&[0u8; 4], 0));
    }

    #[test]
    fn the_hardware_tx_stamp_that_arrives_second_is_kept() {
        let mut tx = Stamps::default();
        tx.merge(Stamps { sw: 1_000, hw: 0 });      // first message: software
        tx.merge(Stamps { sw: 0, hw: 500_000 });    // second message: hardware
        tx.merge(Stamps { sw: 9, hw: 9 });          // nothing overwrites what is there
        assert_eq!(tx, Stamps { sw: 1_000, hw: 500_000 });
        assert_eq!(paired_rtt_ns(tx, Stamps { sw: 41_000, hw: 530_000 }), Some((30_000, true)));
    }

    #[test]
    fn a_round_trip_is_measured_on_one_clock() {
        // Both hardware stamps present: hardware pair.
        let tx = Stamps { sw: 1_000, hw: 500_000 };
        let rx = Stamps { sw: 41_000, hw: 530_000 };
        assert_eq!(paired_rtt_ns(tx, rx), Some((30_000, true)));
        // Hardware on one side only: the software pair, never hw - sw.
        let tx = Stamps { sw: 1_000, hw: 0 };
        let rx = Stamps { sw: 41_000, hw: 9_999_999 };
        assert_eq!(paired_rtt_ns(tx, rx), Some((40_000, false)));
        let tx = Stamps { sw: 0, hw: 500_000 };
        let rx = Stamps { sw: 41_000, hw: 0 };
        assert_eq!(paired_rtt_ns(tx, rx), None);
    }
}
