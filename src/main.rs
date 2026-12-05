/// An informational line: stdout normally, stderr when stdout is reserved for the JSON
/// document (`--json` without `-q` used to write these lines in front of it).
macro_rules! note {
    ($json:expr, $($arg:tt)*) => {
        if $json { eprintln!($($arg)*) } else { println!($($arg)*) }
    };
}

pub mod simd;
mod autodetect;
mod governor;
mod irq;
mod rss;
mod config;
mod dns;
mod engine;
mod output;
mod query;
mod stats;
mod transport;
mod verify;

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Context;
use clap::Parser;

use config::{Config, Protocol};

#[global_allocator]
static ALLOC: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

const DISCLAIMER: &str = "dnsmark is provided for authorized performance testing only.\n\
    The authors disclaim all liability for any unauthorized,\n\
    abusive, or malicious use of this tool.";

#[derive(Parser)]
#[command(
    name = "dnsmark",
    version = env!("CARGO_PKG_VERSION"),
    about = "High-performance DNS benchmark — drop-in dnsperf replacement",
    after_help = DISCLAIMER,
)]
struct Cli {
    /// Target DNS server IP(s). Repeat -s for multi-NIC flood (one XDP stack per target).
    /// Each target must be on a distinct subnet routed via a distinct NIC.
    /// Single -s = legacy mono-NIC behaviour (unchanged).
    #[arg(short = 's', default_value = "127.0.0.1", action = clap::ArgAction::Append)]
    server: Vec<std::net::IpAddr>,

    /// Target port (default: 53, or 853 with --protocol dot|doq)
    #[arg(short = 'p')]
    port: Option<u16>,

    /// Query file: one `name [type]` per line (type defaults to A; a mnemonic, `TYPE<n>` or a
    /// number), `#` or `;` comments as in dnsperf. An unknown type or a name that cannot be put on
    /// the wire is an error, with its line number
    #[arg(short = 'd')]
    query_file: Option<PathBuf>,

    /// Concurrent clients (auto, 0 = auto, or a number). Kernel UDP: a client is a UDP socket, i.e.
    /// a source port and a flow, NOT a thread - clients are spread over the worker threads (-T), so
    /// -c may exceed the number of cores; auto = 4 per usable physical core. TCP / DoT: a client
    /// is a persistent connection; auto = one per usable physical core. Never fewer than 8.
    /// Unused with --xdp (one worker per NIC queue)
    #[arg(short = 'c', long, default_value = "auto")]
    clients: String,

    /// Max QPS target (0 = unlimited)
    #[arg(short = 'Q', default_value_t = 0)]
    qps: u64,

    /// Test duration in seconds (default: 30). With neither -l nor -Q, and without --random,
    /// --compare or --wire-latency, the run is a capacity discovery (--ramp)
    #[arg(short = 'l')]
    duration: Option<u64>,

    /// Query timeout in milliseconds
    #[arg(short = 't', default_value_t = 3000)]
    timeout_ms: u64,

    /// Worker threads (default: one per usable physical core, never more than -c). The CPU
    /// affinity mask (taskset, cpuset) is respected. Also sizes the async runtime
    #[arg(short = 'T')]
    threads: Option<usize>,

    /// Quiet mode (no TUI, final result only)
    #[arg(short = 'q')]
    quiet: bool,

    /// Check every reply against the names sent (--random only, AF_XDP only).
    ///
    /// The firehose RX path counts replies by rcode without matching them to a
    /// query, so a server that answered one question with another question's
    /// answer reads as a clean run. `--random` writes a run nonce and a per-query
    /// counter into every name, and this checks both back out of each reply:
    /// replies from no query of this run, and names answered more than once, are
    /// counted and printed. Off by default — it costs one decode and one atomic
    /// bit per reply, which no throughput figure should carry.
    #[arg(long)]
    verify: bool,

    /// Verbose: debug-level log on stderr
    #[arg(short = 'v')]
    verbose: bool,

    /// Print interval statistics (sent and completed q/s) to stderr every N seconds, as
    /// dnsperf -S does (default: off)
    #[arg(short = 'S')]
    stats_interval: Option<u64>,

    /// Ramp mode (Dichotomic Saturation Discovery): exponential doubling from 100k QPS to the
    /// throughput ceiling, then bisection to the latency knee (auto-SLO). Default when neither -Q nor -l is given.
    #[arg(long)]
    ramp: bool,

