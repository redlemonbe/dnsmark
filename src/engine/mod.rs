pub mod compare;
pub mod multi_nic;
pub use multi_nic::run_multi_nic;
pub mod ramp;

use std::net::SocketAddr;
use std::sync::{
    atomic::{AtomicBool, AtomicU64, Ordering},
    Arc,
};
#[cfg(feature = "xdp")]
use std::sync::atomic::AtomicUsize;
use std::time::Instant;
use std::time::Duration;

use anyhow::Context;

use crate::config::{Config, Protocol};
use crate::query::{builtin::BuiltinQuerySource, file::FileQuerySource, random::RandomQuerySource, QuerySource, WireQueryPool};
use crate::stats::{oom_guard, StatsCollector, StatsSnapshot};

#[cfg(feature = "xdp")]
/// PHY-confirmed transmitted packet count for one interface. Prefers the driver
/// NIC-level counter (the truth on ixgbe AF_XDP zero-copy, where the netdev
/// tx_packets can report descriptors that never reached the wire); falls back to
/// the portable netdev counter when no NIC-level counter is exposed.
fn nic_wire_tx_packets(iface: &str) -> Option<u64> {
    if let Ok(out) = std::process::Command::new("ethtool").arg("-S").arg(iface).output() {
        if out.status.success() {
            let s = String::from_utf8_lossy(&out.stdout);
            for key in ["tx_pkts_nic", "port.tx_unicast", "tx_unicast"] {
                for line in s.lines() {
                    let l = line.trim();
                    if let Some(rest) = l.strip_prefix(key) {
                        let v = rest.trim_start_matches([':', ' ']).trim();
                        if let Some(tok) = v.split_whitespace().next() {
                            if let Ok(n) = tok.parse::<u64>() { return Some(n); }
                        }
                    }
                }
            }
        }
    }
    // No netdev tx_packets fallback on purpose: under AF_XDP zero-copy that counter
    // reports descriptors *submitted*, not transmitted on the wire — exactly the
    // fiction this guard exists to catch. Only PHY-level *_nic counters count.
    None
}

/// Replies that physically ARRIVED on `iface` = rx_packets + NIC ring-overflow drops.
///
/// This is the authoritative server reply rate on a dedicated benchmark link, in EVERY
/// mode. The subtlety the user flagged: in kernel-UDP at multi-Mpps the NIC ring overflows
/// (the softirq cannot drain it), so `rx_packets` alone under-counts — the dropped frames
/// land in `rx_missed_errors` (i40e) / `rx_fifo_errors` / `rx_over_errors`. Adding those
/// back recovers the true number of replies the server put on the wire (it equals the
/// SERVER's tx counter), without needing to read the remote server. In XDP the ring is
/// drained zero-copy so the drop counters stay ~0 and this equals rx_packets. Reads /sys
/// (portable, no ethtool parsing). rx_dropped is excluded (it also counts non-overflow drops).
#[cfg(feature = "xdp")]
fn nic_rx_packets(iface: &str) -> Option<u64> {
    let read = |f: &str| -> u64 {
        std::fs::read_to_string(format!("/sys/class/net/{iface}/statistics/{f}"))
            .ok().and_then(|s| s.trim().parse::<u64>().ok()).unwrap_or(0)
    };
    let pkts = std::fs::read_to_string(format!("/sys/class/net/{iface}/statistics/rx_packets"))
        .ok().and_then(|s| s.trim().parse::<u64>().ok())?;
    Some(pkts + read("rx_missed_errors") + read("rx_fifo_errors") + read("rx_over_errors"))
}

/// Frames the NIC on `iface` had to drop because its RX ring was full (i40e
/// `rx_missed_errors`, plus the fifo / overrun counters other drivers use). On the generator's
/// own NIC these are replies the server did send and the generator host could not take in.
#[cfg(feature = "xdp")]
fn nic_rx_drops(iface: &str) -> u64 {
    ["rx_missed_errors", "rx_fifo_errors", "rx_over_errors"].iter().map(|f| {
        std::fs::read_to_string(format!("/sys/class/net/{iface}/statistics/{f}"))
            .ok().and_then(|s| s.trim().parse::<u64>().ok()).unwrap_or(0)
    }).sum()
}

/// Frames actually received on `iface` (`/sys` rx_packets alone, no drop counters): the
/// frames `rx_bytes` accounts for.
#[cfg(feature = "xdp")]
fn nic_rx_frames(iface: &str) -> Option<u64> {
    std::fs::read_to_string(format!("/sys/class/net/{iface}/statistics/rx_packets"))
        .ok().and_then(|s| s.trim().parse::<u64>().ok())
}

/// Average reply size on the wire: bytes over the frames that carried them. `rx_bytes` does
/// not count frames the NIC dropped on ring overflow, so dividing it by `nic_rx_packets`
/// (which adds those drops back) shrank the size by the drop ratio — 37 B instead of 92.7 B
/// on an overflowing multi-NIC flood, hence a line-rate ceiling almost twice too high (#23).
#[cfg(feature = "xdp")]
fn reply_size(rx_bytes_delta: u64, rx_frames_delta: u64) -> Option<f64> {
    if rx_bytes_delta == 0 || rx_frames_delta == 0 { return None; }
    Some(rx_bytes_delta as f64 / rx_frames_delta as f64)
}

#[cfg(feature = "xdp")]
fn nic_rx_bytes(iface: &str) -> Option<u64> {
    std::fs::read_to_string(format!("/sys/class/net/{iface}/statistics/rx_bytes"))
        .ok().and_then(|s| s.trim().parse::<u64>().ok())
}

/// MAC-level unicast RX count from the NIC HARDWARE (`ethtool -S <iface>` `rx_unicast`).
/// Unlike the netdev `/sys` rx_packets, this counts frames the driver consumed via
/// **XDP_REDIRECT** too (on a bridged/virtio path the netdev counter misses them), so it
/// is the physical "replies that arrived in the card" — the correct, datapath-independent
/// throughput source for the ramp (no `sent` open-loop runaway, no XSK software under-count).
#[cfg(feature = "xdp")]
fn nic_rx_unicast(iface: &str) -> Option<u64> {
    let out = std::process::Command::new("ethtool").arg("-S").arg(iface).output().ok()?;
    if !out.status.success() { return None; }
    let s = String::from_utf8_lossy(&out.stdout);
    for line in s.lines() {
        let l = line.trim();
        // the port counter is "rx_unicast:"; skip "veb.rx_unicast" and per-queue variants.
        if let Some(rest) = l.strip_prefix("rx_unicast:") {
            if let Ok(n) = rest.trim().parse::<u64>() { return Some(n); }
        }
    }
    None
}

