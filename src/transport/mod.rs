pub mod doq;
pub mod dot;
pub mod stream;
pub mod tcp;
pub mod udp;
pub mod wire_latency;
#[cfg(feature = "xdp")]
pub mod xdp;

pub use doq::run_doq_worker;
pub use dot::run_dot_worker;
pub use tcp::run_tcp_worker;
pub use udp::run_udp_worker;

#[cfg(target_os = "linux")]
static PINNED_CORES: std::sync::OnceLock<Vec<usize>> = std::sync::OnceLock::new();

/// Affinity mask the process started with (taskset / cpuset / container), captured before
/// we narrow it ourselves. Every pinning decision stays inside it.
#[cfg(target_os = "linux")]
static INHERITED_CPUS: std::sync::OnceLock<Vec<usize>> = std::sync::OnceLock::new();

#[cfg(target_os = "linux")]
fn inherited_cpus() -> &'static [usize] {
    INHERITED_CPUS.get_or_init(crate::autodetect::allowed_cpus)
}

/// Cores the workers may be pinned to: one logical CPU per physical core, inside the
/// inherited affinity mask, NIC-local NUMA node first.
#[cfg(target_os = "linux")]
fn worker_cores(numa_node: Option<usize>) -> Vec<usize> {
    let allowed = inherited_cpus();
    let within = crate::autodetect::physical_cores_within(allowed);
    if within.is_empty() {
        // Mask or topology unreadable: fall back to the whole-machine enumeration.
        crate::autodetect::physical_cores_numa_sorted(numa_node)
    } else {
        crate::autodetect::numa_sorted(within, numa_node)
    }
}

/// Number of cores workers can be pinned to (>= 1). This bounds the worker-thread count:
/// more busy-polling threads than cores only makes them preempt each other.
/// Time between two sends of one of `shares` equal senders that together offer `total_qps`
/// (zero when the rate is unlimited). The rate is shared out here, in floating point, at the
/// point of use: dividing it once into an integer per-sender rate lost the remainder
/// (`-Q 1000 -c 64` offered 960) and could not go below one query per second and per client
/// (`-Q 50 -c 64` offered 64).
pub fn send_interval(total_qps: u64, shares: usize) -> std::time::Duration {
    if total_qps == 0 { return std::time::Duration::ZERO; }
    std::time::Duration::from_secs_f64(shares.max(1) as f64 / total_qps as f64)
}

/// The wildcard address of `peer`'s family, port 0: what a client socket binds to before it
/// connects. Binding `0.0.0.0` whatever the target made every IPv6 target unreachable.
pub fn wildcard_for(peer: &std::net::SocketAddr) -> std::net::SocketAddr {
    match peer {
        std::net::SocketAddr::V4(_) => (std::net::Ipv4Addr::UNSPECIFIED, 0).into(),
        std::net::SocketAddr::V6(_) => (std::net::Ipv6Addr::UNSPECIFIED, 0).into(),
    }
}

pub fn worker_core_count() -> usize {
    #[cfg(target_os = "linux")]
    {
        PINNED_CORES.get_or_init(|| worker_cores(None)).len().max(1)
    }
    #[cfg(not(target_os = "linux"))]
    {
        num_cpus::get_physical().max(1)
    }
}

/// The CPUs the workers are pinned to, in pinning order (one logical CPU per physical core).
pub fn worker_cpus() -> Vec<usize> {
    #[cfg(target_os = "linux")]
    {
        PINNED_CORES.get_or_init(|| worker_cores(None)).clone()
    }
    #[cfg(not(target_os = "linux"))]
    {
        Vec::new()
    }
}

