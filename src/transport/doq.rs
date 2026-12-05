//! DNS over QUIC (RFC 9250): one query per bidirectional stream.
//!
//! A DoQ client keeps a QUIC connection open and opens one bidirectional stream per query:
//! it writes the 2-byte length prefix and the message, closes its side of the stream, and
//! reads the reply on the same stream (RFC 9250 4.2). So no reply has to be matched by DNS
//! id - the stream is the match - and `--max-outstanding` is the number of streams a
//! connection carries at a time.
//!
//! The QUIC stack is `quinn` over `rustls` (ring), the same stack Runbound serves DoQ with.
//! That is deliberate: a measurement then shows the server's datapath rather than the
//! difference between two QUIC implementations.

use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use quinn::rustls::pki_types::ServerName;
use tokio::task::JoinSet;
use tokio::time::Instant;

use super::stream::StreamRun;
use crate::dns::parse_response;
use crate::stats::LocalStats;

/// RFC 9250 4.1: the ALPN token a DoQ connection is negotiated with. A server that speaks
/// DoQ on this port but not this token refuses the handshake, which is the point: it says
/// so instead of carrying DNS over something else.
const ALPN_DOQ: &[u8] = b"doq";

/// RFC 9250 4.2.1: the DNS message id of a DoQ query is 0. One query per stream, so the id
/// identifies nothing and a non-zero id would only help an observer correlate queries.
const DOQ_MESSAGE_ID: u16 = 0;

/// How long a connection keeps collecting the replies still in flight after the run ends.
const DRAIN_GRACE: Duration = Duration::from_secs(1);

/// Longest a worker goes without looking at the shutdown flag or folding its counters.
const TICK: Duration = Duration::from_millis(10);

/// Printed once: why a DoQ connection could not be opened.
static CONNECT_WARNED: AtomicBool = AtomicBool::new(false);
/// Printed once: the target closed a connection that still had queries on it.
static CLOSE_WARNED: AtomicBool = AtomicBool::new(false);
/// Connections established over the run, and connections the target or the network ended
/// while the run was still going: a figure read without them can be the handshake rate of a
/// target that drops its connections, not its DNS service.
static HANDSHAKES: AtomicU64 = AtomicU64::new(0);
static CONNECTIONS_LOST: AtomicU64 = AtomicU64::new(0);
/// Queries that never got a stream within `-t`: the target allows fewer concurrent streams
/// than the window, so they waited here and the target never saw them.
static CREDIT_STALLS: AtomicU64 = AtomicU64::new(0);
/// Printed once: the target's stream credit is below `--max-outstanding`.
static CREDIT_WARNED: AtomicBool = AtomicBool::new(false);
/// Queries still inside their `-t` when the run ended: loss, not timeouts.
static CUT_SHORT: AtomicU64 = AtomicU64::new(0);

/// What the run did at the QUIC layer, for the report. `None` when no DoQ connection was
/// opened at all.
pub fn connection_summary() -> Option<String> {
    let opened = HANDSHAKES.load(Ordering::Relaxed);
    if opened == 0 { return None; }
    let lost = CONNECTIONS_LOST.load(Ordering::Relaxed);
    // Process-wide counters: a --compare or multi-NIC run adds every target up in one line.
    let mut s = format!(
        "DoQ: {opened} connection(s) established, {lost} ended by the target or the network \
         during the run (1-RTT handshakes; dnsmark does not resume a session, so no 0-RTT)"
    );
    let stalls = CREDIT_STALLS.load(Ordering::Relaxed);
    if stalls > 0 {
        s.push_str(&format!(
            "\n       {stalls} quer(ies) never got a stream within -t (the target's stream \
             credit is below --max-outstanding): counted as errors, not as timeouts, because \
             the target never saw them"));
    }
    let cut = CUT_SHORT.load(Ordering::Relaxed);
    if cut > 0 {
        s.push_str(&format!(
            "\n       {cut} quer(ies) were still inside -t when the run ended: counted as \
             loss, not as timeouts"));
    }
    Some(s)
}

