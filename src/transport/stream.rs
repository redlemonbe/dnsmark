//! One DNS client over a byte stream: TCP, or TLS for DoT.
//!
//! The connection is kept open and carries up to `window` queries at a time (RFC 7766
//! pipelining); replies are matched to their query by DNS id, so they may come back in any
//! order. A connection per query measured the target's accept path and the TCP handshake,
//! not its DNS service, and ignored `--max-outstanding`.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::time::Instant;

use crate::dns::parse_response;
use crate::query::QuerySource;
use crate::stats::{LocalStats, StatsCollector};

/// Window used when `--max-outstanding 0` asks for "unlimited". A stream never drops: with no
/// bound at all the backlog only moves into the socket buffers and every RTT measures it.
const UNLIMITED_WINDOW: usize = 1024;
/// Bytes of queries buffered before one write.
const WRITE_CHUNK: usize = 16 * 1024;
/// How often the worker folds its counters into the shared collector, and the longest it
/// goes without looking at the shutdown flag.
const TICK: Duration = Duration::from_millis(10);
/// After the run ends, how long a connection keeps collecting the replies still in flight.
const DRAIN_GRACE: Duration = Duration::from_secs(1);
/// Ids of expired queries kept, at least: a reply to one of them is late, not foreign. A
/// connection keeps four windows' worth when that is more (a whole window can expire at once).
const EXPIRED_KEPT: usize = 1024;

/// Printed once: the target hung up on a connection that still had queries in flight.
static HANGUP_WARNED: AtomicBool = AtomicBool::new(false);
/// Printed once: the target closed a connection without answering anything on it.
static REFUSED_WARNED: AtomicBool = AtomicBool::new(false);

/// What every connection of one run shares.
pub struct StreamRun {
    pub source: Arc<dyn QuerySource>,
    pub stats: Arc<StatsCollector>,
    pub shutdown: Arc<AtomicBool>,
    pub qps_per_client: Arc<AtomicU64>,
    /// How many clients share that rate.
    pub clients: usize,
    pub timeout: Duration,
    /// Queries in flight per connection (already resolved: never 0).
    pub window: usize,
    /// `--edns`: the advertised size of the OPT RR every query carries, `None` for no OPT.
    pub edns: Option<u16>,
}

impl StreamRun {
    /// `--max-outstanding` to a per-connection window.
    pub fn window_for(max_outstanding: usize) -> usize {
        if max_outstanding == 0 { UNLIMITED_WINDOW } else { max_outstanding }
    }
}

/// State of one client that outlives its connections.
pub struct StreamClient {
    id: u16,
    next_send: Instant,
    /// The rate `next_send` was last phased for.
    paced_at: u64,
    /// The interval that goes with `paced_at`: it was recomputed (a float division and a
    /// `Duration::from_secs_f64`) on every pass of the loop.
    interval: std::time::Duration,
    pub local: LocalStats,
    last_flush: Instant,
    /// Replies a connection delivered before the target closed it with queries still in
    /// flight: the next connections send no more than that many queries, then wait to be
    /// closed (`usize::MAX`: no such limit seen).
    cap: usize,
}

impl StreamClient {
    pub fn new() -> Self {
        let now = Instant::now();
        Self {
            id: rand::random(), next_send: now, paced_at: 0,
            interval: std::time::Duration::ZERO, local: LocalStats::new(),
            last_flush: now, cap: usize::MAX,
        }
    }
}

/// Why a connection stopped.
#[derive(Debug, PartialEq, Eq)]
pub enum StreamEnd {
    /// The run is over.
    Shutdown,
    /// The peer closed it, or it failed, after answering on it: the caller opens a new one.
    Lost,
    /// It was closed before a single reply came back on it (connection limit, refusal): the
    /// caller waits before trying again.
    Refused,
}

/// Queries sent on one connection and not answered yet, oldest first.
pub struct Pending {
    queue: VecDeque<(u16, Instant)>,
    expired: VecDeque<u16>,
    expired_kept: usize,
}

