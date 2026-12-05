//! Multi-NIC engine: one independent AF_XDP stack per target / NIC.
//!
//! Architecture
//! ─────────────
//! For N targets (each on a distinct subnet / NIC):
//!   - N independent `run_with_shutdown` tasks, one per NIC.
//!   - Workers (-c) are spread evenly across NICs: each gets floor(c / N), the last one
//!     also takes the remainder.
//!   - Each NIC stack gets its own StatsCollector, XDP handle, UMEM, rings.
//!     AF_XDP is explicitly per-socket; no bonding, no shared rings.
//!   - Stats are merged at the end: counters and rates summed, each latency percentile
//!     the highest of the NICs' (a conservative bound: per-NIC histograms are not merged),
//!     per-NIC breakdown printed if --nic-stats.

use std::net::IpAddr;
use std::sync::{
    atomic::AtomicBool,
    Arc,
};

use anyhow::Context;

use crate::config::Config;
use crate::stats::StatsSnapshot;
use super::run_with_shutdown;

/// Merge N per-NIC snapshots into one aggregate.
/// Totals are summed; mean latency is a weighted average (by completed); **percentiles
/// are the worst NIC's value** — averaging percentiles is statistically invalid, and a
/// max (unlike an average) never hides a pathological NIC. Use `--nic-stats` for true
/// per-NIC percentiles. min/max span all NICs; run_time_s is the longest NIC run.
fn merge_snapshots(snaps: &[StatsSnapshot]) -> StatsSnapshot {
    if snaps.is_empty() {
        return StatsSnapshot {
            queries_sent: 0,
            queries_completed: 0,
            queries_lost: 0,
            timeouts: 0,
            errors: 0,
            rcode_noerror: 0,
            rcode_nxdomain: 0,
            rcode_servfail: 0,
            rcode_refused: 0,
            rcode_other: 0,
            run_time_s: 0.0,
            send_qps: 0.0,
            avg_qps: 0.0,
            min_us: 0,
            avg_us: 0.0,
            p50_us: 0,
            p95_us: 0,
            p99_us: 0,
            p999_us: 0,
            max_us: 0,
            inflight_mean: 0.0,
            inflight_max: 0,
            wire_qps: None,
            server_rx_qps: None,
            server_rx_avg_bytes: None,
            link_mbps: None,
            generator_nic_drops: None,
            distinct_names: None,
            ramp_capacity: None,
        };
    }

    let total_sent = snaps.iter().map(|s| s.queries_sent).sum();
    let total_done = snaps.iter().map(|s| s.queries_completed).sum::<u64>();
    let total_lost = snaps.iter().map(|s| s.queries_lost).sum();
    let max_time   = snaps.iter().map(|s| s.run_time_s).fold(0f64, f64::max);

    // Weighted latency average (by completed count).
    let weight_sum = total_done as f64;
    let wavg = |f: fn(&StatsSnapshot) -> f64| -> f64 {
        if weight_sum == 0.0 { return 0.0; }
        snaps.iter().map(|s| f(s) * s.queries_completed as f64).sum::<f64>() / weight_sum
    };

    let min_us = snaps.iter().map(|s| s.min_us).filter(|&v| v > 0).min().unwrap_or(0);
    let max_us = snaps.iter().map(|s| s.max_us).max().unwrap_or(0);

    StatsSnapshot {
        queries_sent:      total_sent,
        queries_completed: total_done,
        queries_lost:      total_lost,
        timeouts:          snaps.iter().map(|s| s.timeouts).sum(),
        errors:            snaps.iter().map(|s| s.errors).sum(),
        rcode_noerror:  snaps.iter().map(|s| s.rcode_noerror).sum(),
        rcode_nxdomain: snaps.iter().map(|s| s.rcode_nxdomain).sum(),
        rcode_servfail: snaps.iter().map(|s| s.rcode_servfail).sum(),
        rcode_refused:  snaps.iter().map(|s| s.rcode_refused).sum(),
        rcode_other:    snaps.iter().map(|s| s.rcode_other).sum(),
        run_time_s: max_time,
        send_qps:   snaps.iter().map(|s| s.send_qps).sum(),
        avg_qps:    if max_time > 0.0 { total_done as f64 / max_time } else { 0.0 },
        min_us,
        avg_us:  wavg(|s| s.avg_us), // mean is linear → a weighted mean is valid
        // Percentiles cannot be averaged across NICs. Report the worst NIC's value:
        // conservative, and — unlike a weighted average — it never hides a pathological
        // NIC. For true per-NIC percentiles use `--nic-stats`.
        p50_us:  snaps.iter().map(|s| s.p50_us).max().unwrap_or(0),
        p95_us:  snaps.iter().map(|s| s.p95_us).max().unwrap_or(0),
        p99_us:  snaps.iter().map(|s| s.p99_us).max().unwrap_or(0),
        p999_us: snaps.iter().map(|s| s.p999_us).max().unwrap_or(0),
        max_us,
        inflight_mean: snaps.iter().map(|s| s.inflight_mean).sum::<f64>() / snaps.len().max(1) as f64,
        inflight_max:  snaps.iter().map(|s| s.inflight_max).max().unwrap_or(0),
        wire_qps: {
            let w: f64 = snaps.iter().filter_map(|s| s.wire_qps).sum();
            if w > 0.0 { Some(w) } else { None }
        },
        // Authoritative server throughput sums across NICs (each NIC counts its own replies).
        server_rx_qps: {
            let r: f64 = snaps.iter().filter_map(|s| s.server_rx_qps).sum();
            if r > 0.0 { Some(r) } else { None }
        },
        // Link speed sums across NICs; avg reply size is weighted by each NIC's reply rate
        // (Σ bytes/s ÷ Σ replies/s), so the aggregate % of line rate is exact.
        link_mbps: {
            let m: u64 = snaps.iter().filter_map(|s| s.link_mbps).sum();
            if m > 0 { Some(m) } else { None }
        },
        server_rx_avg_bytes: {
            let num: f64 = snaps.iter()
                .filter_map(|s| Some(s.server_rx_avg_bytes? * s.server_rx_qps?))
                .sum();
            let den: f64 = snaps.iter()
                .filter(|s| s.server_rx_avg_bytes.is_some())
                .filter_map(|s| s.server_rx_qps)
                .sum();
            if den > 0.0 { Some(num / den) } else { None }
        },
        // Aggregate ramp capacity = sum of the per-link NIC-verified knees (each link
        // saturates its own NIC independently), not an average over the ramp-up.
        generator_nic_drops: {
            let d: u64 = snaps.iter().filter_map(|s| s.generator_nic_drops).sum();
            if snaps.iter().any(|s| s.generator_nic_drops.is_some()) { Some(d) } else { None }
        },
        distinct_names: None,
        ramp_capacity: {
            let c: f64 = snaps.iter().filter_map(|s| s.ramp_capacity).sum();
            if c > 0.0 { Some(c) } else { None }
        },
    }
}