/// Why one query on its own stream did not come back.
#[derive(Debug, PartialEq, Eq)]
enum QueryFailure {
    /// No reply within `-t`.
    Timeout,
    /// The connection went away, or refused another stream.
    Connection,
    /// A reply arrived but is not a DNS response (short, truncated prefix, QR clear), or
    /// the stream carried something RFC 9250 forbids (more than one message, a frame that
    /// does not match its own prefix, an id other than 0).
    Malformed,
    /// The stream never opened within `-t`: the query waited on this side for the target's
    /// stream credit, so it is an error here and not a timeout of the target.
    Credit,
}

/// The ALPN and certificate policy of a DoQ client.
fn client_config(insecure: bool) -> anyhow::Result<quinn::ClientConfig> {
    // quinn re-exports the rustls it was built against, and that is the one used here. The
    // lock file resolves a single rustls (0.23), shared with DoT; two of them would be a
    // type error at build time, not a silent fallback.
    let provider = Arc::new(quinn::rustls::crypto::ring::default_provider());
    // QUIC is TLS 1.3 only (RFC 9001).
    let builder = quinn::rustls::ClientConfig::builder_with_provider(provider.clone())
        .with_protocol_versions(&[&quinn::rustls::version::TLS13])
        .context("TLS 1.3 for QUIC")?;
    let mut crypto = if insecure {
        builder
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(insecure::AcceptAnyCertificate(provider)))
            .with_no_client_auth()
    } else {
        let mut roots = quinn::rustls::RootCertStore::empty();
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        builder.with_root_certificates(roots).with_no_client_auth()
    };
    crypto.alpn_protocols = vec![ALPN_DOQ.to_vec()];
    let suite = quinn::crypto::rustls::QuicClientConfig::try_from(crypto)
        .context("QUIC needs a TLS 1.3 cipher suite")?;
    let mut config = quinn::ClientConfig::new(Arc::new(suite));
    let mut transport = quinn::TransportConfig::default();
    // The run ends the connection, not an idle timer: a paced run can be idle for a while.
    transport.max_idle_timeout(Some(Duration::from_secs(60).try_into().expect("60 s fits")));
    transport.keep_alive_interval(Some(Duration::from_secs(5)));
    config.transport_config(Arc::new(transport));
    Ok(config)
}

/// `--tls-insecure` for QUIC: the same policy as DoT, against quinn's rustls.
mod insecure {
    use std::sync::Arc;

    use quinn::rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
    use quinn::rustls::crypto::CryptoProvider;
    use quinn::rustls::pki_types::{CertificateDer, ServerName, UnixTime};

    /// Accept whatever certificate the target presents (a lab resolver, a self-signed
    /// certificate). The handshake signatures are still checked.
    #[derive(Debug)]
    pub struct AcceptAnyCertificate(pub Arc<CryptoProvider>);

