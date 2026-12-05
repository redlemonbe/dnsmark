fn read_topo(cpu_id: usize, file: &str) -> Option<usize> {
    std::fs::read_to_string(format!("/sys/devices/system/cpu/cpu{cpu_id}/topology/{file}"))
        .ok()?
        .trim()
        .parse()
        .ok()
}

/// Returns one logical CPU id per **physical** core, HT siblings excluded.
///
/// Enumerates the real `/sys/devices/system/cpu/cpuN` entries — so it is correct for
/// any SMT width (2/4/8) and for sparse/high CPU ids (e.g. a cgroup cpuset), unlike a
/// `0..N*2` scan. Dedups by **(package, core)**, not `core_id` alone, so cores on a
/// second socket (where `core_id` repeats) are not collapsed.
///
/// Falls back to `0..num_cpus::get_physical()` if `/sys` is unavailable.
pub fn physical_cores() -> Vec<usize> {
    let mut ids: Vec<usize> = match std::fs::read_dir("/sys/devices/system/cpu") {
        Ok(rd) => rd
            .flatten()
            .filter_map(|e| {
                let name = e.file_name().into_string().ok()?;
                let digits = name.strip_prefix("cpu")?;
                if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) {
                    digits.parse::<usize>().ok()
                } else {
                    None
                }
            })
            .collect(),
        Err(_) => return (0..num_cpus::get_physical()).collect(),
    };
    ids.sort_unstable();

    let mut seen = std::collections::HashSet::new();
    let mut cores = Vec::new();
    for cpu_id in ids {
        if let Some(core) = read_topo(cpu_id, "core_id") {
            let pkg = read_topo(cpu_id, "physical_package_id").unwrap_or(0);
            if seen.insert((pkg, core)) {
                cores.push(cpu_id);
            }
        }
    }

    if cores.is_empty() {
        cores = (0..num_cpus::get_physical()).collect();
    }
    cores
}

pub fn read_proc_meminfo_total_and_avail_kb() -> (u64, u64) {
    let content = std::fs::read_to_string("/proc/meminfo").unwrap_or_default();
    let mut total = 0u64;
    let mut avail = 0u64;
    for line in content.lines() {
        if let Some(rest) = line.strip_prefix("MemTotal:") {
            total = rest
                .split_whitespace()
                .next()
                .and_then(|v| v.parse().ok())
                .unwrap_or(0);
        } else if let Some(rest) = line.strip_prefix("MemAvailable:") {
            avail = rest
                .split_whitespace()
                .next()
                .and_then(|v| v.parse().ok())
                .unwrap_or(0);
        }
    }
    (total, avail)
}

/// True if an `AF_XDP` socket can be *opened*: a capability hint for the `--xdp` guard, not a
/// guarantee that the attach will succeed (a container, missing BPF privileges or a virtual
/// interface can still fail later, with their own message).
#[cfg(feature = "xdp")]
pub fn af_xdp_socket_available() -> bool {
    // SAFETY: plain socket(2) / close(2) on a descriptor this function owns.
    let fd = unsafe { libc::socket(44 /* AF_XDP */, libc::SOCK_RAW, 0) };
    if fd >= 0 { unsafe { libc::close(fd) }; }
    fd >= 0
}

/// Returns the NUMA node of a logical CPU ID by reading sysfs topology links.
/// `/sys/devices/system/cpu/cpuN/node*` — the matching symlink gives the node.
pub fn numa_node_for_cpu(cpu_id: usize) -> Option<usize> {
    let dir = format!("/sys/devices/system/cpu/cpu{}", cpu_id);
    for entry in std::fs::read_dir(&dir).ok()? {
        let name = entry.ok()?.file_name();
        let s = name.to_string_lossy();
        if let Some(rest) = s.strip_prefix("node") {
            if let Ok(n) = rest.parse::<usize>() {
                return Some(n);
            }
        }
    }
    None
}

/// Returns the NUMA node closest to a network interface's PCIe slot.
/// Reads `/sys/class/net/<iface>/device/numa_node`.
/// Returns `None` for loopback, virtual interfaces, or single-NUMA systems.
pub fn numa_node_for_iface(iface: &str) -> Option<usize> {
    let path = format!("/sys/class/net/{}/device/numa_node", iface);
    let s = std::fs::read_to_string(&path).ok()?;
    let n: i32 = s.trim().parse().ok()?;
    if n < 0 { None } else { Some(n as usize) }
}