/// Physical cores the workers may use, NUMA-sorted for `node` and never outside the affinity
/// mask the process started with. The AF_XDP path picks its own cores (one worker per NIC
/// queue, NIC-local) and used to enumerate the whole machine: `taskset -c 48-63 dnsmark --xdp`
/// then pinned its workers to cores 32-39 (#27).
#[cfg(feature = "xdp")]
pub fn allowed_cores_for_node(node: Option<usize>) -> Vec<usize> {
    #[cfg(target_os = "linux")]
    { worker_cores(node) }
    #[cfg(not(target_os = "linux"))]
    { let _ = node; Vec::new() }
}

/// Initialize CPU pinning with NUMA awareness.
/// Call once at startup, after tracing is initialized, before spawning workers.
/// `server` is used to detect the egress NIC and its NUMA node.
pub fn init_cpu_pinning(server: std::net::IpAddr) {
    #[cfg(target_os = "linux")]
    {
        PINNED_CORES.get_or_init(|| {
            let iface = crate::autodetect::iface_for_addr(server);
            let numa_node = iface.as_deref().and_then(crate::autodetect::numa_node_for_iface);
            let cores = worker_cores(numa_node);
            let total = cores.len();
            match (iface.as_deref(), numa_node) {
                (Some(iface), Some(node)) => {
                    let local = cores.iter()
                        .filter(|&&c| crate::autodetect::numa_node_for_cpu(c) == Some(node))
                        .count();
                    tracing::info!(
                        "[CPU] NUMA pinning: NIC {} on node {}, {}/{} cores NUMA-local",
                        iface, node, local, total
                    );
                }
                (Some(iface), None) => {
                    tracing::info!(
                        "[CPU] CPU pinning: {} — single-NUMA, {} physical cores",
                        iface, total
                    );
                }
                _ => {
                    tracing::info!(
                        "[CPU] CPU pinning: {} physical cores (no NUMA iface detected)",
                        total
                    );
                }
            }
            cores
        });
    }
    #[cfg(not(target_os = "linux"))]
    let _ = server;
}

/// Auto-NUMA: confine the whole process to the NIC's NUMA node — CPUs and memory —
/// so the user never needs `numactl --cpunodebind=N --membind=N`. Without this, a
/// 20-worker auto run on a 2-node host spreads half its TX threads onto the remote
/// node (QPI-bound, slower egress); the manual numactl recovered it. This makes it
/// automatic. SINGLE-NIC ONLY: with multiple NICs on different nodes, confining to one
/// node would starve the others — there each stack must pin to its own NIC's node.
#[cfg(target_os = "linux")]
pub fn confine_to_nic_node(server: std::net::IpAddr) {
    let Some(iface) = crate::autodetect::iface_for_addr(server) else { return; };
    let Some(node)  = crate::autodetect::numa_node_for_iface(&iface) else { return; };

    // CPUs: restrict process affinity to all logical CPUs of the NIC node (= --cpunodebind).
    // Never widen the mask we were started with: keep only the node's CPUs that are also
    // allowed. If none is (the user pinned us to another node on purpose), leave both the
    // affinity and the memory policy alone.
    let allowed = inherited_cpus();
    let cpus: Vec<usize> = crate::autodetect::logical_cpus_for_node(node)
        .into_iter()
        .filter(|c| allowed.is_empty() || allowed.contains(c))
        .collect();
    if cpus.is_empty() {
        tracing::info!("[CPU] auto-NUMA skipped: NIC node {} is outside the allowed CPUs", node);
        return;
    }
    // Both results were dropped and the line below said "confined" either way, so a run
    // that stayed on every core read exactly like one that had been confined.
    let pinned = unsafe {
        let mut set: libc::cpu_set_t = std::mem::zeroed();
        libc::CPU_ZERO(&mut set);
        for &c in &cpus { if c < libc::CPU_SETSIZE as usize { libc::CPU_SET(c, &mut set); } }
        libc::sched_setaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &set) == 0
    };
    if !pinned {
        let e = std::io::Error::last_os_error();
        tracing::warn!("[CPU] auto-NUMA: could not confine the process to node {}: {} \
                        - it runs on every allowed CPU", node, e);
    }
    // Memory: bind allocations to the NIC node (= --membind). MPOL_BIND, single-node mask.
    // Set on the main thread before any worker spawns → child threads inherit the policy.
    let membound = if node < 64 {
        let nodemask: u64 = 1u64 << node;
        const MPOL_BIND: libc::c_int = 2;
        let rc = unsafe {
            libc::syscall(libc::SYS_set_mempolicy, MPOL_BIND,
                &nodemask as *const u64, 64u64)
        };
        if rc != 0 {
            let e = std::io::Error::last_os_error();
            tracing::warn!("[CPU] auto-NUMA: memory is not bound to node {}: {}", node, e);
        }
        rc == 0
    } else {
        false
    };
    tracing::info!(
        "[CPU] auto-NUMA: node {} ({} logical CPUs), affinity {}, membind {} \
         — no numactl needed",
        node, cpus.len(),
        if pinned { "set" } else { "NOT set" },
        if membound { "set" } else { "NOT set" },
    );
}

