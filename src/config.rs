use std::net::IpAddr;
use std::path::PathBuf;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Protocol {
    Udp,
    Tcp,
    Dot,
    Doq,
}

impl Protocol {
    pub fn from_str(s: &str) -> anyhow::Result<Self> {
        match s.to_lowercase().as_str() {
            "udp" => Ok(Self::Udp),
            "tcp" => Ok(Self::Tcp),
            "dot" => Ok(Self::Dot),
            "doq" | "quic" => Ok(Self::Doq),
            other => anyhow::bail!("unknown protocol '{}', use udp|tcp|dot|doq", other),
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Udp => "UDP",
            Self::Tcp => "TCP",
            Self::Dot => "DoT",
            Self::Doq => "DoQ",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Config {
    /// Primary target (first -s). Kept for backward-compat with mono-NIC code paths.
    pub server: IpAddr,
    /// All targets including primary. Multi-NIC: one XDP stack per entry.
    /// Single entry = legacy mono-NIC behaviour (no code-path change).
    pub servers: Vec<IpAddr>,
    /// Every target of the whole run (multi-NIC, --compare), whichever one this stack drives:
    /// AF_XDP stacks whose NICs sit on the same NUMA node share that node's cores.
    pub run_targets: Vec<IpAddr>,
    pub port: u16,
    pub query_file: Option<PathBuf>,
    pub concurrent: usize,
    pub qps: u64,
    pub duration_secs: u64,
    pub timeout_ms: u64,
    pub threads: usize,
    /// Explicit `-T`: caps the UDP worker threads. `None` = one per usable physical core.
    pub worker_threads: Option<usize>,
    /// First worker core this stack pins to (multi-NIC: one slice of cores per NIC).
    pub worker_core_offset: usize,
    pub quiet: bool,
    /// `--verify`: check each reply's question section against the names sent.
    pub verify: bool,
    pub verbose: bool,
    pub stats_interval_secs: u64,
    pub ramp: bool,
    pub random: bool,
    pub random_domain: String,
    /// Hash every query name sent and report the number of distinct ones (verification).
    pub verify_unique: bool,
    pub random_qtype: u16,
    pub compare: Option<IpAddr>,
    pub protocol: Protocol,
    pub json_output: bool,
    pub csv_file: Option<PathBuf>,
    pub no_tui: bool,
    pub force_xdp: bool,
    /// DoT and DoQ: accept any certificate from the target.
    pub tls_insecure: bool,
    /// Leave the NIC's queue interrupts where they are (see `irq.rs`).
    pub no_irq_steering: bool,
    /// Kernel UDP: one datagram per send, in corpus order (no segmented sends).
    pub no_gso: bool,
    /// Kernel UDP: set the NIC's queue count for the run (`Some(0)` = one per worker core).
    pub nic_queues: Option<usize>,
    /// Max outstanding queries per client, i.e. per socket (0 = unlimited).
    pub max_outstanding: usize,
    /// Show per-NIC stats breakdown in multi-NIC mode.
    pub nic_stats: bool,
    /// `--edns`: advertised UDP payload size of an OPT RR carried by every query, DO bit
    /// clear. `None` sends no OPT at all, which is what every release before 1.0.5 did.
    pub edns_bufsize: Option<u16>,
}

#[cfg(test)]
impl Config {
    /// A plain kernel-UDP configuration for unit tests.
    pub fn for_tests(qps: u64, ramp: bool) -> Self {
        let server: IpAddr = "192.0.2.1".parse().unwrap();
        Config {
            server, servers: vec![server], run_targets: vec![server], port: 53, query_file: None,
            concurrent: 8, qps, duration_secs: 5, timeout_ms: 3000, threads: 1,
            worker_threads: None, worker_core_offset: 0, quiet: true, verify: false, verbose: false,
            stats_interval_secs: 0, ramp, random: false, random_domain: String::new(),
            verify_unique: false, random_qtype: 1, compare: None, protocol: Protocol::Udp,
            json_output: false, csv_file: None, no_tui: true, force_xdp: false,
            tls_insecure: false, no_irq_steering: true, no_gso: false, nic_queues: None, max_outstanding: 100, nic_stats: false,
            edns_bufsize: None,
        }
    }
}