    /// Send a never-repeated random name for every query (`<32 hex digits>.<random-domain>`),
    /// so every query is a cache miss on the target. UDP and --xdp: the name is rewritten in
    /// place in the pre-built packet, no allocation per query
    #[arg(long)]
    random: bool,

    /// Verification mode: hash every query name actually sent and report how many are
    /// distinct, next to the number of queries sent. Kernel UDP only. Costs 8 bytes of
    /// memory per query and a hash on the send path — do not use it for a throughput figure
    #[arg(long)]
    verify_unique: bool,

    /// Send every query with EDNS(0): an OPT RR advertising this UDP payload size, DO bit
    /// clear (RFC 6891). Off by default, and without it no query carries an OPT at all, so
    /// figures measured before this option stay comparable. `--edns` alone advertises 1232,
    /// which keeps a response inside the smallest IPv6 MTU unfragmented (RFC 9715 4)
    #[arg(long, value_name = "BUFSIZE", num_args = 0..=1, default_missing_value = "1232")]
    edns: Option<u16>,

    /// Base domain for random queries
    #[arg(long, default_value = "bench.invalid.")]
    random_domain: String,

    /// Record type for --random queries: a or aaaa
    #[arg(long, default_value = "a")]
    random_type: String,

    /// Compare with a second server (run both in parallel)
    #[arg(long)]
    compare: Option<std::net::IpAddr>,

    /// Transport protocol: udp|tcp|dot|doq. DoQ is DNS over QUIC (RFC 9250): one query per
    /// bidirectional stream, `--max-outstanding` streams at a time on each connection
    #[arg(long, default_value = "udp")]
    protocol: String,

    /// DoT only: do not verify the target's certificate (lab resolver, self-signed). Without
    /// it the certificate must chain to a public root and name the address given to -s
    #[arg(long)]
    tls_insecure: bool,

    /// Output results as JSON
    #[arg(long)]
    json: bool,

    /// Write results to CSV file
    #[arg(long)]
    csv: Option<PathBuf>,

    /// Disable live TUI dashboard
    #[arg(long)]
    no_tui: bool,

    /// Enable AF_XDP datapath (XDP mode, for benchmarking AF_XDP servers like Runbound).
    /// Default transport is UDP kernel socket (comparable to dnsperf).
    /// Use --xdp only for symmetric XDP-vs-XDP measurements; never mix transports.
    #[arg(long)]
    xdp: bool,

    /// Force the kernel UDP transport: overrides --xdp, so the same command line can be run
    /// with and without AF_XDP. Without --xdp it changes nothing (kernel UDP is the default)
    #[arg(long)]
    no_xdp: bool,

    /// Leave the NIC queue interrupts, its transmit-queue map (XPS) and the choice of source
    /// ports alone. By default a closed-loop kernel-UDP run moves the queue interrupts to the SMT
    /// siblings of its worker cores, maps each worker core to the transmit queue on its own core,
    /// and binds each client to a source port whose replies arrive on that core (needs root; put
    /// back at the end). Those hardware threads can be outside the affinity mask dnsmark was
    /// started with: they are the other half of the cores it runs on
    #[arg(long)]
    no_irq_steering: bool,

    /// Kernel UDP: send one datagram per query, strictly in corpus order. By default runs of
    /// equal-length queries are handed to the kernel as one segmented send (UDP GSO): same
    /// datagrams on the wire, about a third more throughput, and queries leave within 4096
    /// positions of their place in the corpus instead of exactly in order
    #[arg(long)]
    no_gso: bool,

    /// Kernel UDP, closed loop: give the NIC this many queues for the run (`auto` = one per
    /// worker core, where the receive side stops being the limit: 4.0 M q/s with 8 queues for
    /// 16 cores, 8.4 M with 16), and set the previous count back at the end. The link restarts
    /// each time (about a second), and the driver redistributes its interrupts: not for a NIC
    /// that carries anything else
    #[arg(long, value_name = "N|auto")]
    nic_queues: Option<String>,