#[cfg(not(target_os = "linux"))]
pub fn confine_to_nic_node(_server: std::net::IpAddr) {}

/// Pin the calling OS thread to a physical core (HT siblings excluded) inside the
/// affinity mask the process inherited.
/// Uses the NUMA-sorted core list from `init_cpu_pinning()` if called first,
/// otherwise falls back to plain physical core order.
/// No-op on non-Linux targets.
pub fn pin_to_cpu(worker_id: usize) {
    #[cfg(target_os = "linux")]
    {
        let cores = PINNED_CORES.get_or_init(|| worker_cores(None));
        if cores.is_empty() { return; }
        let cpu_id = cores[worker_id % cores.len()];
        if cpu_id >= libc::CPU_SETSIZE as usize { return; } // CPU_SET would index out of bounds
        unsafe {
            let mut set: libc::cpu_set_t = std::mem::zeroed();
            libc::CPU_ZERO(&mut set);
            libc::CPU_SET(cpu_id, &mut set);
            libc::sched_setaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &set);
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = worker_id;
}

#[cfg(feature = "xdp")]
/// `a = a.saturating_sub(n)` on a shared counter. A plain CAS loop: `fetch_update` is
/// deprecated in favour of `try_update`, which the crate's MSRV (1.82) does not have.
pub fn atomic_saturating_sub(a: &std::sync::atomic::AtomicUsize, n: usize) {
    use std::sync::atomic::Ordering::Relaxed;
    let mut cur = a.load(Relaxed);
    while let Err(seen) = a.compare_exchange_weak(cur, cur.saturating_sub(n), Relaxed, Relaxed) {
        cur = seen;
    }
}

#[cfg(all(test, feature = "xdp"))]
mod atomic_tests {
    #[test]
    fn an_in_flight_counter_never_goes_below_zero() {
        let a = std::sync::atomic::AtomicUsize::new(5);
        super::atomic_saturating_sub(&a, 3);
        assert_eq!(a.load(std::sync::atomic::Ordering::Relaxed), 2);
        super::atomic_saturating_sub(&a, 10);
        assert_eq!(a.load(std::sync::atomic::Ordering::Relaxed), 0);
    }
}

#[cfg(test)]
mod rate_share_tests {
    use super::send_interval;

    #[test]
    fn a_rate_is_shared_between_clients_without_losing_its_remainder() {
        for (total, clients) in [(1000u64, 64usize), (50, 64), (5, 8), (1_000_000, 16), (7, 1)] {
            let offered = clients as f64 / send_interval(total, clients).as_secs_f64();
            assert!((offered - total as f64).abs() < total as f64 * 1e-6, "-Q {total} -c {clients}: {offered}");
        }
    }

    #[test]
    fn an_unlimited_rate_has_no_interval() {
        assert!(send_interval(0, 16).is_zero());
    }
}