    impl ServerCertVerifier for AcceptAnyCertificate {
        fn verify_server_cert(
            &self,
            _end_entity: &CertificateDer<'_>,
            _intermediates: &[CertificateDer<'_>],
            _server_name: &ServerName<'_>,
            _ocsp_response: &[u8],
            _now: UnixTime,
        ) -> Result<ServerCertVerified, quinn::rustls::Error> {
            Ok(ServerCertVerified::assertion())
        }

        fn verify_tls12_signature(
            &self,
            message: &[u8],
            cert: &CertificateDer<'_>,
            dss: &quinn::rustls::DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, quinn::rustls::Error> {
            quinn::rustls::crypto::verify_tls12_signature(message, cert, dss, &self.0.signature_verification_algorithms)
        }

        fn verify_tls13_signature(
            &self,
            message: &[u8],
            cert: &CertificateDer<'_>,
            dss: &quinn::rustls::DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, quinn::rustls::Error> {
            quinn::rustls::crypto::verify_tls13_signature(message, cert, dss, &self.0.signature_verification_algorithms)
        }

        fn supported_verify_schemes(&self) -> Vec<quinn::rustls::SignatureScheme> {
            self.0.signature_verification_algorithms.supported_schemes()
        }
    }
}

/// One query, on its own bidirectional stream. Returns the response code and the round trip
/// in microseconds, measured from just before the stream is opened.
async fn one_query(conn: quinn::Connection, wire: Vec<u8>, timeout: Duration) -> (Result<u8, QueryFailure>, u64) {
    let started = Instant::now();
    // The stream is opened under its own clock. When the target allows fewer concurrent
    // streams than the window, this is where a query waits, and a query that never got a
    // stream never reached the target: calling that a timeout would blame the target for a
    // queue on this side.
    let (mut send, mut recv) = match tokio::time::timeout(timeout, conn.open_bi()).await {
        Ok(Ok(pair)) => pair,
        Ok(Err(_)) => return (Err(QueryFailure::Connection), elapsed_us(started)),
        Err(_) => return (Err(stalled(timeout)), elapsed_us(started)),
    };
    // What is left of -t once the stream is open: the deadline belongs to the query, so a
    // long wait for credit buys no extra time from the target.
    let left = timeout.saturating_sub(started.elapsed());
    if left.is_zero() { return (Err(stalled(timeout)), elapsed_us(started)); }
    let exchange = async {
        // `wire` already carries its RFC 9250 4.2 length prefix, written by the caller.
        send.write_all(&wire).await.map_err(|_| QueryFailure::Connection)?;
        // The client closes its side: the server knows the query is complete without
        // waiting for anything else.
        send.finish().map_err(|_| QueryFailure::Connection)?;
        // RFC 9250 4.2: one message per stream, behind its 2-byte prefix. A frame longer
        // than a DNS message can be, or one that does not match its own prefix, is a
        // malformed answer and not a connection error: that difference decides whether the
        // report blames the target's wire format or its connection.
        let bytes = match recv.read_to_end(2 + 65_535).await {
            Ok(b) => b,
            Err(e) => return Err(match e {
                quinn::ReadToEndError::TooLong => QueryFailure::Malformed,
                _ => QueryFailure::Connection,
            }),
        };
        frame_response(&bytes)
    };
    let outcome = match tokio::time::timeout(left, exchange).await {
        Ok(result) => result,
        Err(_) => Err(QueryFailure::Timeout),
    };
    (outcome, elapsed_us(started))
}

/// The one frame RFC 9250 allows on a stream: a 2-byte length, then exactly that many bytes
/// of DNS message, whose id is the query's 0. Anything else is a malformed answer, and not a
/// connection error: the difference decides what the report blames.
fn frame_response(bytes: &[u8]) -> Result<u8, QueryFailure> {
    if bytes.len() < 2 { return Err(QueryFailure::Malformed); }
    let len = u16::from_be_bytes([bytes[0], bytes[1]]) as usize;
    // Trailing bytes mean a second answer on the stream (RFC 9250 4.2 forbids it); fewer
    // bytes than the prefix claims mean a truncated one.
    if bytes.len() != 2 + len { return Err(QueryFailure::Malformed); }
    let info = parse_response(&bytes[2..2 + len]).ok_or(QueryFailure::Malformed)?;
    // RFC 9250 4.2.1: the answer carries the query's id, which is 0.
    if info.id != 0 { return Err(QueryFailure::Malformed); }
    Ok(info.rcode)
}

/// Round trip so far, in microseconds, never 0 (a 0 would read as no measurement).
fn elapsed_us(started: Instant) -> u64 {
    started.elapsed().as_micros().max(1) as u64
}

/// A query that never got a stream: count it, and say once what it means.
fn stalled(timeout: Duration) -> QueryFailure {
    CREDIT_STALLS.fetch_add(1, Ordering::Relaxed);
    if !CREDIT_WARNED.swap(true, Ordering::Relaxed) {
        eprintln!(
            "[dnsmark] warning: a DoQ query waited its whole {} ms timeout for a stream: the \
             target allows fewer concurrent streams than --max-outstanding. Those count as \
             errors, not as timeouts, because the target never saw them. Lower \
             --max-outstanding.",
            timeout.as_millis());
    }
    QueryFailure::Credit
}

/// Account for one finished query, wherever it is joined: in the select, when the connection
/// ends, or when the run does. One place, so a query is counted once and never dropped.
fn record_join(
    joined: Result<(Result<u8, QueryFailure>, u64), tokio::task::JoinError>,
    client: &mut DoqClient,
    answered: &mut u64,
) {
    match joined {
        Ok((Ok(rcode), rtt_us)) => {
            client.local.record_response(rcode, rtt_us);
            *answered += 1;
        }
        // A query that got no reply is a loss, never a latency sample.
        Ok((Err(QueryFailure::Timeout), _)) => client.local.add_timeouts(1),
        Ok((Err(_), _)) => client.local.inc_error(),
        // The task itself failed (panic, abort): count it, do not lose it.
        Err(_) => client.local.inc_error(),
    }
}

/// Why a connection stopped carrying queries.
#[derive(PartialEq, Eq)]
enum ConnEnd {
    /// The run is over.
    Shutdown,
    /// The connection ended; the caller opens another one.
    Lost,
}

/// State of one DoQ client that outlives its connections.
struct DoqClient {
    local: LocalStats,
    next_send: Instant,
    /// The rate `next_send` was last phased for.
    paced_at: u64,
    /// The interval that goes with `paced_at`, rather than recomputed every pass.
    interval: Duration,
    last_flush: Instant,
}

/// Send queries on `conn` until the run ends or the connection goes away.
async fn drive_connection(conn: quinn::Connection, client: &mut DoqClient, run: &StreamRun) -> ConnEnd {
    let mut inflight: JoinSet<(Result<u8, QueryFailure>, u64)> = JoinSet::new();
    let mut answered_here = 0u64;
    // Set once, when the run ends: the instant the grace for the replies still in flight
    // runs out. Derived from the current iteration instead, every arriving reply started the
    // grace over again and the drain could last as long as the target kept answering.
    let mut drain_until: Option<Instant> = None;

    let end = loop {
        let now = Instant::now();
        if drain_until.is_none() && run.shutdown.load(Ordering::Relaxed) {
            drain_until = Some(now + DRAIN_GRACE.min(run.timeout));
        }
        let draining = drain_until.is_some();
        if draining && inflight.is_empty() { break ConnEnd::Shutdown; }

        // The rate of the whole run, shared between its clients.
        let qps = run.qps_per_client.load(Ordering::Relaxed);
        if qps != client.paced_at {
            client.paced_at = qps;
            client.interval = super::send_interval(qps, run.clients);
            client.next_send = now + client.interval.mul_f64(rand::random::<f64>());
        }
        let interval = client.interval;

        // Send while the window and the schedule allow it. `open_bi` inside the task waits
        // if the server's own stream limit is lower than the window: the queries then queue
        // here instead of being refused.
        while !draining && inflight.len() < run.window {
            if qps > 0 {
                if client.next_send > now { break; }
                client.next_send += interval;
                // Far behind (a slow target): do not burst to catch up.
                if now.duration_since(client.next_send) > Duration::from_millis(100) {
                    client.next_send = now;
                }
            }
            let entry = run.source.next();
            // Framed here, in one buffer: two bytes of length, then the query written
            // straight behind them (RFC 9250 4.2).
            let mut wire = Vec::with_capacity(2 + 512);
            wire.extend_from_slice(&[0, 0]);
            crate::dns::build_query_into(&mut wire, DOQ_MESSAGE_ID, &entry.name, entry.qtype, run.edns);
            let qlen = (wire.len() - 2) as u16;
            wire[0..2].copy_from_slice(&qlen.to_be_bytes());
            client.local.inc_sent();
            run.stats.inc_in_flight();
            inflight.spawn(one_query(conn.clone(), wire, run.timeout));
        }

        // Collect what came back; wake up for the next send, the next tick, or the end of
        // the connection.
        let wake = if let Some(deadline) = drain_until {
            deadline
        } else if qps > 0 && inflight.len() < run.window {
            client.next_send.min(now + TICK)
        } else {
            now + TICK
        };
        tokio::select! {
            biased;
            Some(joined) = inflight.join_next() => {
                run.stats.dec_in_flight(1);
                record_join(joined, client, &mut answered_here);
            }
            _ = conn.closed(), if !draining => {
                // Replies that already came back are real answers: a finished task still
                // counts in JoinSet::len and abort_all does not cancel it, so taking those
                // first is what keeps them out of the error count, with their latency.
                while let Some(joined) = inflight.try_join_next() {
                    run.stats.dec_in_flight(1);
                    record_join(joined, client, &mut answered_here);
                }
                // The rest was on the connection and will not be answered.
                let lost = inflight.len() as u64;
                inflight.abort_all();
                while inflight.join_next().await.is_some() {}
                run.stats.dec_in_flight(lost);
                if lost > 0 {
                    client.local.inc_errors(lost);
                    if !CLOSE_WARNED.swap(true, Ordering::Relaxed) {
                        eprintln!(
                            "[dnsmark] warning: the target ended a DoQ connection with {lost} \
                             quer(ies) still on it ({}). They count as errors; lower -c or \
                             --max-outstanding if the target limits them.",
                            conn.close_reason().map(|r| r.to_string()).unwrap_or_else(|| "no reason given".into()));
                    }
                }
                CONNECTIONS_LOST.fetch_add(1, Ordering::Relaxed);
                break ConnEnd::Lost;
            }
            _ = tokio::time::sleep_until(wake) => {}
        }

        if client.last_flush.elapsed() >= TICK {
            client.local.flush(&run.stats);
            client.last_flush = Instant::now();
        }
        if drain_until.is_some_and(|deadline| Instant::now() >= deadline) {
            // Grace over. Take the replies that did come back, then stop. What is still open
            // has not reached -t (a query past its own deadline finishes as a timeout and is
            // joined above), so it is loss the end of the run cut short and not a timeout of
            // the target: the DoQ line of the report says how many.
            while let Some(joined) = inflight.try_join_next() {
                run.stats.dec_in_flight(1);
                record_join(joined, client, &mut answered_here);
            }
            let cut = inflight.len() as u64;
            inflight.abort_all();
            while inflight.join_next().await.is_some() {}
            run.stats.dec_in_flight(cut);
            CUT_SHORT.fetch_add(cut, Ordering::Relaxed);
            break ConnEnd::Shutdown;
        }
    };
    client.local.flush(&run.stats);
    // A target that accepts a connection and closes it without answering anything would
    // otherwise be handshaked again at the speed of the RTT: that is a flood of handshakes,
    // not a DNS measurement. Back off the way a failed handshake does.
    if end == ConnEnd::Lost && answered_here == 0 && !run.shutdown.load(Ordering::Relaxed) {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    end
}

/// One DoQ client: a QUIC connection on its own UDP socket (so its own source port, which
/// is what spreads the replies over the target's and the generator's receive queues),
/// reopened when the target ends it.
pub async fn run_doq_worker(server_addr: SocketAddr, run: StreamRun, server_name: String, insecure: bool) {
    let config = match client_config(insecure) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("[dnsmark] DoQ: cannot build the QUIC client: {e:#}");
            run.stats.inc_error();
            return;
        }
    };
    let bind: SocketAddr = match server_addr {
        SocketAddr::V4(_) => (Ipv4Addr::UNSPECIFIED, 0).into(),
        SocketAddr::V6(_) => (Ipv6Addr::UNSPECIFIED, 0).into(),
    };
    let mut endpoint = match quinn::Endpoint::client(bind) {
        Ok(e) => e,
        Err(e) => {
            eprintln!("[dnsmark] DoQ: cannot open a UDP socket for QUIC: {e}");
            run.stats.inc_error();
            return;
        }
    };
    endpoint.set_default_client_config(config);
    // rustls wants a name for the certificate; an IP target gives an IP name, which only a
    // certificate with that address in its SANs satisfies (or --tls-insecure).
    if ServerName::try_from(server_name.as_str()).is_err() {
        eprintln!("[dnsmark] DoQ: invalid server name '{server_name}'");
        run.stats.inc_error();
        return;
    }

    let mut client = DoqClient {
        local: LocalStats::new(),
        next_send: Instant::now(),
        paced_at: 0,
        interval: Duration::ZERO,
        last_flush: Instant::now(),
    };
    while !run.shutdown.load(Ordering::Relaxed) {
        let connecting = match endpoint.connect(server_addr, &server_name) {
            Ok(c) => c,
            Err(e) => {
                if !CONNECT_WARNED.swap(true, Ordering::Relaxed) {
                    eprintln!("[dnsmark] DoQ: cannot start a connection to {server_addr}: {e}");
                }
                run.stats.inc_error();
                return;
            }
        };
        let conn = match tokio::time::timeout(run.timeout, connecting).await {
            Ok(Ok(conn)) => conn,
            failed => {
                let why = match failed {
                    Ok(Err(e)) => e.to_string(),
                    _ => "timed out".to_string(),
                };
                if !CONNECT_WARNED.swap(true, Ordering::Relaxed) {
                    eprintln!(
                        "[dnsmark] warning: DoQ handshake with {server_addr} failed: {why}. Every \
                         failed connection counts as an error{}",
                        if insecure { "." } else { " (self-signed target: --tls-insecure)." });
                }
                run.stats.inc_error();
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }
        };
        HANDSHAKES.fetch_add(1, Ordering::Relaxed);
        if drive_connection(conn, &mut client, &run).await == ConnEnd::Shutdown { break; }
    }
    client.local.flush(&run.stats);
    // Bounded: by now the signal handlers are gone, so a CONNECTION_CLOSE that is never
    // acknowledged would hold the run open with only SIGKILL left to end it.
    let _ = tokio::time::timeout(Duration::from_secs(2), endpoint.wait_idle()).await;
}

#[cfg(test)]
mod frame_tests {
    use super::{frame_response, QueryFailure};