/// Find the network interface that routes to `addr` via `/proc/net/route`.
/// Returns the default-route interface if no specific route matches.
pub fn iface_for_addr(addr: std::net::IpAddr) -> Option<String> {
    let content = std::fs::read_to_string("/proc/net/route").ok()?;
    // loopback — always lo, no useful NUMA info
    if addr.is_loopback() { return None; }
    let v4 = match addr {
        std::net::IpAddr::V4(a) => u32::from(a),
        std::net::IpAddr::V6(_) => {
            // The /proc/net/route lookup is IPv4-only, so we cannot map an IPv6 target
            // to its NIC/NUMA node — NUMA-local pinning is skipped. Warn once.
            static WARN_ONCE: std::sync::Once = std::sync::Once::new();
            WARN_ONCE.call_once(|| eprintln!(
                "[dnsmark] IPv6 target: NUMA-local CPU pinning skipped (route lookup is \
                 IPv4-only); workers still run, just not NUMA-pinned"));
            return None;
        }
    };
    route_iface(&content, v4)
}

/// The interface of the most specific route of a `/proc/net/route` table that covers `v4`
/// (longest prefix; the table is not sorted that way, so the first match is not the answer:
/// with `10.0.0.0/8 -> eth0` listed before `10.1.2.0/24 -> eth1`, 10.1.2.5 leaves by eth1).
/// Routes that are down or of type reject, and lines that do not parse, are skipped.
pub fn route_iface(table: &str, v4: u32) -> Option<String> {
    const RTF_UP: u32 = 0x1;
    const RTF_REJECT: u32 = 0x200;
    let mut best: Option<(u32, &str)> = None;
    for line in table.lines().skip(1) {
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() < 8 { continue; } // the mask is column 8
        let hex = |s: &str| u32::from_str_radix(s, 16).ok();
        let (Some(dest), Some(flags), Some(mask)) = (hex(cols[1]), hex(cols[3]), hex(cols[7])) else { continue };
        let (dest, mask) = (u32::from_be(dest), u32::from_be(mask));
        if flags & RTF_UP == 0 || flags & RTF_REJECT != 0 { continue; }
        if (v4 & mask) != (dest & mask) { continue; }
        let len = mask.count_ones();
        if best.is_none_or(|(l, _)| len > l) { best = Some((len, cols[0])); }
    }
    best.map(|(_, iface)| iface.to_string())
}

/// All logical CPUs (incl. HT siblings) belonging to NUMA `node`, from
/// `/sys/devices/system/node/nodeN/cpulist` (e.g. "1,3,5-9,41-49").
pub fn logical_cpus_for_node(node: usize) -> Vec<usize> {
    let s = std::fs::read_to_string(format!("/sys/devices/system/node/node{node}/cpulist"))
        .unwrap_or_default();
    let mut v = Vec::new();
    for part in s.trim().split(',') {
        if part.is_empty() { continue; }
        if let Some((a, b)) = part.split_once('-') {
            if let (Ok(a), Ok(b)) = (a.trim().parse::<usize>(), b.trim().parse::<usize>()) {
                v.extend(a..=b);
            }
        } else if let Ok(a) = part.trim().parse::<usize>() {
            v.push(a);
        }
    }
    v
}

/// Physical cores sorted by NUMA locality to `preferred_node`.
/// NUMA-local cores come first; remote cores follow.
/// Falls back to `physical_cores()` when NUMA info is unavailable.
pub fn physical_cores_numa_sorted(preferred_node: Option<usize>) -> Vec<usize> {
    numa_sorted(physical_cores(), preferred_node)
}

/// Reorder `cores` so the ones on `preferred_node` come first; the relative order inside
/// each group is kept. No-op when the node is unknown.
pub fn numa_sorted(cores: Vec<usize>, preferred_node: Option<usize>) -> Vec<usize> {
    let Some(preferred) = preferred_node else { return cores; };
    let (mut local, remote): (Vec<usize>, Vec<usize>) = cores
        .into_iter()
        .partition(|&cpu| numa_node_for_cpu(cpu) == Some(preferred));
    local.extend(remote);
    local
}