    /// Max outstanding queries PER CLIENT (not a global cap). Total in flight = this x clients
    /// (-c). 0 = open loop on UDP; on TCP / DoT, where a stream cannot be open loop, 0 means 1024
    /// per connection. On DoQ it is the number of QUIC streams a connection carries at a time
    /// (0 = 1024 too): above what the target grants, the queries wait here, which shows in the
    /// latency, and one that never gets a stream within -t is an error, not a timeout.
    /// With --xdp the window is one global count shared by the workers.
    /// dnsperf's -q is a TOTAL cap: to reproduce `dnsperf -q N` use `--max-outstanding N/clients`.
    /// Defaults: --xdp 0; kernel UDP, TCP and DoT 100 per client while that keeps the total in
    /// flight at 3200, fewer per client beyond (-c above 32), for a fixed run and for --ramp
    /// alike. At most 65535
    #[arg(long)]
    max_outstanding: Option<usize>,

    /// Show per-NIC stats breakdown in multi-NIC mode
    #[arg(long)]
    nic_stats: bool,

    /// Reference latency mode: measure the WIRE round-trip via kernel SO_TIMESTAMPING
    /// (TX+RX stamps at the driver, raw-HW when available), excluding the generator's
    /// userspace/socket overhead. Serial ping-pong at -Q rate (default 5000), -l × rate
    /// samples. This is the honest server+network latency (§7), not a tool-inflated RTT.
    #[arg(long)]
    wire_latency: bool,
}

/// Default `--max-outstanding` of a steady kernel run: 100 per client, as long as that keeps
/// the total in flight at or under [`DEFAULT_IN_FLIGHT`]; fewer per client beyond.
///
/// Throughput follows the TOTAL in flight, not the number of clients (X710, 16 cores, 5 s,
/// two runs each, M q/s; lost queries in brackets):
///
///   total    3,200          6,400          12,800         25,600
///   -c 32    3.46 3.40      3.26 3.34      3.11 3.28
///   -c 64    3.61 3.70      3.61 3.62      3.34 3.43
///   -c 128   3.58 3.57      3.54 3.54      3.42 3.41
///   -c 256   3.49 3.50      3.47 3.44      3.38 3.36      3.22 3.25
///            [0 to 5,946]   [1,204-17,433] [9,214-54,462] [30,906-32,275]
///
/// A fixed 100 per client made the total grow with `-c`: past 32 clients each doubling cost
/// throughput and multiplied the replies dropped by this host's own NIC (#25). An explicit
/// `--max-outstanding` is used as given.
fn default_kernel_window(clients: usize) -> usize {
    (DEFAULT_IN_FLIGHT / clients.max(1)).clamp(1, 100)
}

/// Total in flight the default window aims for (see [`default_kernel_window`]).
const DEFAULT_IN_FLIGHT: usize = 3_200;

/// The first two targets that leave by the same interface, and that interface. Targets whose
/// interface is unknown (loopback, IPv6) are not compared.
fn shared_interface(routed: &[(std::net::IpAddr, Option<String>)]) -> Option<(std::net::IpAddr, std::net::IpAddr, String)> {
    for (i, (srv, iface)) in routed.iter().enumerate() {
        let Some(iface) = iface else { continue };
        if let Some((prev, _)) = routed[..i].iter().find(|(_, other)| other.as_ref() == Some(iface)) {
            return Some((*prev, *srv, iface.clone()));
        }
    }
    None
}

fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    if !cli.quiet { simd::log_simd_info(); }
    let encrypted = ["dot", "doq", "quic"].iter().any(|p| cli.protocol.eq_ignore_ascii_case(p));
    // RFC 7858 (DoT) and RFC 9250 (DoQ) both register 853.
    let port = cli.port.unwrap_or(if encrypted { 853 } else { 53 });
    // --no-xdp wins over --xdp.
    let xdp = cli.xdp && !cli.no_xdp;
    let no_irq_steering = cli.no_irq_steering;

    // Deduplicate servers; preserve order. At least one is always present (default).
    let servers: Vec<std::net::IpAddr> = {
        let mut seen = std::collections::HashSet::new();
        cli.server.iter().filter(|s| seen.insert(**s)).copied().collect()
    };
    let primary = servers[0];

    // Multi-NIC sanity: each target must resolve to a distinct interface.
    if servers.len() > 1 {
        let routed: Vec<(std::net::IpAddr, Option<String>)> =
            servers.iter().map(|&s| (s, crate::autodetect::iface_for_addr(s))).collect();
        if let Some((prev, srv, iface)) = shared_interface(&routed) {
            anyhow::bail!(
                "Targets {} and {} both route via '{}'. \
                 Multi-NIC requires distinct NICs per target (no bonding).",
                prev, srv, iface
            );
        }
        let ifaces: std::collections::HashSet<&String> = routed.iter().filter_map(|(_, i)| i.as_ref()).collect();
        if !cli.quiet {
            note!(cli.json, 
                "Multi-NIC mode: {} targets / {} interfaces",
                servers.len(),
                ifaces.len()
            );
        }
    }

    // XDP check (feature guard)
    if xdp {
        #[cfg(feature = "xdp")]
        {
            if !autodetect::af_xdp_socket_available() {
                anyhow::bail!("AF_XDP not available on this system");
            }
        }
        #[cfg(not(feature = "xdp"))]
        {
            eprintln!(
                "Built without XDP support. Recompile with --features xdp"
            );
            std::process::exit(1);
        }
    }

    if cli.verify_unique && (xdp || cli.protocol.to_lowercase() != "udp") {
        anyhow::bail!("--verify-unique only instruments the kernel UDP transport (no --xdp, --protocol udp)");
    }

    if xdp && port != 53 && cli.protocol.eq_ignore_ascii_case("udp") {
        anyhow::bail!("--xdp only receives replies coming from UDP port 53 (the XDP program filters on it): a target on port {} would complete nothing. Use the kernel transport (drop --xdp) for another port.", port);
    }

    // Options that contradict each other, or that would be ignored without a word.
    let proto = cli.protocol.to_lowercase();
    if xdp && proto != "udp" {
        anyhow::bail!("--xdp is a UDP transport: it cannot carry --protocol {}", cli.protocol);
    }
    if cli.tls_insecure && !matches!(proto.as_str(), "dot" | "doq" | "quic") {
        anyhow::bail!("--tls-insecure applies to --protocol dot and doq");
    }
    if !matches!(cli.random_type.to_lowercase().as_str(), "a" | "aaaa") {
        anyhow::bail!("--random-type is a or aaaa, not {:?}", cli.random_type);
    }
    if cli.random && cli.query_file.is_some() {
        anyhow::bail!("--random and -d are two different query sources: give one");
    }
    if cli.duration == Some(0) {
        anyhow::bail!("-l 0: a run lasts at least one second");
    }
    if cli.timeout_ms == 0 {
        anyhow::bail!("-t 0: no reply can arrive within a zero timeout");
    }
    if cli.max_outstanding.is_some_and(|m| m > 65_535) {
        anyhow::bail!("--max-outstanding {}: a client cannot have more queries in flight than there are DNS ids (65,535)", cli.max_outstanding.unwrap_or(0));
    }
    if cli.ramp && cli.qps > 0 {
        anyhow::bail!("--ramp chooses its own rates: drop -Q, or drop --ramp for a run at a fixed rate");
    }
    if let Some(second) = cli.compare {
        if servers.len() > 1 { anyhow::bail!("--compare takes one -s target and one --compare target"); }
        if second == primary { anyhow::bail!("--compare {second} is the -s target itself"); }
    }
    if cli.wire_latency && (xdp || proto != "udp" || cli.compare.is_some() || cli.json || cli.csv.is_some() || servers.len() > 1) {
        anyhow::bail!("--wire-latency is a mode of its own: kernel UDP, one target, text report \
                       (no --xdp, --protocol, --compare, --json, --csv or second -s)");
    }
    let nic_queues = match cli.nic_queues.as_deref() {
        None => None,
        Some("auto") => Some(0),
        Some(n) => Some(n.parse::<usize>().ok().filter(|&n| n > 0)
            .ok_or_else(|| anyhow::anyhow!("--nic-queues takes a number of queues or auto, not {n:?}"))?),
    };
    if nic_queues.is_some() && (xdp || proto != "udp" || cli.max_outstanding == Some(0) || cli.wire_latency) {
        anyhow::bail!("--nic-queues applies to closed-loop kernel UDP runs (no --xdp, TCP / DoT, --max-outstanding 0 or --wire-latency)");
    }
    if nic_queues.is_some() && cli.compare.is_some() {
        anyhow::bail!("--nic-queues with --compare: the two sides would each change the NIC under the other. Set the queue count once before the run (ethtool -L <nic> combined <n>)");
    }
    if let Some(bufsize) = cli.edns {
        if bufsize < 512 {
            anyhow::bail!("--edns {bufsize}: a requestor advertises at least 512 octets (RFC 6891 6.2.3 treats anything lower as 512)");
        }
    }
    if cli.random {
        query::wire::check_query(&format!("{}.{}", "0".repeat(32), cli.random_domain.trim_end_matches('.')), 1, cli.edns)
            .map_err(|e| anyhow::anyhow!("--random-domain: {e}"))?;
    }

    if xdp && servers.iter().any(|s| s.is_ipv6()) {
        // IPv6 frames are built here too since #28. One difference is worth knowing before
        // a v4/v6 comparison: over IPv6 the UDP checksum is mandatory (RFC 8200 8.1), so it
        // is computed over every frame's payload instead of being left at zero.
        eprintln!(
            "[dnsmark] note: --xdp over IPv6 computes a UDP checksum for every frame, which \
             IPv4 does not. Compare v6 with v6.");
    }

    // Tracing
    let log_level = if cli.verbose { "debug" } else { "warn" };
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new(log_level)),
        )
        .init();

    transport::init_cpu_pinning(primary);
    // Auto-NUMA (single-NIC): confine CPUs+memory to the NIC's node so the user never
    // needs `numactl --cpunodebind=N --membind=N`. Multi-NIC NICs live on different
    // nodes → confining would starve one, so per-stack pinning handles that case.
    if servers.len() == 1 {
        transport::confine_to_nic_node(primary);
    }

    // Auto-detection
    let protocol = Protocol::from_str(&cli.protocol)?;

    // Usable physical cores: inside the inherited affinity mask (taskset / cpuset).
    let physical_count = transport::worker_core_count();
    // Kernel UDP: a client is a socket, and four sockets per worker core is where the closed
    // loop peaks (X710, 16 cores, M q/s: 4.8 at 16 clients, 6.7 at 64, 6.5 at 256): one socket
    // per core leaves each core waiting on a single flow's replies. Other transports: one
    // client per core (a TCP / DoT client is a connection; AF_XDP has one worker per queue).
    let kernel_udp = protocol == Protocol::Udp && !xdp;
    let auto_concurrent = (physical_count * if kernel_udp { 4 } else { 1 }).max(8);
    let (concurrent, concurrent_auto) = match cli.clients.as_str() {
        "auto" | "0" => (auto_concurrent, true),
        n => (n.parse::<usize>().context("invalid -c value")?.max(1), false),
    };

    let threads = cli.threads.unwrap_or_else(num_cpus::get).max(1);

    if !cli.quiet {
        if concurrent_auto {
            note!(cli.json, "Clients: {} (auto: {} per usable physical core, {} core{}, at least 8)",
                concurrent, if kernel_udp { 4 } else { 1 }, physical_count,
                if physical_count == 1 { "" } else { "s" });
        } else {
            note!(cli.json, "Clients: {} (manual)", concurrent);
        }
    }

    // Auto-ramp: if the user didn't request a specific duration (-l) or rate (-Q),
    // discover the server's capacity automatically (DSD). Explicit -l or -Q opts out.
    let auto_ramp = !cli.ramp && cli.qps == 0 && cli.duration.is_none()
        && !cli.random && cli.compare.is_none() && !cli.wire_latency;
    let ramp = cli.ramp || auto_ramp;
    let duration_secs = cli.duration.unwrap_or(30);
    if auto_ramp && !cli.quiet {
        eprintln!("No -Q or -l specified — discovering server capacity (DSD). Pass -l <secs> or -Q <qps> for a fixed-load test.");
    }

    let config = Arc::new(Config {
        server: primary,
        run_targets: {
            let mut all = servers.clone();
            if let Some(second) = cli.compare { if !all.contains(&second) { all.push(second); } }
            all
        },
        servers,
        port,
        query_file: cli.query_file,
        concurrent,
        qps: cli.qps,
        duration_secs,
        timeout_ms: cli.timeout_ms,
        threads,
        worker_threads: cli.threads,
        worker_core_offset: 0,
        quiet: cli.quiet,
        verify: cli.verify,
        verbose: cli.verbose,
        stats_interval_secs: cli.stats_interval.unwrap_or(0),
        ramp,
        random: cli.random,
        random_domain: cli.random_domain,
        verify_unique: cli.verify_unique,
        random_qtype: match cli.random_type.to_lowercase().as_str() {
            "aaaa" => 28,
            _ => 1,
        },
        compare: cli.compare,
        protocol,
        json_output: cli.json,
        csv_file: cli.csv,
        no_tui: cli.no_tui || cli.quiet,
        force_xdp: xdp,
        tls_insecure: cli.tls_insecure,
        no_irq_steering,
        no_gso: cli.no_gso,
        nic_queues,
        edns_bufsize: cli.edns,
        // Default window. Ramp:
        //   - --xdp ⇒ firehose (0): the zero-copy RX drains losslessly, so latency stays honest
        //     at line rate and the p50 rises cleanly at the knee — the DSD finds it.
        //   - kernel UDP: a GATED closed loop, with the same window as a fixed run. An un-gated
        //     flood overruns the kernel receive path and inflates latency (a generator artefact:
        //     2.6 ms measured against 0.12 ms for a dnsperf closed loop at the same offered rate),
        //     so the latency gate tripped early. The window used to be 32 per client: with the 16
        //     default clients that is 512 in flight, and a closed loop cannot offer more than
        //     in-flight / round-trip - the ramp reported 2.2 M q/s as the knee of a target that
        //     a fixed run of the same binary measured at more than twice that.
        // Non-ramp: --xdp is open-loop (0), kernel UDP a closed loop of 3,200 in flight at most.
        // An explicit --max-outstanding always wins.
        max_outstanding: cli.max_outstanding.unwrap_or(if xdp { 0 } else { default_kernel_window(concurrent) }),
        nic_stats: cli.nic_stats,
    });

    // Reference latency mode (synchronous probe; no async engine / no high-rate datapath).
    if cli.wire_latency {
        use crate::query::{builtin::BuiltinQuerySource, file::FileQuerySource, random::RandomQuerySource, QuerySource};
        let qs: std::sync::Arc<dyn QuerySource> = if let Some(p) = &config.query_file {
            std::sync::Arc::new(FileQuerySource::load(p).context("load query file")?)
        } else if config.random {
            std::sync::Arc::new(RandomQuerySource::new(&config.random_domain, config.random_qtype))
        } else {
            // Same default corpus as every other mode (it used to be random names, each one a
            // cache miss on a resolver).
            std::sync::Arc::new(BuiltinQuerySource::new())
        };
        let rate = if config.qps > 0 { config.qps } else { 5000 };
        // Honour -Q × -l (a floor of 200 keeps the percentiles meaningful); the probe itself is
        // wall-clock bounded, so a slow target can't turn a small request into a multi-minute run.
        let count = rate.saturating_mul(config.duration_secs).clamp(200, 2_000_000) as usize;
        let addr: std::net::SocketAddr = (config.server, config.port).into();
        println!("Wire-latency probe → {} : {} samples @ {} qps (kernel SO_TIMESTAMPING, TX+RX at the driver)",
            addr, count, rate);
        match transport::wire_latency::probe(addr, qs, count, rate, config.timeout_ms, config.edns_bufsize) {
            Ok(r) => {
                println!("  stamps:    {}", if r.hw_samples == r.samples { "raw hardware".to_string() }
                    else if r.hw_samples == 0 { "software (driver-level)".to_string() }
                    else { format!("mixed: {} raw hardware, {} software", r.hw_samples, r.samples - r.hw_samples) });
                println!("  samples:   {}", r.samples);
                println!("  wire RTT (server + network, generator overhead excluded):");
                println!("    min:  {:.3} ms", r.min_us / 1000.0);
                println!("    p50:  {:.3} ms", r.p50_us / 1000.0);
                println!("    p95:  {:.3} ms", r.p95_us / 1000.0);
                println!("    p99:  {:.3} ms", r.p99_us / 1000.0);
                println!("    max:  {:.3} ms", r.max_us / 1000.0);
                return Ok(());
            }
            Err(e) => { eprintln!("wire-latency: {e}"); std::process::exit(1); }
        }
    }

    // Build tokio runtime
    // Pin CPU governor to performance for the whole run (restored on drop). Unconditional —
    // DVFS ramp-up confounds throughput/latency measurement on kernel-UDP just as much as on
    // XDP (previously gated on `xdp` only, which left kernel-UDP --ramp unprotected against
    // exactly the confounder this guard exists for; a likely contributor to reports of --ramp
    // "not holding a stable ceiling" on kernel-UDP). Safe unprivileged: `pin_performance()` is
    // best-effort and silently no-ops on anything it cannot write.
    let _gov = governor::GovernorGuard::pin_performance();

    // The release profile aborts on panic (a closed stdout is enough): no destructor runs, so
    // the hook itself gives back what the run changed on the host: NIC interrupts and
    // transmit-queue map, CPU governor, terminal, RSS table.
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        irq::put_back_all();
        governor::restore_all();
        output::tui::restore_terminal();
        #[cfg(feature = "xdp")]
        transport::xdp::restore_rss_all();
        default_hook(info);
    }));

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(config.threads)
        .enable_all()
        .build()
        .context("build tokio runtime")?;

    crate::autodetect::log_host_info(config.server);

    // Set by the run below: a run that completed nothing measured nothing, and exiting 0 let
    // a wrapper script read "every connection refused" as a successful bench (#26).
    let measured_nothing = std::sync::atomic::AtomicBool::new(false);
    rt.block_on(async {
        if let Some(secondary) = config.compare {
            // Compare mode (mono-NIC, uses config.server)
            let result = engine::compare::run_compare(config.clone(), secondary).await?;
            if config.json_output {
                // One JSON document on stdout, both sides in it.
                let mut cfg_b = (*config).clone();
                cfg_b.server = secondary;
                let doc = serde_json::json!({
                    "primary":   output::json::json_document(&result.primary, &config),
                    "secondary": output::json::json_document(&result.secondary, &cfg_b),
                });
                println!("{}", serde_json::to_string_pretty(&doc)?);
            } else {
                output::print_output(&result.primary, &config)?;
                engine::compare::print_compare(&result);
            }
        } else if config.servers.len() > 1 {
            // Multi-NIC mode
            let snap = engine::run_multi_nic(config.clone()).await?;
            output::print_output(&snap, &config)?;
            if snap.queries_sent > 0 && snap.queries_completed == 0 {
                measured_nothing.store(true, std::sync::atomic::Ordering::Relaxed);
            }
        } else {
            // Normal or ramp mode (legacy mono-NIC)
            let snap = engine::run(config.clone()).await?;
            output::print_output(&snap, &config)?;
            if snap.queries_sent > 0 && snap.queries_completed == 0 {
                measured_nothing.store(true, std::sync::atomic::Ordering::Relaxed);
            }
        }
        anyhow::Ok(())
    })?;

    if measured_nothing.load(std::sync::atomic::Ordering::Relaxed) {
        eprintln!(
            "[dnsmark] no query completed: nothing was measured. Check that the target is \
             listening on this port and protocol (exit code 2).");
        std::process::exit(2);
    }

    Ok(())
}