/// Base worker count per NIC when spreading `total_c` workers across `n_nics` targets (the
/// last NIC then gets `total_c - base * (n_nics - 1)` to absorb the remainder). Errors if
/// there are fewer workers than targets — below that, `base` would still be clamped to a
/// minimum of 1 regardless of how small `total_c / n_nics` truly is, so the last NIC's
/// remainder subtraction can underflow. With no overflow-checks in the release profile that
/// wraps silently to a huge `usize` instead of panicking on the spot, which then blows up
/// much later and more confusingly as an allocation abort (`Vec::with_capacity` on the
/// wrapped value) rather than a clear error naming the actual problem.
fn base_workers_per_nic(total_c: usize, n_nics: usize) -> anyhow::Result<usize> {
    anyhow::ensure!(
        total_c >= n_nics,
        "-c {total_c} is fewer workers than {n_nics} multi-NIC targets — each NIC needs at \
         least one; pass a larger -c or fewer -s targets"
    );
    Ok(total_c / n_nics)
}

/// Run one independent benchmark stack per NIC, aggregate results.
pub async fn run_multi_nic(config: Arc<Config>) -> anyhow::Result<StatsSnapshot> {
    let cores_per_nic = (crate::transport::worker_core_count() / config.servers.len().max(1)).max(1);
    let servers   = config.servers.clone();
    let n_nics    = servers.len();
    let total_c   = config.concurrent;

    // Distribute workers evenly: base = total / N, last NIC gets the remainder.
    let base_workers = base_workers_per_nic(total_c, n_nics)?;

    if !config.quiet {
        note!(config.json_output, 
            "Multi-NIC: {} NICs × ~{} workers each  (total workers = {})",
            n_nics, base_workers, total_c
        );
    }

    // PER-NIC shutdown: in --ramp each link must ramp to ITS OWN saturation and report
    // independently. A single shared shutdown let the first NIC to saturate kill the others
    // before they finished (only one link's summary printed, no aggregate). Each NIC now
    // owns its shutdown; Ctrl-C still stops every run (each run's own select catches it).
    let mut handles = Vec::with_capacity(n_nics);

    for (idx, &target) in servers.iter().enumerate() {
        let iface = crate::autodetect::iface_for_addr(target)
            .unwrap_or_else(|| "?".to_string());

        // Workers for this NIC: last NIC absorbs the remainder.
        let workers = if idx == n_nics - 1 {
            total_c - base_workers * (n_nics - 1)
        } else {
            base_workers
        }.max(1);

        if !config.quiet {
            note!(config.json_output, 
                "  NIC[{}]: target={} iface={} workers={}",
                idx, target, iface, workers
            );
        }

        // Build a per-NIC Config: same params, but single server + adjusted workers.
        let nic_cfg = Arc::new(Config {
            server:  target,
            servers: vec![target],
            run_targets: config.run_targets.clone(),
            concurrent: workers,
            edns_bufsize: config.edns_bufsize,
            // All other fields identical.
            port:              config.port,
            query_file:        config.query_file.clone(),
            // -Q is the total across NICs: each stack gets its share.
            qps:               config.qps.div_ceil(config.servers.len().max(1) as u64),
            duration_secs:     config.duration_secs,
            timeout_ms:        config.timeout_ms,
            threads:           config.threads,
            // Each NIC gets its own slice of the usable cores: the stacks used to pin from
            // core 0 of the same list, i.e. two busy threads per core on two NICs.
            worker_threads:    config.worker_threads.or(Some(cores_per_nic)),
            worker_core_offset: idx * cores_per_nic,
            quiet:             config.quiet,
            verbose:           config.verbose,
            stats_interval_secs: config.stats_interval_secs,
            ramp:              config.ramp,
            random:            config.random,
            verify:            config.verify,
            random_domain:     config.random_domain.clone(),
            verify_unique: config.verify_unique,
            random_qtype:      config.random_qtype,
            compare:           config.compare,
            protocol:          config.protocol.clone(),
            json_output:       config.json_output,
            csv_file:          config.csv_file.clone(),
            no_tui:            true,  // TUI only on primary; per-NIC TUIs would conflict.
            force_xdp:         config.force_xdp,
            tls_insecure:      config.tls_insecure,
            no_irq_steering:   config.no_irq_steering,
            no_gso:            config.no_gso,
            nic_queues:        config.nic_queues,
            max_outstanding:   config.max_outstanding,
            nic_stats:         config.nic_stats,
        });

        let sd  = Arc::new(AtomicBool::new(false));
        let tgt = target;

        handles.push(tokio::spawn(async move {
            let snap = run_with_shutdown(nic_cfg, sd).await
                .with_context(|| format!("NIC target {tgt}"))?;
            anyhow::Ok((tgt, snap))
        }));
    }

    // Collect results (all NICs run in parallel, each until duration/shutdown).
    let mut per_nic: Vec<(IpAddr, StatsSnapshot)> = Vec::with_capacity(n_nics);
    let mut first_err: Option<anyhow::Error> = None;

    for h in handles {
        match h.await {
            Ok(Ok(pair))  => per_nic.push(pair),
            Ok(Err(e))    => {
                eprintln!("WARN: NIC error — {e}");
                if first_err.is_none() { first_err = Some(e); }
            }
            Err(join_err) => {
                eprintln!("WARN: NIC task panicked — {join_err}");
            }
        }
    }

    // If ALL NICs failed, surface the first error.
    if per_nic.is_empty() {
        return Err(first_err.unwrap_or_else(|| anyhow::anyhow!("all NICs failed")));
    }

    // Print per-NIC breakdown. In --ramp the meaningful per-link figure is the DSD knee
    // (NIC-verified Capacity), NOT avg_qps — which averages the whole ramp-up and reads
    // far below the knee; show the Capacity there instead.
    if config.nic_stats || !config.quiet {
        // With --json, stdout carries the JSON document only.
        let line = |s: String| if config.json_output { eprintln!("{s}") } else { println!("{s}") };
        line("\n-- Per-NIC breakdown ---------------------------------".to_string());
        for (addr, snap) in &per_nic {
            let iface = crate::autodetect::iface_for_addr(*addr)
                .unwrap_or_else(|| "?".to_string());
            match snap.ramp_capacity {
                Some(cap) => line(format!(
                    "  {addr} ({iface})  capacity={:.0} qps (NIC-verified knee)  p99={} us",
                    cap, snap.p99_us,
                )),
                None => line(format!(
                    "  {addr} ({iface})  sent={} done={} qps={:.0}  p99={} us",
                    snap.queries_sent, snap.queries_completed, snap.avg_qps, snap.p99_us,
                )),
            }
        }
        line("------------------------------------------------------".to_string());
    }

    let snaps: Vec<_> = per_nic.into_iter().map(|(_, s)| s).collect();
    Ok(merge_snapshots(&snaps))
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── merge_snapshots ────────────────────────────────────────────────────

    fn make_snap(sent: u64, done: u64, qps: f64, p99: u64, time: f64) -> StatsSnapshot {
        StatsSnapshot {
            queries_sent:      sent,
            queries_completed: done,
            queries_lost:      sent.saturating_sub(done),
            timeouts: 0,
            errors: 0,
            rcode_noerror:     done,
            rcode_nxdomain:    0,
            rcode_servfail:    0,
            rcode_refused:     0,
            rcode_other:       0,
            run_time_s:        time,
            send_qps:          qps,
            avg_qps:           qps,
            min_us:            50,
            avg_us:            120.0,
            p50_us:            100,
            p95_us:            200,
            p99_us:            p99,
            p999_us:           500,
            max_us:            800,
            inflight_mean:     0.0,
            inflight_max:      0,
            wire_qps: None,
            server_rx_qps: None,
            server_rx_avg_bytes: None,
            link_mbps: None,
            generator_nic_drops: None,
            distinct_names: None,
            ramp_capacity: None,
        }
    }

    #[test]
    fn merge_empty_returns_zeroed() {
        let m = merge_snapshots(&[]);
        assert_eq!(m.queries_sent, 0);
        assert_eq!(m.avg_qps, 0.0);
    }

    #[test]
    fn merge_single_is_identity() {
        let s = make_snap(1000, 950, 95.0, 300, 10.0);
        let m = merge_snapshots(std::slice::from_ref(&s));
        assert_eq!(m.queries_sent, 1000);
        assert_eq!(m.queries_completed, 950);
        assert_eq!(m.queries_lost, 50);
        assert_eq!(m.p99_us, 300);
        assert!((m.run_time_s - 10.0).abs() < 1e-9);
    }

    #[test]
    fn merge_two_nics_sums_totals() {
        let s1 = make_snap(5_000_000, 4_800_000, 480_000.0, 200, 10.0);
        let s2 = make_snap(5_000_000, 4_900_000, 490_000.0, 210, 10.0);
        let m  = merge_snapshots(&[s1, s2]);
        assert_eq!(m.queries_sent,      10_000_000);
        assert_eq!(m.queries_completed,  9_700_000);
        assert_eq!(m.rcode_noerror,      9_700_000);
        // avg_qps = total_done / max_time = 9_700_000 / 10.0
        assert!((m.avg_qps - 970_000.0).abs() < 1.0);
    }

    #[test]
    fn merge_two_nics_worst_nic_p99() {
        // NIC1: 9M done, p99=200  |  NIC2: 1M done (10% of traffic), p99=800.
        // A weighted average would report (9M*200 + 1M*800)/10M = 260 and HIDE the slow
        // NIC. The aggregate reports the worst NIC's p99 (800), surfacing it instead.
        let s1 = make_snap(9_000_000, 9_000_000, 900_000.0, 200, 10.0);
        let s2 = make_snap(1_000_000, 1_000_000, 100_000.0, 800, 10.0);
        let m  = merge_snapshots(&[s1, s2]);
        assert_eq!(m.p99_us, 800, "aggregate p99 must be the worst NIC's, not a masking average");
    }

    #[test]
    fn merge_max_time_is_wall_clock_max() {
        let s1 = make_snap(100, 100, 10.0, 100, 8.0);
        let s2 = make_snap(100, 100, 10.0, 100, 12.5);
        let m  = merge_snapshots(&[s1, s2]);
        assert!((m.run_time_s - 12.5).abs() < 1e-9);
    }

    #[test]
    fn merge_min_us_takes_minimum_nonzero() {
        let mut s1 = make_snap(100, 100, 10.0, 100, 10.0);
        let mut s2 = make_snap(100, 100, 10.0, 100, 10.0);
        s1.min_us = 50;
        s2.min_us = 80;
        let m = merge_snapshots(&[s1, s2]);
        assert_eq!(m.min_us, 50);
    }

    #[test]
    fn merge_max_us_takes_maximum() {
        let mut s1 = make_snap(100, 100, 10.0, 100, 10.0);
        let mut s2 = make_snap(100, 100, 10.0, 100, 10.0);
        s1.max_us = 1200;
        s2.max_us = 900;
        let m = merge_snapshots(&[s1, s2]);
        assert_eq!(m.max_us, 1200);
    }

    // ── base_workers_per_nic ──────────────────────────────────────────────

    #[test]
    fn base_workers_even_split() {
        assert_eq!(base_workers_per_nic(16, 2).unwrap(), 8);
    }

    #[test]
    fn base_workers_uneven_split_floors_the_base() {
        // 17/2 = 8 (floor); the caller's last-NIC calc (17 - 8*1 = 9) absorbs the remainder.
        assert_eq!(base_workers_per_nic(17, 2).unwrap(), 8);
    }

    #[test]
    fn base_workers_exactly_one_per_nic_at_the_boundary() {
        assert_eq!(base_workers_per_nic(3, 3).unwrap(), 1);
    }

    #[test]
    fn base_workers_fewer_than_targets_errors_instead_of_underflowing() {
        // This is the exact shape that used to underflow: total_c < n_nics.
        assert!(base_workers_per_nic(1, 3).is_err());
        assert!(base_workers_per_nic(2, 3).is_err());
        let err = base_workers_per_nic(2, 5).unwrap_err().to_string();
        assert!(err.contains('2') && err.contains('5'), "{err}");
    }

    // ── CLI parsing (multi -s) — tested via clap's parse() ───────────────

    /// Verify that the Config struct correctly holds multiple servers.
    #[test]
    fn config_multi_servers_stored() {
        use std::net::IpAddr;
        let s1: IpAddr = "10.10.10.2".parse().unwrap();
        let s2: IpAddr = "10.10.20.2".parse().unwrap();
        let cfg = crate::config::Config {
            edns_bufsize: None,
            server:  s1,
            servers: vec![s1, s2],
            run_targets: Vec::new(),
            port: 53,
            query_file: None,
            concurrent: 16,
            qps: 0,
            duration_secs: 30,
            timeout_ms: 3000,
            threads: 8,
            worker_threads: None,
            worker_core_offset: 0,
            quiet: true,
            verbose: false,
            stats_interval_secs: 1,
            ramp: false,
            random: true,
            verify: false,
            random_domain: "bench.invalid.".into(),
            verify_unique: false,
            random_qtype: 1,
            compare: None,
            protocol: crate::config::Protocol::Udp,
            json_output: false,
            csv_file: None,
            no_tui: true,
            force_xdp: false,
            tls_insecure: false,
            no_irq_steering: true,
            no_gso: false,
            nic_queues: None,
            max_outstanding: 100,
            nic_stats: true,
        };
        assert_eq!(cfg.servers.len(), 2);
        assert_eq!(cfg.servers[0], s1);
        assert_eq!(cfg.servers[1], s2);
        assert_eq!(cfg.server, s1);
        // Workers distributed: 16 workers / 2 NICs = 8 each
        let n = cfg.servers.len();
        let base = cfg.concurrent / n;
        assert_eq!(base, 8);
    }
}