/// The CPUs this process may run on (`sched_getaffinity`): the mask inherited from
/// `taskset`, a cpuset cgroup or a container. Empty when it cannot be read.
pub fn allowed_cpus() -> Vec<usize> {
    #[cfg(target_os = "linux")]
    {
        // SAFETY: `set` is a plain bitmask, zero-initialised and sized as the kernel
        // expects; sched_getaffinity only writes into it.
        unsafe {
            let mut set: libc::cpu_set_t = std::mem::zeroed();
            if libc::sched_getaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &mut set) != 0 {
                return Vec::new();
            }
            (0..libc::CPU_SETSIZE as usize).filter(|&c| libc::CPU_ISSET(c, &set)).collect()
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        Vec::new()
    }
}

/// Keep one logical CPU per physical core. `cpus` yields `(cpu, package, core)`; the first
/// CPU listed for a `(package, core)` pair wins, later SMT siblings are dropped.
pub fn one_cpu_per_core(cpus: impl IntoIterator<Item = (usize, usize, usize)>) -> Vec<usize> {
    let mut seen = std::collections::HashSet::new();
    cpus.into_iter()
        .filter(|&(_, pkg, core)| seen.insert((pkg, core)))
        .map(|(cpu, _, _)| cpu)
        .collect()
}

/// One logical CPU per physical core, chosen only among `allowed`. This is what worker
/// pinning must use: `physical_cores()` enumerates the whole machine and so hands out
/// cores the process was told to stay off (#20).
pub fn physical_cores_within(allowed: &[usize]) -> Vec<usize> {
    let mut ids = allowed.to_vec();
    ids.sort_unstable();
    one_cpu_per_core(ids.into_iter().filter_map(|cpu| {
        let core = read_topo(cpu, "core_id")?;
        Some((cpu, read_topo(cpu, "physical_package_id").unwrap_or(0), core))
    }))
}

// ── Host environment capture (issue #6) ─────────────────────────────────────

/// First "model name" line from /proc/cpuinfo (x86); None on arches without it.
pub fn cpu_model_name() -> Option<String> {
    let txt = std::fs::read_to_string("/proc/cpuinfo").ok()?;
    for line in txt.lines() {
        if let Some(v) = line.strip_prefix("model name") {
            return Some(v.trim_start_matches([':', ' ', '\t']).trim().to_string());
        }
    }
    None
}

/// Number of NUMA nodes (`/sys/devices/system/node/nodeN`); 1 if unknown.
pub fn numa_node_count() -> usize {
    let mut n = 0usize;
    if let Ok(rd) = std::fs::read_dir("/sys/devices/system/node") {
        for e in rd.flatten() {
            if let Some(name) = e.file_name().to_str() {
                if name.len() > 4 && name.starts_with("node")
                    && name[4..].chars().all(|c| c.is_ascii_digit())
                {
                    n += 1;
                }
            }
        }
    }
    n.max(1)
}

/// Kernel driver bound to `iface` (basename of `.../device/driver`).
pub fn nic_driver(iface: &str) -> Option<String> {
    let link = std::fs::read_link(format!("/sys/class/net/{iface}/device/driver")).ok()?;
    link.file_name()?.to_str().map(|s| s.to_string())
}

/// Link speed in Mb/s from `/sys/class/net/<if>/speed` (None if down/unknown).
pub fn nic_speed_mbps(iface: &str) -> Option<u64> {
    let s = std::fs::read_to_string(format!("/sys/class/net/{iface}/speed")).ok()?;
    match s.trim().parse::<i64>().ok()? {
        v if v > 0 => Some(v as u64),
        _ => None,
    }
}

/// Current RX ring size out of `ethtool -g <iface>` output.
fn parse_rx_ring(ethtool_g: &str) -> Option<u64> {
    let current = ethtool_g.split("Current hardware settings").nth(1)?;
    current.lines()
        .find_map(|l| l.trim().strip_prefix("RX:"))
        .and_then(|v| v.trim().parse::<u64>().ok())
}

/// RX ring size (descriptors per queue) and number of RX queues of `iface`. `None` when the
/// driver does not report a ring (loopback, veth) or `ethtool` is missing.
pub fn rx_ring(iface: &str) -> Option<(u64, u64)> {
    let out = std::process::Command::new("ethtool").args(["-g", iface]).output().ok()?;
    if !out.status.success() { return None; }
    let ring = parse_rx_ring(&String::from_utf8_lossy(&out.stdout))?;
    let queues = std::fs::read_dir(format!("/sys/class/net/{iface}/queues")).ok()?
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().starts_with("rx-"))
        .count() as u64;
    if ring == 0 || queues == 0 { None } else { Some((ring, queues)) }
}