#[cfg(test)]
mod multi_target_tests {
    use super::shared_interface;

    #[test]
    fn two_targets_behind_one_interface_are_found_and_distinct_ones_are_not() {
        let ip = |s: &str| s.parse::<std::net::IpAddr>().unwrap();
        let on = |s: &str, i: &str| (ip(s), Some(i.to_string()));
        assert_eq!(shared_interface(&[on("10.0.0.2", "eth0"), on("10.0.1.2", "eth1")]), None);
        assert_eq!(
            shared_interface(&[on("10.0.0.2", "eth0"), on("10.0.1.2", "eth1"), on("10.0.0.3", "eth0")]),
            Some((ip("10.0.0.2"), ip("10.0.0.3"), "eth0".to_string())));
        // Unknown interfaces (loopback, IPv6) are not a conflict with each other.
        assert_eq!(shared_interface(&[(ip("127.0.0.1"), None), (ip("127.0.0.2"), None)]), None);
    }
}

#[cfg(test)]
mod window_tests {
    use super::default_kernel_window;

    #[test]
    fn the_default_window_keeps_the_total_in_flight_bounded() {
        for c in [1, 8, 16, 32] { assert_eq!(default_kernel_window(c), 100, "-c {c}"); }
        assert_eq!(default_kernel_window(64), 50);
        assert_eq!(default_kernel_window(128), 25);
        assert_eq!(default_kernel_window(256), 12);
        for c in [33, 64, 100, 128, 256, 1000, 3200] {
            assert!(c * default_kernel_window(c) <= 3_200, "-c {c}");
        }
        assert_eq!(default_kernel_window(100_000), 1, "never zero: zero means unlimited");
    }
}