/// What a reply turned out to be.
#[derive(Debug, PartialEq, Eq)]
pub enum Reply {
    /// Answers a query in flight, sent at this instant.
    Answer(Instant),
    /// Answers a query that had already timed out: neither a completion nor an error.
    Late,
    /// Carries an id this connection is not waiting for.
    Foreign,
}

impl Pending {
    pub fn new(window: usize) -> Self {
        let expired_kept = EXPIRED_KEPT.max(window.saturating_mul(4)).min(65_536);
        Self { queue: VecDeque::with_capacity(window), expired: VecDeque::with_capacity(expired_kept), expired_kept }
    }

    pub fn len(&self) -> usize { self.queue.len() }
    pub fn is_empty(&self) -> bool { self.queue.is_empty() }

    pub fn sent(&mut self, id: u16, at: Instant) { self.queue.push_back((id, at)); }

    /// Deadline of the oldest query in flight.
    pub fn oldest(&self) -> Option<Instant> { self.queue.front().map(|&(_, t)| t) }

    pub fn reply(&mut self, id: u16) -> Reply {
        if let Some(pos) = self.queue.iter().position(|&(i, _)| i == id) {
            let (_, at) = self.queue.remove(pos).expect("position is in range");
            return Reply::Answer(at);
        }
        if self.expired.contains(&id) { Reply::Late } else { Reply::Foreign }
    }

    /// Drop the queries sent before `cutoff`; returns how many.
    pub fn expire(&mut self, cutoff: Instant) -> u64 {
        let mut n = 0;
        while let Some(&(id, at)) = self.queue.front() {
            if at > cutoff { break; }
            self.queue.pop_front();
            if self.expired.len() == self.expired_kept { self.expired.pop_front(); }
            self.expired.push_back(id);
            n += 1;
        }
        n
    }
}

/// Queries a connection may have in flight after `answered` replies came back on it: one,
/// then one more for every reply, up to `--max-outstanding`. A target that accepts a
/// connection only to close it (per-client connection limit) then costs one query per
/// attempt, not a window of them.
fn connection_window(answered: usize, max: usize) -> usize {
    (answered + 1).min(max)
}

/// How long a connection that has used its learnt budget waits to be closed before the budget
/// is declared wrong.
const CLOSE_GRACE: Duration = Duration::from_millis(50);