/// Whether `in_flight` queries outstanding at once are enough for their replies to overflow
/// the generator's own RX rings.
///
/// Measured on an X710 (i40e), 8 queues of 512 descriptors = 4,096, kernel UDP closed loop at
/// 2.2 to 3.5 M q/s (#25): no reply dropped by the NIC at 640 and 800 in flight, drops from
/// 1,600 up (0.01 % of the queries, 0.03 % at 3,200, 0.07 % at 12,800). The replies to one
/// batch come back together, and RSS does not spread them evenly: the rings overflow long
/// before the window equals their total capacity. The threshold is a quarter of it.
pub fn window_may_overflow_rx(in_flight: u64, ring: u64, queues: u64) -> bool {
    in_flight > ring.saturating_mul(queues) / 4
}

/// JSON snapshot of the **generator** host + the egress NIC toward `target`.
pub fn host_info_json(target: std::net::IpAddr) -> serde_json::Value {
    let (mem_total_kb, _) = read_proc_meminfo_total_and_avail_kb();
    let nic = iface_for_addr(target).map(|ifc| serde_json::json!({
        "iface":      ifc,
        "driver":     nic_driver(&ifc),
        "speed_mbps": nic_speed_mbps(&ifc),
        "numa_node":  numa_node_for_iface(&ifc),
    }));
    serde_json::json!({
        "role": "generator (the host running dnsmark)",
        "cpu": {
            "model":           cpu_model_name(),
            "physical_cores":  num_cpus::get_physical(),
            "logical_threads": num_cpus::get(),
        },
        "numa_nodes":   numa_node_count(),
        "mem_total_mb": mem_total_kb / 1024,
        "nic":          nic,
    })
}

/// One-line host banner at startup (stderr), companion to `log_simd_info()`.
pub fn log_host_info(target: std::net::IpAddr) {
    let model = cpu_model_name().unwrap_or_else(|| "unknown CPU".into());
    let nic = iface_for_addr(target)
        .map(|i| format!("{} ({}, {})",
            i,
            nic_driver(&i).unwrap_or_else(|| "?".into()),
            nic_speed_mbps(&i).map(|s| format!("{s}Mb/s")).unwrap_or_else(|| "?".into())))
        .unwrap_or_else(|| "n/a".into());
    // `get_physical` counts the machine's cores while `get` already follows the affinity
    // mask and the cgroup: printing them side by side as "64c/4t" read as a 64-core host
    // with 4 threads. Say which figure is the host's and which is this run's.
    let allowed = allowed_cpus();
    let usable_logical = if allowed.is_empty() { num_cpus::get() } else { allowed.len() };
    let usable_physical = physical_cores_within(&allowed).len();
    let here = if usable_logical < num_cpus::get_physical() {
        format!(" | this run: {} logical CPU(s) on {} core(s)",
            usable_logical,
            if usable_physical > 0 { usable_physical } else { usable_logical })
    } else {
        String::new()
    };
    eprintln!(
        "[dnsmark] host: {} ({} cores, {} NUMA node(s)){} | egress NIC: {}",
        model, num_cpus::get_physical(), numa_node_count(), here, nic
    );
}

#[cfg(test)]
mod affinity_tests {
    use super::*;

    #[test]
    fn worker_cores_are_taken_only_from_the_allowed_cpus_one_per_physical_core() {
        // 4 cores x 2 threads, siblings numbered cpu and cpu+4; the process is allowed
        // CPUs 2,3 and their siblings 6,7 only (e.g. `taskset -c 2,3,6,7`).
        let allowed = [2usize, 3, 6, 7];
        let topo = allowed.iter().map(|&cpu| (cpu, 0usize, cpu % 4));
        assert_eq!(one_cpu_per_core(topo), vec![2, 3]);
    }

    #[test]
    fn a_core_whose_first_sibling_is_masked_out_is_still_usable_through_the_other() {
        // Only the second SMT thread of core 1 is allowed: the core must not be lost.
        let topo = [(0usize, 0usize, 0usize), (5, 0, 1)];
        assert_eq!(one_cpu_per_core(topo), vec![0, 5]);
    }

