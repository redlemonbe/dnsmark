use std::net::IpAddr;
use std::sync::{
    atomic::AtomicBool,
    Arc,
};

use crate::config::Config;
use crate::stats::StatsSnapshot;

pub struct CompareResult {
    pub primary: StatsSnapshot,
    pub secondary: StatsSnapshot,
    pub primary_addr: IpAddr,
    pub secondary_addr: IpAddr,
}

pub async fn run_compare(
    config: Arc<Config>,
    secondary: IpAddr,
) -> anyhow::Result<CompareResult> {
    let primary_addr = config.server;

    // --compare runs both sides concurrently (by design, see the CLI help), which is only a
    // fair head-to-head if each side has its own NIC/PCIe path — the multi-`-s` mode already
    // enforces this with a hard error (main.rs). --compare has no such target, so it silently
    // let a same-interface pair contend for one link's bandwidth and cores, corrupting BOTH
    // sides' numbers with no indication why. Loopback is exempt (no NIC contention there, and
    // A/B-ing two local resolver builds on 127.0.0.1 is a legitimate, common use of --compare).
    if let (Some(ia), Some(ib)) = (
        crate::autodetect::iface_for_addr(primary_addr),
        crate::autodetect::iface_for_addr(secondary),
    ) {
        if ia == ib && config.force_xdp {
            anyhow::bail!("--compare --xdp: {primary_addr} and {secondary} both route via '{ia}', and one interface carries one AF_XDP stack. Put the two targets on separate NICs, or drop --xdp.");
        }
        if ia == ib {
            eprintln!(
                "[dnsmark] warning: --compare targets {primary_addr} and {secondary} both route \
                 via '{ia}' — running them concurrently will contend for that link's bandwidth \
                 and cores, so neither side's numbers reflect its independent capacity. For a \
                 fair comparison, put the two servers on separate NICs."
            );
        }
    }

    // Each side gets its own half of the usable cores. Both used to pin their workers from
    // core 0 of the same list: two busy-polling threads per core, and each side measured at
    // about a third of what it does alone (1.1 M q/s per side against 3 M, kernel UDP, X710).
    // An explicit -T is per side: side B starts after side A's threads.
    let per_side = config.worker_threads.unwrap_or((crate::transport::worker_core_count() / 2).max(1));
    let mut cfg_a = (*config).clone();
    cfg_a.worker_threads = Some(per_side);
    cfg_a.worker_core_offset = 0;
    let config = Arc::new(cfg_a);

    let mut cfg_b = (*config).clone();
    cfg_b.server = secondary;
    // The NIC counters of side B are those of B's route, not A's.
    cfg_b.servers = vec![secondary];
    cfg_b.worker_core_offset = per_side;
    cfg_b.no_tui = true; // one dashboard, on side A
    let cfg_b = Arc::new(cfg_b);

    let shutdown_a = Arc::new(AtomicBool::new(false));
    let shutdown_b = Arc::new(AtomicBool::new(false));

    // A fixed run stops both sides together, whichever is told to stop (the dashboard and the
    // memory guard only know side A: quitting from the dashboard used to leave side B running
    // to the end of -l). A ramp ends each side at its own knee.
    if !config.ramp {
        for (from, to) in [(shutdown_a.clone(), shutdown_b.clone()), (shutdown_b.clone(), shutdown_a.clone())] {
            tokio::spawn(async move {
                super::until_set(from).await;
                to.store(true, std::sync::atomic::Ordering::Relaxed);
            });
        }
    }

    let cfg_a_clone = config.clone();
    let cfg_b_clone = cfg_b.clone();
    let sd_a = shutdown_a.clone();
    let sd_b = shutdown_b.clone();

    let (snap_a, snap_b) = tokio::join!(
        super::run_with_shutdown(cfg_a_clone, sd_a),
        super::run_with_shutdown(cfg_b_clone, sd_b),
    );

    Ok(CompareResult {
        primary: snap_a?,
        secondary: snap_b?,
        primary_addr,
        secondary_addr: secondary,
    })
}

pub fn print_compare(result: &CompareResult) {
    println!("\n{:=<72}", "");
    println!("  Comparison: {} vs {}", result.primary_addr, result.secondary_addr);
    println!("{:=<72}", "");
    println!(
        "  {:30} {:>18} {:>18}",
        "Metric", result.primary_addr, result.secondary_addr
    );
    println!("  {:30} {:>18} {:>18}", "-".repeat(30), "-".repeat(18), "-".repeat(18));

    let a = &result.primary;
    let b = &result.secondary;

    println!(
        "  {:30} {:>17.0}  {:>17.0}",
        "Average QPS", a.avg_qps, b.avg_qps
    );
    println!(
        "  {:30} {:>16.3}ms {:>16.3}ms",
        "p50 latency",
        a.p50_us as f64 / 1000.0,
        b.p50_us as f64 / 1000.0
    );
    println!(
        "  {:30} {:>16.3}ms {:>16.3}ms",
        "p95 latency",
        a.p95_us as f64 / 1000.0,
        b.p95_us as f64 / 1000.0
    );
    println!(
        "  {:30} {:>16.3}ms {:>16.3}ms",
        "p99 latency",
        a.p99_us as f64 / 1000.0,
        b.p99_us as f64 / 1000.0
    );
    println!(
        "  {:30} {:>17.2}% {:>17.2}%",
        "Completion rate",
        if a.queries_sent > 0 {
            a.queries_completed as f64 / a.queries_sent as f64 * 100.0
        } else {
            0.0
        },
        if b.queries_sent > 0 {
            b.queries_completed as f64 / b.queries_sent as f64 * 100.0
        } else {
            0.0
        }
    );
    println!("{:=<72}\n", "");
}