    /// A 12-byte header is a whole DNS response: QR set, rcode in the low nibble.
    fn answer(id: u16, rcode: u8) -> Vec<u8> {
        let mut m = vec![0u8; 12];
        m[0..2].copy_from_slice(&id.to_be_bytes());
        m[2..4].copy_from_slice(&(0x8180u16 | rcode as u16).to_be_bytes());
        m
    }

    fn framed(msg: &[u8]) -> Vec<u8> {
        let mut f = (msg.len() as u16).to_be_bytes().to_vec();
        f.extend_from_slice(msg);
        f
    }

    #[test]
    fn a_well_formed_doq_frame_yields_the_rcode_of_its_answer() {
        assert_eq!(frame_response(&framed(&answer(0, 3))), Ok(3));
        assert_eq!(frame_response(&framed(&answer(0, 0))), Ok(0));
    }

    #[test]
    fn a_second_answer_on_one_doq_stream_is_malformed() {
        let mut two = framed(&answer(0, 0));
        two.extend_from_slice(&framed(&answer(0, 0)));
        assert_eq!(frame_response(&two), Err(QueryFailure::Malformed));
    }

    #[test]
    fn a_doq_frame_that_disagrees_with_its_own_prefix_is_malformed() {
        let mut short = framed(&answer(0, 0));
        short.truncate(short.len() - 1);
        assert_eq!(frame_response(&short), Err(QueryFailure::Malformed));
        assert_eq!(frame_response(&[0]), Err(QueryFailure::Malformed));
        assert_eq!(frame_response(&[]), Err(QueryFailure::Malformed));
    }

    #[test]
    fn a_doq_answer_that_does_not_carry_the_querys_zero_id_is_malformed() {
        assert_eq!(frame_response(&framed(&answer(1, 0))), Err(QueryFailure::Malformed));
    }
}