    #[test]
    fn the_same_core_id_on_two_packages_is_two_cores() {
        let topo = [(0usize, 0usize, 0usize), (1, 1, 0)];
        assert_eq!(one_cpu_per_core(topo), vec![0, 1]);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_selected_worker_cores_never_leave_the_inherited_mask() {
        let allowed = allowed_cpus();
        assert!(!allowed.is_empty());
        let cores = physical_cores_within(&allowed);
        assert!(!cores.is_empty());
        assert!(cores.iter().all(|c| allowed.contains(c)), "{cores:?} not within {allowed:?}");
    }
}

#[cfg(test)]
mod rx_ring_tests {
    use super::{parse_rx_ring, window_may_overflow_rx};

    #[test]
    fn the_current_ring_size_is_read_not_the_maximum() {
        let out = "Ring parameters for enp1s0f0np0:\nPre-set maximums:\nRX:\t\t\t8160\nRX Mini:\t\tn/a\n\
                   RX Jumbo:\t\tn/a\nTX:\t\t\t8160\nCurrent hardware settings:\nRX:\t\t\t512\n\
                   RX Mini:\t\tn/a\nRX Jumbo:\t\tn/a\nTX:\t\t\t512\n";
        assert_eq!(parse_rx_ring(out), Some(512));
        assert_eq!(parse_rx_ring("Ring parameters for lo:\n"), None);
        assert_eq!(parse_rx_ring("Current hardware settings:\nRX:\t\tn/a\n"), None);
    }

    #[test]
    fn the_note_matches_what_was_measured_on_8_queues_of_512() {
        // No NIC drop measured at 640 and 800 in flight; drops measured from 1,600 up.
        for quiet in [640, 800] { assert!(!window_may_overflow_rx(quiet, 512, 8), "{quiet}"); }
        for lossy in [1_600, 3_200, 6_400, 12_800] { assert!(window_may_overflow_rx(lossy, 512, 8), "{lossy}"); }
        // A ring of 4,096 took the default window without loss at every client count tried.
        assert!(!window_may_overflow_rx(6_400, 4_096, 8));
    }
}

#[cfg(test)]
mod route_tests {
    use super::route_iface;

    const TABLE: &str = "Iface\tDestination\tGateway \tFlags\tRefCnt\tUse\tMetric\tMask\t\tMTU\tWindow\tIRTT
eth0\t00000000\t0108A8C0\t0003\t0\t0\t0\t00000000\t0\t0\t0
eth0\t0000000A\t00000000\t0001\t0\t0\t0\t000000FF\t0\t0\t0
eth1\t0002010A\t00000000\t0001\t0\t0\t0\t00FFFFFF\t0\t0\t0
eth2\t0003010A\t00000000\t0201\t0\t0\t0\t00FFFFFF\t0\t0\t0
eth3\t0004010A\t00000000\t0000\t0\t0\t0\t00FFFFFF\t0\t0\t0
bad\tzz\t00000000\t0001\t0\t0\t0\tqq\t0\t0\t0
";
    fn ip(a: u8, b: u8, c: u8, d: u8) -> u32 { u32::from(std::net::Ipv4Addr::new(a, b, c, d)) }

    #[test]
    fn the_most_specific_route_wins_whatever_its_place_in_the_table() {
        assert_eq!(route_iface(TABLE, ip(10, 1, 2, 5)).as_deref(), Some("eth1"));
        assert_eq!(route_iface(TABLE, ip(10, 9, 9, 9)).as_deref(), Some("eth0"));
        assert_eq!(route_iface(TABLE, ip(192, 0, 2, 1)).as_deref(), Some("eth0"), "default route");
    }

    #[test]
    fn a_rejecting_or_down_route_and_an_unreadable_line_route_nothing() {
        assert_eq!(route_iface(TABLE, ip(10, 1, 3, 5)).as_deref(), Some("eth0"), "reject route skipped");
        assert_eq!(route_iface(TABLE, ip(10, 1, 4, 5)).as_deref(), Some("eth0"), "down route skipped");
        assert_eq!(route_iface("Iface\nbad\tzz\t0\t0001\t0\t0\t0\tqq\n", ip(1, 2, 3, 4)), None);
    }
}