/// Resolve the egress/return NIC(s) for the configured server(s) — where queries leave
/// and replies come back. Used to read the authoritative rx counter in both modes.
#[cfg(feature = "xdp")]
fn return_ifaces(config: &Config) -> Vec<String> {
    let mut srvs = config.servers.clone();
    if srvs.is_empty() { srvs.push(config.server); }
    let mut ifs: Vec<String> = Vec::new();
    for srv in srvs {
        let i = crate::transport::xdp::iface_for_benchmark(srv);
        let i = crate::transport::xdp::parent_interface(&i).unwrap_or(i);
        if !ifs.contains(&i) { ifs.push(i); }
    }
    ifs
}

fn format_qps(n: u64) -> String {
    if n >= 1_000_000 {
        format!("{:.2}M", n as f64 / 1_000_000.0)
    } else if n >= 1_000 {
        format!("{:.1}K", n as f64 / 1_000.0)
    } else {
        format!("{}", n)
    }
}

/// `println!`, or `eprintln!` when stdout is reserved for machine-readable output.
macro_rules! say {
    ($json:expr, $($arg:tt)*) => {
        if $json { eprintln!($($arg)*) } else { println!($($arg)*) }
    };
}

/// True once `server` has answered `query` three times in a row, false after `within`.
fn answers(server: SocketAddr, query: &[u8], within: Duration) -> bool {
    let Ok(socket) = std::net::UdpSocket::bind(crate::transport::wildcard_for(&server)) else { return false };
    if socket.connect(server).is_err() || socket.set_read_timeout(Some(Duration::from_millis(100))).is_err() { return false; }
    let deadline = Instant::now() + within;
    let mut buf = [0u8; 512];
    let mut in_a_row = 0;
    while Instant::now() < deadline {
        let _ = socket.send(query);
        match socket.recv(&mut buf) {
            // Three answers in a row: one can get through while the queues are still coming up.
            Ok(n) if n >= 12 && buf[..2] == query[..2] => {
                in_a_row += 1;
                if in_a_row >= 3 { return true; }
                std::thread::sleep(Duration::from_millis(20));
                continue;
            }
            Ok(_) => {}
            // An ICMP error comes back at once: do not spin on it.
            Err(e) if e.kind() != std::io::ErrorKind::WouldBlock && e.kind() != std::io::ErrorKind::TimedOut => {
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(_) => {}
        }
        in_a_row = 0;
    }
    false
}

/// Resolves once `flag` is set.
async fn until_set(flag: Arc<AtomicBool>) {
    while !flag.load(Ordering::Relaxed) {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
}

pub async fn run(config: Arc<Config>) -> anyhow::Result<StatsSnapshot> {
    let shutdown = Arc::new(AtomicBool::new(false));
    let result = run_with_shutdown(config, shutdown.clone()).await;
    shutdown.store(true, Ordering::Relaxed);
    result
}

pub async fn run_with_shutdown(
    config: Arc<Config>,
    shutdown: Arc<AtomicBool>,
) -> anyhow::Result<StatsSnapshot> {
    let stats = Arc::new(StatsCollector::new());

    // Installed now, not when the run starts waiting: a SIGINT or SIGTERM during set-up or
    // warm-up must end the run through the normal path too, so that everything restored on
    // drop (CPU governor, XDP program, RSS table) is restored. SIGTERM used to kill the
    // process outright and leave every core on the `performance` governor.
    let mut sigint = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())
        .context("install SIGINT handler")?;
    let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .context("install SIGTERM handler")?;
    // A closed terminal or ssh session (SIGHUP) and SIGQUIT end the run the same way: what
    // was changed on the host for the run is put back.
    let mut sighup = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup())
        .context("install SIGHUP handler")?;
    let mut sigquit = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::quit())
        .context("install SIGQUIT handler")?;

    // OOM guard
    {
        let sd = shutdown.clone();
        tokio::spawn(oom_guard::run(sd));
    }

    // Build query source + pre-built wire pool (eliminates per-query allocation)
    let query_source: Arc<dyn QuerySource> = if config.random {
        Arc::new(RandomQuerySource::new(&config.random_domain, config.random_qtype))
    } else if let Some(path) = &config.query_file {
        Arc::new(FileQuerySource::load(path).context("load query file")?)
    } else {
        if !config.quiet {
            eprintln!("No corpus specified (-d) — using built-in 2000-domain corpus.");
        }
        Arc::new(BuiltinQuerySource::new())
    };
    let wire_pool = Arc::new(if config.random {
        // One never-repeated name per query, rewritten in place in the pre-built packet (#21).
        WireQueryPool::unique_names(&config.random_domain, config.random_qtype, config.edns_bufsize)
            .map_err(|e| anyhow::anyhow!(e)).context("build random query template")?
    } else {
        let pairs = query_source.all_wire_pairs();
        tracing::debug!(templates = pairs.len(), "pre-building wire query pool");
        let pool = WireQueryPool::from_pairs(&pairs, config.edns_bufsize).map_err(|e| anyhow::anyhow!(e)).context("build wire query pool")?;
        // Kernel UDP sends runs of equal-length queries as one segmented send (see udp.rs).
        if config.protocol == Protocol::Udp && !config.force_xdp && !config.no_gso { pool.grouped_by_length() } else { pool }
    });

    // Verify server reachable (UDP probe)
    let server_addr: SocketAddr = (config.server, config.port).into();
    if config.protocol == Protocol::Udp {
        let probe = tokio::net::UdpSocket::bind(crate::transport::wildcard_for(&server_addr))
            .await
            .context("bind probe socket")?;
        probe.connect(server_addr).await.context(format!(
            "server {}:{} is unreachable",
            config.server, config.port
        ))?;
    }

    // QPS per worker
    let initial_qps_per_worker = if config.ramp {
        ramp::START_QPS
    } else if config.qps > 0 {
        config.qps
    } else {
        0
    };
    let shared_qps = Arc::new(AtomicU64::new(initial_qps_per_worker));
    #[cfg(feature = "xdp")]
    let global_in_flight = Arc::new(AtomicUsize::new(0));

    // ── Try to activate XDP receive path ──────────────────────────────────
    //
    // xdp_active: holds the XdpHandle (keeps XDP program attached) plus the
    // shared in_flight map and global ID counter used by sender workers.
    // Keeping it alive until the function returns ensures the XDP program
    // stays attached for the entire benchmark run.

    // Lock-free in-flight table + global ID counter — used only when XDP is active.
    // Declared here so they outlive the spawn loop.
    #[cfg(feature = "xdp")]
    let xdp_in_flight = Arc::new(crate::transport::xdp::InFlight::new());

    // xdp_active = Some(XdpHandle) when XDP is running, None otherwise.
    // The handle must stay alive until after all workers finish.
    #[cfg(feature = "xdp")]
    let _xdp_handle: Option<crate::transport::xdp::XdpHandle>;

    #[cfg(feature = "xdp")]
    let use_xdp = if config.force_xdp && config.protocol == Protocol::Udp {
        use crate::transport::xdp;

        let iface = xdp::iface_for_benchmark(config.server);

        // What the per-queue workers send, and at which rate.
        xdp::set_unified_cfg(iface.clone(), xdp::UnifiedCfg {
            wire_pool:       wire_pool.clone(),
            qps_per_worker:  shared_qps.clone(),
            max_outstanding: config.max_outstanding,
            ramp:            config.ramp,
            quiet:           config.quiet,
            // Only `--random` carries a nonce to check against; with any other corpus
            // the flag has nothing to verify and the RX path stays untouched.
            verifier:        if config.verify {
                wire_pool.unique_nonce().map(|n| std::sync::Arc::new(crate::verify::ReplyVerifier::new(n)))
            } else {
                None
            },
            run_ifaces:      config.run_targets.iter().map(|&t| {
                let i = xdp::iface_for_benchmark(t);
                xdp::parent_interface(&i).unwrap_or(i)
            }).collect(),
        });

        match xdp::start_xdp_receive_path(
            &iface,
            config.server,
            config.port,
            xdp_in_flight.clone(),
            global_in_flight.clone(),
            stats.clone(),
            shutdown.clone(),
            Duration::from_millis(config.timeout_ms),
        ) {
            Ok(guard) => {
                if !config.quiet {
                    note!(config.json_output, "XDP receive path active (iface={iface})");
                }
                _xdp_handle = Some(guard);
                true
            }
            Err(e) => {
                _xdp_handle = None;
                // The attempt may have attached the program before it failed, and the NIC
                // restarts its queues when that is undone: a command chained right behind this
                // error (a kernel run, measured) lost its whole first window. Do not return
                // before the link answers again, or 1.5 s.
                let mut probe = vec![0u8; crate::query::MAX_QUERY];
                let len = wire_pool.write_with_index(0, 0x4d4b, &mut probe);
                probe.truncate(len);
                let _ = tokio::task::spawn_blocking(move || {
                    xdp::wait_until_link_answers(server_addr, &probe, Duration::from_millis(1500))
                }).await;
                let hint = xdp_cap_hint(&e);
                // --xdp was asked for explicitly: no silent fallback to kernel UDP.
                if hint.is_empty() {
                    return Err(anyhow::anyhow!("XDP unavailable: {e}"));
                }
                return Err(anyhow::anyhow!("XDP unavailable: {e}\n{hint}"));
            }
        }
    } else {
        _xdp_handle = None;
        if !config.quiet {
            note!(config.json_output, "XDP disabled — using UDP receive path (use --xdp to enable)");
        }
        false
    };

    #[cfg(not(feature = "xdp"))]
    let use_xdp = false;

    // ── Spawn workers ──────────────────────────────────────────────────────

    // Workers count from here. If the run is interrupted before the measurement window
    // opens (signal during warm-up), this is the window the summary reports: resetting the
    // counters then gave a summary of an empty window.
    let run_start = Instant::now();

    let mut handles = Vec::with_capacity(config.concurrent);

    // Closed-loop kernel UDP: for the run, the NIC's queue interrupts go next to THIS stack's
    // workers (see `irq.rs`). Not for the flood (its receive thread is not pinned) nor for
    // TCP / DoT (async tasks, not pinned): neither was measured.
    // --nic-queues: before the interrupts are placed (the driver hands them out again when the
    // count changes), and declared first so that it is undone last.
    let _queue_count = match config.nic_queues {
        Some(n) if !use_xdp && config.protocol == Protocol::Udp && config.max_outstanding > 0 => {
            let cores = crate::transport::worker_cpus().len().max(1);
            let workers = crate::transport::udp::worker_threads_for(config.concurrent, config.worker_threads, cores).min(cores);
            let set = crate::autodetect::iface_for_addr(config.server)
                .and_then(|iface| crate::irq::QueueCount::set(&iface, if n == 0 { workers } else { n }, config.quiet));
            if set.is_some() {
                // The link is back; wait until the target answers through it again.
                let mut probe = vec![0u8; crate::query::MAX_QUERY];
                let len = wire_pool.write_with_index(0, 0x4d4b, &mut probe);
                probe.truncate(len);
                let answered = tokio::task::spawn_blocking(move || answers(server_addr, &probe, Duration::from_secs(8)))
                    .await.unwrap_or(false);
                if !answered && !config.quiet {
                    eprintln!("[dnsmark] note: 8 s after the queue change the target does not answer yet; the run starts anyway.");
                }
            }
            set
        }
        _ => None,
    };
    let _irq_steering = if !use_xdp && config.protocol == Protocol::Udp
        && config.max_outstanding > 0 && !config.no_irq_steering
    {
        let all = crate::transport::worker_cpus();
        let threads = crate::transport::udp::worker_threads_for(
            config.concurrent, config.worker_threads, all.len().max(1)).min(all.len());
        let mine: Vec<usize> = (0..threads)
            .map(|t| all[(config.worker_core_offset + t) % all.len()])
            .collect();
        crate::autodetect::iface_for_addr(config.server)
            .and_then(|iface| crate::irq::IrqSteering::steer(&iface, &mine, config.quiet))
    } else {
        None
    };

    // Regular path. UDP: `concurrent` client sockets dealt over at most one worker thread per
    // usable core (#20). TCP / DoT: one async task per client.
    if !use_xdp && config.protocol == Protocol::Udp {
        let cores = crate::transport::worker_core_count();
        let threads = crate::transport::udp::worker_threads_for(
            config.concurrent, config.worker_threads, cores);
        if threads > cores {
            eprintln!(
                "[dnsmark] warning: -T {} exceeds the {} usable physical core(s): busy-polling \
                 worker threads will preempt each other and throughput will drop.",
                threads, cores
            );
        }
        if !config.quiet {
            note!(config.json_output, "UDP workers: {} client socket(s) on {} thread(s) ({} usable core(s))",
                config.concurrent, threads, cores);
        }
        // Closed loop: say before the run when the in-flight window is large enough for this
        // host's own NIC to drop replies (#25), rather than only count them afterwards.
        if !config.quiet && config.max_outstanding > 0 {
            if let Some(iface) = crate::autodetect::iface_for_addr(config.server) {
                if let Some((ring, queues)) = crate::autodetect::rx_ring(&iface) {
                    let in_flight = (config.concurrent * config.max_outstanding) as u64;
                    if crate::autodetect::window_may_overflow_rx(in_flight, ring, queues) {
                        eprintln!(
                            "[dnsmark] note: up to {in_flight} queries in flight ({} clients x {} \
                             outstanding) for {queues} RX queue(s) of {ring} descriptors on {iface}. \
                             Past about a quarter of that capacity this host's NIC drops some replies \
                             on its own RX ring (a fraction of a percent; reported as generator-side \
                             loss in the result). To avoid it: lower --max-outstanding, or enlarge the \
                             ring (ethtool -G {iface} rx 4096; costs throughput).",
                            config.concurrent, config.max_outstanding);
                    }
                }
            }
        }
        // With the queue interrupts placed, each worker's clients take source ports whose
        // replies arrive on the queues of that worker's own core (see `rss.rs`).
        let rss = _irq_steering.as_ref()
            .filter(|_| config.server.is_ipv4())
            .and_then(|s| crate::rss::RssMap::read(s.nic()))
            .map(Arc::new);
        // A worker is placed only on queues the table actually feeds; one with none (a table
        // that leaves queues out, more threads than cores) binds as usual.
        let places: Vec<Option<crate::rss::RxPlace>> = (0..threads).map(|t| {
            let (map, steering) = (rss.as_ref()?, _irq_steering.as_ref()?);
            let queues: Vec<u32> = steering.queues_of_worker(t).into_iter().filter(|&q| map.feeds(q)).collect();
            (!queues.is_empty()).then(|| crate::rss::RxPlace { map: map.clone(), queues })
        }).collect();
        let placed = places.iter().filter(|p| p.is_some()).count();
        if placed > 0 && !config.quiet {
            eprintln!("[dnsmark] source ports chosen so that each client's replies arrive on the NIC queue of its own worker core ({placed} of {threads} worker(s); RSS hash read from the NIC).");
        }
        for (t, rx_place) in places.into_iter().enumerate() {
            let n_sockets = crate::transport::udp::sockets_of_thread(config.concurrent, threads, t);
            handles.push(tokio::spawn(crate::transport::run_udp_worker(
                server_addr, wire_pool.clone(), stats.clone(), shutdown.clone(), config.timeout_ms,
                shared_qps.clone(), config.concurrent, !config.no_gso, config.verbose, config.worker_core_offset + t, n_sockets,
                config.max_outstanding, config.ramp, config.verify_unique, rx_place,
            )));
        }
    } else if !use_xdp {
        let window = crate::transport::stream::StreamRun::window_for(config.max_outstanding);
        if !config.quiet {
            note!(config.json_output, "{} clients: {} persistent connection(s), up to {} queries in flight on each{}",
                config.protocol.as_str(), config.concurrent, window,
                if config.protocol == Protocol::Doq { " (one bidirectional QUIC stream per query)" } else { "" });
        }
        for _ in 0..config.concurrent {
            let run = crate::transport::stream::StreamRun {
                source: query_source.clone(),
                stats: stats.clone(),
                shutdown: shutdown.clone(),
                qps_per_client: shared_qps.clone(),
                clients: config.concurrent,
                timeout: std::time::Duration::from_millis(config.timeout_ms),
                window,
                edns: config.edns_bufsize,
            };
            let handle = match config.protocol {
                Protocol::Tcp => tokio::spawn(crate::transport::run_tcp_worker(server_addr, run)),
                Protocol::Doq => tokio::spawn(crate::transport::run_doq_worker(
                    server_addr, run, config.server.to_string(), config.tls_insecure,
                )),
                _ => tokio::spawn(crate::transport::run_dot_worker(
                    server_addr, run, config.server.to_string(), config.tls_insecure,
                )),
            };
            handles.push(handle);
        }
    }

    // ── Ramp controller ────────────────────────────────────────────────────

    let ramp_done = Arc::new(tokio::sync::Notify::new());
    // NIC-verified peak served (the DSD "Capacity") exported from the ramp task, so the
    // final snapshot / multi-NIC breakdown can report the knee — not the ramp-up average.
    let ramp_peak = Arc::new(AtomicU64::new(0));

    // Return NIC(s) — the ramp reads the HARDWARE rx counter there to measure SERVED
    // throughput (physical replies in the card), the datapath-independent truth.
    #[cfg(feature = "xdp")]
    let ramp_ifs = if config.protocol == Protocol::Udp { return_ifaces(&config) } else { Vec::new() };
    #[cfg(not(feature = "xdp"))]
    let ramp_ifs: Vec<String> = Vec::new();

    // With --json, stdout carries the JSON document only: ramp progress goes to stderr.
    let json_out = config.json_output;
    let ramp_handle = if config.ramp {
        let st  = stats.clone();
        let sd  = shutdown.clone();
        let qps_arc  = shared_qps.clone();
        let notify = ramp_done.clone();
        let ifs = ramp_ifs.clone();
        let ramp_peak = ramp_peak.clone();
        let proto = config.protocol.clone();  // the knee label names the bound, which differs per transport
        Some(tokio::spawn(async move {
            let mut ctrl = ramp::RampController::new(use_xdp);
            let mut best_ok_served: u64 = 0;  // highest SERVED rate (NIC HW) that held the SLO
            let mut peak_served: u64 = 0;     // max SERVED rate (NIC HW) over all steps = ceiling
            // Set when a step had no NIC rx counter to read and fell back to the send counter.
            let mut served_is_sent = false;
            // Sum the HARDWARE rx_unicast across the return NIC(s); None if unavailable.
            #[cfg(feature = "xdp")]
            let rx_hw = || -> Option<u64> {
                if ifs.is_empty() { return None; }
                let mut t = 0u64; let mut any = false;
                for i in &ifs { if let Some(v) = nic_rx_unicast(i) { t += v; any = true; } }
                if any { Some(t) } else { None }
            };
            #[cfg(not(feature = "xdp"))]
            let rx_hw = || -> Option<u64> { let _ = &ifs; None };

            // Global pre-ramp prime: warm ARP/switch-FDB AND the server's cache over the WHOLE
            // query set before the first measured step. Without it the low-rate EXP steps run
            // first while the cache is cold — every domain a miss → slow upstream resolution
            // and drops — so they show seconds-scale tails and heavy loss that vanish once the
            // cache fills at higher (later) steps. Priming makes every step measure a warm
            // server. Discarded (cleared) before step 1. Override/skip via DNSMARK_RAMP_PRIME
            // (seconds; 0 = off).
            let prime_s = std::env::var("DNSMARK_RAMP_PRIME").ok()
                .and_then(|v| v.parse::<u64>().ok()).unwrap_or(5);
            if prime_s > 0 {
                let pw = ctrl.current_qps;
                qps_arc.store(pw, Ordering::Relaxed);
                tokio::time::sleep(std::time::Duration::from_secs(prime_s)).await;
                if sd.load(Ordering::Relaxed) { return; }
                let _ = st.ramp_step_latency(false); // discard prime-phase RTTs
            }
            loop {
                let per_worker = ctrl.current_qps;
                // Warm up AT the step's target rate — NOT a qps=0 flood. A flood builds a deep
                // in-flight backlog whose late replies land in the measurement window and poison
                // its p95/p99 (seconds-scale tails seen even at low offered rates) — and in the
                // gated closed loop it pins `outstanding` at the cap. Pacing the warm-up keeps
                // in-flight shallow, so after the histogram clear the window measures only
                // steady-state RTTs. The warm-up is also what reaches steady state before we read
                // the NIC HW served counter. (burst_completions was unused — dropped.)
                qps_arc.store(per_worker, Ordering::Relaxed);
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                if sd.load(Ordering::Relaxed) { break; }

                let _ = st.ramp_step_latency(false);   // drop warm-up RTTs, open a clean window
                let sent_w0 = st.sent.load(Ordering::Relaxed);
                let done_w0 = st.completed.load(Ordering::Relaxed);
                let rx0 = rx_hw();                     // NIC HW served at window start
                let t_w0 = Instant::now();
                tokio::time::sleep(std::time::Duration::from_secs(4)).await;
                if sd.load(Ordering::Relaxed) { break; }

                // Per-step latency for the 4 s paced window.
                let (p50, p95, p99, samples) = st.ramp_step_latency(true);
                let rx1 = rx_hw();
                // The window as it was, not the 4 s asked for: reading the NIC counter takes time.
                let secs = t_w0.elapsed().as_secs_f64().max(1e-3);
                let per_sec = |n: u64| (n as f64 / secs) as u64;
                let sent_w = st.sent.load(Ordering::Relaxed).saturating_sub(sent_w0);
                let done_w = st.completed.load(Ordering::Relaxed).saturating_sub(done_w0);
                // SERVED = physical replies counted in the card (rx_unicast delta). Falls back
                // to `sent` only if the HW counter is unavailable (non-XDP build / no ethtool).
                let served_qps = match (rx0, rx1) {
                    (Some(a), Some(b)) if b >= a => per_sec(b - a),
                    _ => { served_is_sent = true; per_sec(done_w) }
                };

                peak_served = peak_served.max(served_qps);
                let (new_qps, saturated) = ctrl.advance(served_qps, p50);
                // Auto SLO (relative to the measured floor) — advance() just refreshed it.
                if samples > 0 && p50 <= ctrl.threshold_us() { best_ok_served = best_ok_served.max(served_qps); }

                // Per-step methodology line: offered + SERVED (NIC HW) vs RTT percentiles, plus
                // the DSD's own phase/step progress so a human watching real-time output can
                // tell "narrowing normally" from "looks stuck" — bisection legitimately probes
                // both above and below the bracket midpoint each step, so the offered target
                // does not move monotonically even while converging correctly.
                say!(json_out, 
                    "Ramp step [{}]: offered {:>9} q/s | served {:>9} q/s | rtt-samples {:>8} | \
                     p50 {:.3} ms  p95 {:.3} ms  p99 {:.3} ms",
                    ctrl.progress(), per_sec(sent_w), served_qps, samples,
                    p50 as f64 / 1000.0, p95 as f64 / 1000.0, p99 as f64 / 1000.0,
                );

                if saturated {
                    // Export the NIC-verified peak (the "Capacity") for the final snapshot.
                    ramp_peak.store(peak_served, Ordering::Relaxed);
                    let floor_ms = ctrl.baseline_us as f64 / 1000.0;
                    let slo_ms   = ctrl.threshold_us() as f64 / 1000.0;
                    say!(json_out, "");
                    say!(json_out, "  Idle latency:  {:.3} ms   (floor — minimum p50 observed)", floor_ms);
                    // In --xdp the ramp is an open-loop firehose with a lossless zero-copy RX,
                    // so peak_served IS the server's raw ceiling ("max on the wire"). In
                    // kernel-UDP the ramp is a GATED closed loop (dnsperf-comparable, honest
                    // latency): the generator's kernel recv drops replies, which clogs the
                    // outstanding slots and caps the OFFERED rate well below the server's true
                    // capacity — so this figure is the closed-loop SLO knee, NOT the raw max.
                    if use_xdp {
                        if served_is_sent {
                            say!(json_out, "  Capacity:      {:>12}  (replies counted by dnsmark: this NIC exposes no rx_unicast counter)", format_qps(peak_served));
                        } else {
                            say!(json_out, "  Capacity:      {:>12}  (NIC-verified — max replies/s on the wire)", format_qps(peak_served));
                        }
                        say!(json_out, "  Within SLO:    {:>12}  (p50 stays under {:.2} ms at this rate)", format_qps(best_ok_served), slo_ms);
                    } else {
                        // What caps a kernel-UDP closed loop is the generator's recv path: dropped
                        // replies clog the outstanding slots. A stream transport drops nothing; what
                        // costs is the per-query work (a QUIC stream and its crypto for DoQ). Naming
                        // the wrong bound sends the reader after the wrong knob.
                        let bound = if proto == Protocol::Udp {
                            "kernel-recv bound"
                        } else {
                            "generator-bound, one stream per query"
                        };
                        // dnsperf has no QUIC transport, so there is nothing to compare a DoQ knee to.
                        let comparable = if proto == Protocol::Doq { "" } else { "; dnsperf-comparable" };
                        say!(json_out, "  Capacity:      {:>12}  (closed-loop knee — {}, NOT the server's raw max)", format_qps(peak_served), bound);
                        say!(json_out, "  Within SLO:    {:>12}  (p50 stays under {:.2} ms at this rate{})", format_qps(best_ok_served), slo_ms, comparable);
                    }
                    // Final bisection bracket: the knee is pinned between the highest sustained
                    // target and the lowest saturated one (within the 5 % convergence tolerance).
                    let (klo, khi) = ctrl.bracket();
                    // The bracket is in TARGET rates. Where the gate is latency-only (AF_XDP) the
                    // targets run far past what is ever served (83-86 M q/s asked of a 10 G link
                    // that carries 9.8 M): printing that as "the knee" is misleading.
                    if khi > klo && klo > peak_served.saturating_mul(5) / 4 {
                        say!(json_out, "  (offered-rate bracket [{} ; {}] is above anything served: the answer is Capacity)", klo, khi);
                    } else if khi > klo {
                        say!(json_out, 
                            "Knee bracket (DSD bisection): [{} ; {}] q/s  (±{:.1}%)",
                            klo, khi, (khi - klo) as f64 / klo.max(1) as f64 * 100.0 / 2.0,
                        );
                    }
                    let lo_served = ctrl.sustained_served();
                    if !use_xdp && khi > klo && lo_served > 0 && lo_served < klo {
                        say!(json_out,
                            "  (the bracket is in target rates; at its lower bound the target served {} q/s: \
                             a step passes when 80 % of the target is delivered)", lo_served);
                    }
                    if !use_xdp {
                        say!(json_out, 
                            "  → kernel-UDP caps this ramp (generator recv, not the server). For the \
                             server's RAW ceiling run open-loop:"
                        );
                        say!(json_out, 
                            "      dnsmark -s <ip> -Q 0 --max-outstanding 0   (reports Server throughput \
                             (NIC rx) = server_rx_qps)"
                        );
                    }
                    sd.store(true, Ordering::Relaxed);
                    notify.notify_one();
                    break;
                }

                qps_arc.store(new_qps, Ordering::Relaxed);
            }
        }))
    } else {
        None
    };

    // ── -S: interval statistics on stderr (stdout stays clean for --json / --csv) ──
    let interval_handle = if config.stats_interval_secs > 0 {
        let st = stats.clone();
        let sd = shutdown.clone();
        let every = config.stats_interval_secs;
        Some(tokio::spawn(async move {
            let t0 = Instant::now();
            let (mut prev_sent, mut prev_done) = (0u64, 0u64);
            loop {
                tokio::time::sleep(std::time::Duration::from_secs(every)).await;
                if sd.load(Ordering::Relaxed) { break; }
                let sent = st.sent.load(Ordering::Relaxed);
                let done = st.completed.load(Ordering::Relaxed);
                // The counters restart when the measurement window opens.
                if sent < prev_sent || done < prev_done { prev_sent = 0; prev_done = 0; }
                eprintln!(
                    "[{:>6.1}s] sent {} q/s, completed {} q/s  (window totals: sent {}, completed {})",
                    t0.elapsed().as_secs_f64(),
                    sent.saturating_sub(prev_sent) / every,
                    done.saturating_sub(prev_done) / every,
                    sent, done,
                );
                prev_sent = sent;
                prev_done = done;
            }
        }))
    } else {
        None
    };

    // ── TUI ────────────────────────────────────────────────────────────────

    // Not for a ramp: its step table is the live display, and it was being printed onto the
    // dashboard's screen and thrown away with it.
    let tui_handle = if !config.no_tui
        && !config.ramp
        && !config.quiet
        && !config.json_output
        && std::io::IsTerminal::is_terminal(&std::io::stdout())
    {
        let st  = stats.clone();
        let sd  = shutdown.clone();
        let cfg = config.clone();
        // Its own thread: it blocks on the keyboard.
        Some(tokio::task::spawn_blocking(move || crate::output::tui::run_tui(st, sd, cfg)))
    } else {
        None
    };

    // Auto warm-up: let XSK bind, rings fill and the NIC ramp, then reset the
    // measurement window so the reported rate is steady-state (env DNSMARK_WARMUP
    // overrides; default 5 s; skipped for ramp and very short runs). Measured on the
    // X710+X520 rig the XDP/UMEM + NIC + resolver-cache ramp settles at ~5 s; a shorter
    // window leaves the sub-peak ramp in the average and under-reports the steady rate.
    if !config.ramp {
        let warmup = std::env::var("DNSMARK_WARMUP").ok()
            .and_then(|v| v.parse::<u64>().ok()).unwrap_or(5);
        if warmup > 0 && config.duration_secs > warmup {
            tokio::select! {
                _ = tokio::time::sleep(std::time::Duration::from_secs(warmup)) => {}
                _ = sigint.recv()  => { shutdown.store(true, Ordering::Relaxed); }
                _ = sigterm.recv() => { shutdown.store(true, Ordering::Relaxed); }
                _ = sighup.recv()  => { shutdown.store(true, Ordering::Relaxed); }
                _ = sigquit.recv() => { shutdown.store(true, Ordering::Relaxed); }
                // Stopped from the dashboard (in raw mode Ctrl-C is a key, not a signal) or by
                // the OOM guard: same as a signal, the window that ran is the one reported.
                _ = until_set(shutdown.clone()) => {}
            }
        }
    }
    // AF_XDP: do not open the window before the datapath answers. For about two seconds after
    // set-up the first replies do not come back (measured: 100 queries submitted, none
    // completed, in the first 2 s of a closed-loop run), so a closed loop sits on a full
    // window and a short run reported 56 % of the requested rate. Wait for the first reply.
    #[cfg(feature = "xdp")]
    if use_xdp && !config.ramp {
        let deadline = Instant::now() + Duration::from_secs(5);
        while stats.completed.load(Ordering::Relaxed) == 0
            && Instant::now() < deadline
            && !shutdown.load(Ordering::Relaxed)
        {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }
    // Counters start with the window. AF_XDP queues are brought up one after the other and
    // each starts transmitting at once, so by now the first ones have been sending for a
    // while: without this, sent / run time exceeded what the wire carried.
    let interrupted = shutdown.load(Ordering::Relaxed);
    // A UDP closed loop carries its in-flight queries into the window (see `reset_window`).
    // An open loop has no in-flight count to carry, and on TCP / DoT `sent - completed -
    // timeouts` is not that count (the queries of a lost connection are errors, not
    // timeouts): both start from zero.
    let carry = match config.protocol {
        Protocol::Udp if config.max_outstanding > 0 => crate::stats::WindowCarry::Derived,
        Protocol::Udp => crate::stats::WindowCarry::None,
        // TCP, DoT, DoQ count their in-flight queries themselves.
        _ => crate::stats::WindowCarry::Counted,
    };
    if !config.ramp && !interrupted { stats.reset_window(carry); }
    let start = if interrupted { run_start } else { Instant::now() };
    // wire-truth guard: snapshot the egress NIC PHY tx counter to confirm that the
    // reported throughput actually reached the wire (catches a wedged ZC TX path,
    // where descriptors are submitted/completed but tx_pkts_nic never advances).
    #[cfg(feature = "xdp")]
    let open_loop_kernel = !use_xdp && config.protocol == Protocol::Udp
        && config.max_outstanding == 0 && !config.server.is_loopback();
    #[cfg(feature = "xdp")]
    let wt_baseline: Option<(Vec<String>, u64)> = if use_xdp || open_loop_kernel {
        let mut ifs: Vec<String> = Vec::new();
        let mut srvs = config.servers.clone();
        if srvs.is_empty() { srvs.push(config.server); }
        for srv in srvs {
            let i = crate::transport::xdp::iface_for_benchmark(srv);
            // #188: PHY tx counter lives on the physical NIC, not the VLAN sub-iface.
            let i = crate::transport::xdp::parent_interface(&i).unwrap_or(i);
            if !ifs.contains(&i) { ifs.push(i); }
        }
        let tx0: u64 = ifs.iter().filter_map(|i| nic_wire_tx_packets(i)).sum();
        Some((ifs, tx0))
    } else { None };

    // Authoritative server throughput: replies arriving on the return NIC(s). Works in
    // BOTH kernel-UDP and XDP — in kernel mode it counts replies the socket later drops
    // (the RcvbufErrors that make userspace round-trip under-count); in XDP it cross-checks
    // the count-only round-trip. Captured over the same steady-state window.
    #[cfg(feature = "xdp")]
    let rx_baseline: Option<(Vec<String>, u64, u64, u64, u64)> = {
        // Only where a NIC counter counts replies: over TCP / DoT it also counts ACKs, and on
        // loopback both directions - a TCP run on 127.0.0.1 was told that half its "replies"
        // had been dropped on the generator side.
        let ifs = if config.protocol == Protocol::Udp && !config.server.is_loopback() {
            return_ifaces(&config)
        } else {
            Vec::new()
        };
        let rx0: u64    = ifs.iter().filter_map(|i| nic_rx_packets(i)).sum();
        let bytes0: u64 = ifs.iter().filter_map(|i| nic_rx_bytes(i)).sum();
        let frames0: u64 = ifs.iter().filter_map(|i| nic_rx_frames(i)).sum();
        let drops0: u64 = ifs.iter().map(|i| nic_rx_drops(i)).sum();
        if rx0 > 0 || !ifs.is_empty() { Some((ifs, rx0, bytes0, frames0, drops0)) } else { None }
    };

    tokio::select! {
        _ = tokio::time::sleep(std::time::Duration::from_secs(config.duration_secs)), if !config.ramp => {
            shutdown.store(true, Ordering::Relaxed);
        }
        _ = ramp_done.notified(), if config.ramp => {}
        _ = sigint.recv() => {
            shutdown.store(true, Ordering::Relaxed);
        }
        _ = sigterm.recv() => {
            shutdown.store(true, Ordering::Relaxed);
        }
        _ = sighup.recv()  => { shutdown.store(true, Ordering::Relaxed); }
        _ = sigquit.recv() => { shutdown.store(true, Ordering::Relaxed); }
        // Something else asked to stop (the OOM guard, a signal during warm-up): do not sit
        // out the rest of the duration with the workers already stopped — a ramp waited
        // forever here.
        _ = until_set(shutdown.clone()) => {}
    }

    shutdown.store(true, Ordering::Relaxed);
    if let Some(h) = interval_handle { h.abort(); }
    // The measurement window is the sending window: it ends here, not after the workers have
    // finished collecting the replies still in flight.
    let elapsed = start.elapsed().as_secs_f64();

    for h in handles        { let _ = h.await; }
    #[cfg(feature = "xdp")]
    if use_xdp {
        // The AF_XDP queue threads are detached: let them flush their last counters first.
        let done = tokio::task::spawn_blocking(|| {
            crate::transport::xdp::wait_datapath_threads(Duration::from_secs(3))
        }).await.unwrap_or(false);
        if !done { eprintln!("[dnsmark] warning: AF_XDP workers still running after 3 s — final counters may be short"); }
    }
    if let Some(h) = ramp_handle { let _ = h.await; }
    if let Some(h) = tui_handle  { let _ = h.await; }

    // The NIC counters below are read with the XDP program still attached.
    // What the QUIC layer did under the figures: a target that drops its connections would
    // otherwise show up only as errors.
    if config.protocol == Protocol::Doq && !config.quiet {
        if let Some(line) = crate::transport::doq::connection_summary() {
            eprintln!("[dnsmark] {line}");
        }
    }

    let mut snap = stats.snapshot(elapsed);
    if config.verify_unique { snap.distinct_names = stats.distinct_names(); }
    // In --ramp, carry the NIC-verified peak (Capacity) so reporting shows the knee, not
    // the whole-run average (which includes the ramp-up and reads far below the knee).
    if config.ramp {
        let cap = ramp_peak.load(Ordering::Relaxed);
        if cap > 0 { snap.ramp_capacity = Some(cap as f64); }
    }
    #[cfg(feature = "xdp")]
    if let Some((ifs, tx0)) = wt_baseline {
        let tx1: u64 = ifs.iter().filter_map(|i| nic_wire_tx_packets(i)).sum();
        let secs = elapsed.max(1e-9);
        snap.wire_qps = Some(tx1.saturating_sub(tx0) as f64 / secs);
    }
    #[cfg(feature = "xdp")]
    if let Some((ifs, rx0, bytes0, frames0, drops0)) = rx_baseline {
        let drops1: u64 = ifs.iter().map(|i| nic_rx_drops(i)).sum();
        snap.generator_nic_drops = Some(drops1.saturating_sub(drops0));
        let rx1: u64 = ifs.iter().filter_map(|i| nic_rx_packets(i)).sum();
        let secs = elapsed.max(1e-9);
        let dpkts = rx1.saturating_sub(rx0);
        snap.server_rx_qps = Some(dpkts as f64 / secs);
        // Average on-wire reply size + total egress-NIC link speed → % of line rate
        // (computed in the output layer). Same steady-state window as server_rx_qps.
        let bytes1: u64 = ifs.iter().filter_map(|i| nic_rx_bytes(i)).sum();
        let dbytes = bytes1.saturating_sub(bytes0);
        let frames1: u64 = ifs.iter().filter_map(|i| nic_rx_frames(i)).sum();
        snap.server_rx_avg_bytes = reply_size(dbytes, frames1.saturating_sub(frames0));
        let mbps: u64 = ifs.iter().filter_map(|i| crate::autodetect::nic_speed_mbps(i)).sum();
        if mbps > 0 { snap.link_mbps = Some(mbps); }
    }
    // Detach the XDP program now, then give the NIC back in working order: see
    // `wait_until_link_answers`. Skipped when the target never answered during the run.
    #[cfg(feature = "xdp")]
    if use_xdp {
        drop(_xdp_handle);
        if stats.completed.load(Ordering::Relaxed) > 0 {
            let mut probe = vec![0u8; crate::query::MAX_QUERY];
            let len = wire_pool.write_with_index(0, 0x4d4b, &mut probe);
            probe.truncate(len);
            let back = tokio::task::spawn_blocking(move || {
                crate::transport::xdp::wait_until_link_answers(server_addr, &probe, Duration::from_millis(1500))
            }).await.unwrap_or(false);
            if !back && !config.quiet {
                eprintln!("[dnsmark] note: 1.5 s after the AF_XDP run the target does not answer kernel-UDP \
                           queries yet; a run chained right behind this one may lose its first queries.");
            }
        }
    }
    // --nic-queues: give the interrupts back, then the queue count, and do not return while
    // the link is still coming back: a command chained right behind this run (measured: a
    // kernel run) completed none of its first window.
    drop(_irq_steering);
    if let Some(queues) = _queue_count {
        drop(queues);
        let mut probe = vec![0u8; crate::query::MAX_QUERY];
        let len = wire_pool.write_with_index(0, 0x4d4b, &mut probe);
        probe.truncate(len);
        let back = tokio::task::spawn_blocking(move || answers(server_addr, &probe, Duration::from_secs(5)))
            .await.unwrap_or(false);
        if !back && !config.quiet {
            eprintln!("[dnsmark] note: 5 s after the queue count was set back the target does not answer yet.");
        }
    }
    Ok(snap)
}

#[cfg(feature = "xdp")]
fn xdp_cap_hint(e: &str) -> String {
    if e.contains("Operation not permitted")
        || e.contains("EPERM")
        || e.contains("BPF_PROG_LOAD")
    {
        "To enable XDP: sudo setcap cap_net_raw,cap_net_admin,cap_bpf+eip $(which dnsmark)".into()
    } else {
        String::new()
    }
}

#[cfg(all(test, feature = "xdp"))]
mod reply_size_tests {
    use super::reply_size;

    #[test]
    fn reply_size_is_bytes_over_the_frames_that_carried_them() {
        // 17.2 M replies/s of 92.7 B hit the NIC, 60 % are dropped on ring overflow: rx_bytes
        // and rx_packets both only see the 40 % received, so their ratio is still 92.7 B.
        let received: u64 = 6_880_000;
        let bytes = (received as f64 * 92.7) as u64;
        let size = reply_size(bytes, received).unwrap();
        assert!((size - 92.7).abs() < 0.01, "{size}");
    }

    #[test]
    fn no_traffic_gives_no_reply_size() {
        assert_eq!(reply_size(0, 0), None);
        assert_eq!(reply_size(0, 10), None);
        assert_eq!(reply_size(10, 0), None);
    }
}