/// Run queries over `stream` until the run ends or the connection is lost.
pub async fn drive<S>(stream: S, client: &mut StreamClient, run: &StreamRun) -> StreamEnd
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let (mut rd, mut wr) = tokio::io::split(stream);
    let mut pending = Pending::new(run.window);
    // Room for one maximal message (2-byte length + 65,535 bytes) whatever is already buffered.
    let mut rbuf = vec![0u8; 2 * (2 + 65_535)];
    let mut have = 0usize;
    let mut wbuf: Vec<u8> = Vec::with_capacity(WRITE_CHUNK + 600);
    let mut drain_until: Option<Instant> = None;
    // Replies received on THIS connection. Its window opens with them (`connection_window`).
    let mut answered = 0usize;
    // Queries sent on this connection, against the budget learnt from earlier ones
    // (`StreamClient::cap`): a target that closes every connection after N replies gets N
    // queries per connection instead of losing whatever was in flight each time.
    let mut sent_here = 0usize;
    let mut budget_spent_at: Option<Instant> = None;

    let end = loop {
        let now = Instant::now();
        if drain_until.is_none() && run.shutdown.load(Ordering::Relaxed) {
            drain_until = Some(now + run.timeout.min(DRAIN_GRACE));
        }
        if let Some(deadline) = drain_until {
            if pending.is_empty() || now >= deadline { break StreamEnd::Shutdown; }
        }

        // Send: as many queries as the window and the schedule allow.
        let qps = run.qps_per_client.load(Ordering::Relaxed);
        // A new rate, or the first one: this client takes its own place in the interval, so
        // that the clients of a slow run do not all send at the same instant.
        if qps != client.paced_at {
            client.paced_at = qps;
            client.interval = super::send_interval(qps, run.clients);
            client.next_send = Instant::now() + client.interval.mul_f64(rand::random::<f64>());
        }
        let interval = client.interval;
        let mut more_to_send = false;
        let window = connection_window(answered, run.window);
        if sent_here >= client.cap && pending.is_empty() {
            // Budget used and everything answered: the target should close now. If it does
            // not, the limit was a one-off failure, not its policy.
            match budget_spent_at {
                None => budget_spent_at = Some(now),
                Some(t) if now.duration_since(t) >= CLOSE_GRACE => {
                    client.cap = usize::MAX;
                    budget_spent_at = None;
                }
                Some(_) => {}
            }
        }
        if drain_until.is_none() {
            while pending.len() < window && sent_here < client.cap {
                if wbuf.len() >= WRITE_CHUNK { more_to_send = true; break; }
                if qps > 0 {
                    if client.next_send > now { break; }
                    client.next_send += interval;
                    // Far behind (slow target): do not burst to catch up.
                    if now.duration_since(client.next_send) > Duration::from_millis(100) {
                        client.next_send = now;
                    }
                }
                let entry = run.source.next();
                // Straight into the write buffer, behind the RFC 1035 4.2.2 length: the query
                // used to be built in a buffer of its own and then copied in here.
                let at = wbuf.len();
                wbuf.extend_from_slice(&[0, 0]);
                crate::dns::build_query_into(&mut wbuf, client.id, &entry.name, entry.qtype, run.edns);
                let qlen = (wbuf.len() - at - 2) as u16;
                wbuf[at..at + 2].copy_from_slice(&qlen.to_be_bytes());
                pending.sent(client.id, now);
                run.stats.inc_in_flight();
                client.id = client.id.wrapping_add(1);
                client.local.inc_sent();
                sent_here += 1;
            }
        }
        if !wbuf.is_empty() {
            // Flush too: over TLS, write_all can return with ciphertext still buffered.
            let write = async { wr.write_all(&wbuf).await?; wr.flush().await };
            match tokio::time::timeout(run.timeout, write).await {
                Ok(Ok(())) => wbuf.clear(),
                _ => break if answered == 0 { StreamEnd::Refused } else { StreamEnd::Lost },
            }
        }

        // Wait for bytes, for the next send slot, or for the oldest query to time out.
        let mut wake = now + TICK;
        if more_to_send { wake = now; }
        if let Some(t) = budget_spent_at { wake = wake.min(t + CLOSE_GRACE); }
        if qps > 0 && drain_until.is_none() && pending.len() < window && sent_here < client.cap {
            wake = wake.min(client.next_send);
        }
        if let Some(sent_at) = pending.oldest() { wake = wake.min(sent_at + run.timeout); }
        tokio::select! {
            biased;
            r = rd.read(&mut rbuf[have..]) => match r {
                Ok(0) | Err(_) => break if answered == 0 { StreamEnd::Refused } else { StreamEnd::Lost },
                Ok(n) => have += n,
            },
            _ = tokio::time::sleep_until(wake) => {}
        }

        // Every complete message in the buffer.
        let arrived = Instant::now();
        let mut off = 0usize;
        while have - off >= 2 {
            let len = u16::from_be_bytes([rbuf[off], rbuf[off + 1]]) as usize;
            if have - off - 2 < len { break; }
            match parse_response(&rbuf[off + 2..off + 2 + len]) {
                Some(resp) => match pending.reply(resp.id) {
                    Reply::Answer(sent_at) => {
                        answered += 1;
                        run.stats.dec_in_flight(1);
                        client.local.record_response(
                            resp.rcode, arrived.duration_since(sent_at).as_micros() as u64);
                    }
                    Reply::Late => {}
                    Reply::Foreign => client.local.inc_error(),
                },
                None => client.local.inc_error(),
            }
            off += 2 + len;
        }
        if off > 0 {
            rbuf.copy_within(off..have, 0);
            have -= off;
        }

        if let Some(cutoff) = arrived.checked_sub(run.timeout) {
            let expired = pending.expire(cutoff);
            run.stats.dec_in_flight(expired);
            client.local.add_timeouts(expired);
        }
        if arrived.duration_since(client.last_flush) >= TICK {
            client.local.flush(&run.stats);
            client.last_flush = arrived;
        }
    };

    match end {
        // The grace period ran out. Only a query past its own deadline timed out; the others
        // are queries the run ended under - they stay in `sent`, so they count as lost, but
        // calling them timeouts made a target slower than the grace period (`-t 3000` against
        // a one-second grace) look as though it had stopped answering.
        StreamEnd::Shutdown => {
            let now = Instant::now();
            let past_deadline = now.checked_sub(run.timeout).map(|cutoff| pending.expire(cutoff)).unwrap_or(0);
            client.local.add_timeouts(past_deadline);
            run.stats.dec_in_flight(past_deadline + pending.len() as u64);
        }
        // The connection went away under them: these were not answered and never will be.
        StreamEnd::Lost | StreamEnd::Refused => {
            if end == StreamEnd::Refused {
                if !REFUSED_WARNED.swap(true, Ordering::Relaxed) {
                    eprintln!(
                        "[dnsmark] warning: the target closed a connection without answering on it; \
                         each such attempt counts as one error. It may limit the connections of one \
                         client: lower -c.");
                }
            } else if !pending.is_empty() && !HANGUP_WARNED.swap(true, Ordering::Relaxed) {
                eprintln!(
                    "[dnsmark] warning: the target closed a connection with {} queries in flight; \
                     they are counted as errors, and this client now sends it no more queries per \
                     connection than that one answered ({}). If the target does not pipeline at \
                     all, use --max-outstanding 1.", pending.len(), answered);
            }
            if !pending.is_empty() && answered > 0 { client.cap = client.cap.min(answered); }
            client.local.inc_errors(pending.len() as u64);
            run.stats.dec_in_flight(pending.len() as u64);
        }
    }
    client.local.flush(&run.stats);
    end
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replies_are_matched_by_id_in_any_order() {
        let t = Instant::now();
        let mut p = Pending::new(4);
        p.sent(10, t);
        p.sent(11, t + Duration::from_millis(1));
        p.sent(12, t + Duration::from_millis(2));
        assert_eq!(p.reply(12), Reply::Answer(t + Duration::from_millis(2)));
        assert_eq!(p.reply(10), Reply::Answer(t));
        assert_eq!(p.len(), 1);
        assert_eq!(p.oldest(), Some(t + Duration::from_millis(1)));
    }

    #[test]
    fn a_reply_is_counted_once() {
        let t = Instant::now();
        let mut p = Pending::new(4);
        p.sent(7, t);
        assert_eq!(p.reply(7), Reply::Answer(t));
        assert_eq!(p.reply(7), Reply::Foreign);
    }

    #[test]
    fn a_reply_to_a_timed_out_query_is_late_not_foreign() {
        let t = Instant::now();
        let mut p = Pending::new(4);
        p.sent(1, t);
        p.sent(2, t + Duration::from_secs(5));
        assert_eq!(p.expire(t + Duration::from_secs(1)), 1);
        assert_eq!(p.len(), 1);
        assert_eq!(p.reply(1), Reply::Late);
        assert_eq!(p.reply(999), Reply::Foreign);
        assert_eq!(p.reply(2), Reply::Answer(t + Duration::from_secs(5)));
    }

    #[test]
    fn a_connection_opens_its_window_with_the_replies_it_gets() {
        assert_eq!(connection_window(0, 100), 1);
        assert_eq!(connection_window(1, 100), 2);
        assert_eq!(connection_window(50, 100), 51);
        assert_eq!(connection_window(5_000, 100), 100);
        assert_eq!(connection_window(0, 1), 1);
        assert_eq!(connection_window(7, 1), 1);
    }

    #[test]
    fn a_whole_window_that_times_out_is_still_remembered_as_late() {
        let t = Instant::now();
        let mut p = Pending::new(1024);
        for id in 0..1024u16 { p.sent(id, t); }
        assert_eq!(p.expire(t + Duration::from_secs(1)), 1024);
        for id in 0..1024u16 { assert_eq!(p.reply(id), Reply::Late, "id {id}"); }
    }

    #[test]
    fn unlimited_outstanding_still_bounds_a_stream() {
        assert_eq!(StreamRun::window_for(0), UNLIMITED_WINDOW);
        assert_eq!(StreamRun::window_for(1), 1);
        assert_eq!(StreamRun::window_for(100), 100);
    }
}
