// Kernel-transport receive path: where the NIC's queue interrupts run.
//
// On the kernel transport nearly all of a run is kernel time (measured, X710, 16 worker
// cores: 1 to 4 % user, 91 to 95 % system on the worker CPUs), and the receive half of it runs
// in softirq context on whatever CPU the NIC queue's interrupt is routed to. Left to the
// kernel's default, those interrupts land on a few CPUs of the NIC's node, some of them the
// worker CPUs themselves: the softirq CPUs sit at 100 %, the workers that share a CPU with
// them are starved (one measured at 0 % of its CPU), and throughput is bounded there.
//
// Same bench, same binary, 5 s, two runs, M q/s (64 clients / 256 clients):
//
//   8 queues, kernel default (4 on worker CPUs, 4 on SMT siblings)   3.38 3.35 / 3.16 3.26
//   8 queues on worker CPUs                                          3.11 3.09 / 2.86 2.93
//   16 queues on the 16 worker CPUs                                  3.35 3.36 / 3.00 3.12
//   8 queues on SMT siblings of worker cores                         3.85 3.72 / 3.82 3.83
//   16 queues, one per worker core, on its SMT sibling               4.38 4.33 / 4.15 4.10
//
// So for the duration of a closed-loop kernel-UDP run the queue interrupts are moved to the
// SMT siblings of the worker cores - the hardware threads the workers leave idle, on the
// cores they already occupy - and put back when the run ends: the mask AND the CPU the
// kernel had chosen in it.
//
// Limits, stated in the docs too: the sibling may be outside the affinity mask dnsmark was
// started with (same physical cores, other hardware threads); irqbalance or a second
// dnsmark can move the same interrupts meanwhile; after SIGKILL nothing is put back.

use std::collections::{BTreeMap, BTreeSet};

/// Interrupt numbers that belong to the PCI device behind `nic`
/// (`/sys/class/net/<nic>/device/msi_irqs/`). Ownership is read there, not guessed from the
/// vector names: `wan-backup-TxRx-0` could be queue 0 of `wan-backup` or of a `backup`
/// interface driven by something called `wan`.
pub fn device_irqs(nic: &str) -> BTreeSet<u32> {
    std::fs::read_dir(format!("/sys/class/net/{nic}/device/msi_irqs"))
        .map(|d| d.filter_map(|e| e.ok()?.file_name().to_str()?.parse::<u32>().ok()).collect())
        .unwrap_or_default()
}

/// Receive (or combined) queue interrupts among `owned`, out of `/proc/interrupts`:
/// (queue, irq), by queue.
pub fn queue_irqs(proc_interrupts: &str, owned: &BTreeSet<u32>) -> Vec<(u32, u32)> {
    let mut by_queue: BTreeMap<u32, u32> = BTreeMap::new();
    for line in proc_interrupts.lines() {
        let Some(name) = line.split_whitespace().last() else { continue };
        let Some(irq) = line.trim_start().split(':').next().and_then(|s| s.trim().parse::<u32>().ok()) else { continue };
        if !owned.contains(&irq) { continue; }
        if let Some(queue) = queue_of(name) {
            by_queue.entry(queue).or_insert(irq);
        }
    }
    by_queue.into_iter().collect()
}

/// True when a device has transmit-only vectors (`eth0-tx-3`): its transmit completions do
/// not run on the receive vectors, so moving those says nothing about where a transmit
/// queue completes.
pub fn has_transmit_only_vectors(proc_interrupts: &str, owned: &BTreeSet<u32>) -> bool {
    proc_interrupts.lines().any(|line| {
        let Some(name) = line.split_whitespace().last() else { return false };
        let Some(irq) = line.trim_start().split(':').next().and_then(|s| s.trim().parse::<u32>().ok()) else { return false };
        owned.contains(&irq) && name.rsplit_once('-').is_some_and(|(head, n)| n.parse::<u32>().is_ok() && is_transmit_only(head))
    })
}

fn is_transmit_only(vector_head: &str) -> bool {
    let lower = vector_head.to_ascii_lowercase();
    lower.ends_with("-tx") && !lower.ends_with("-rx-tx")
}

/// The queue number a vector name ends with (`i40e-eth0-TxRx-3`, `eth0-rx-3`, `eth0-3`).
/// `None` for a transmit-only vector, which receives nothing, and for a vector without a
/// queue number (a driver's control interrupt).
fn queue_of(vector: &str) -> Option<u32> {
    let (head, queue) = vector.rsplit_once('-')?;
    let queue = queue.parse::<u32>().ok()?;
    if is_transmit_only(head) { return None; }
    // A number at the end is not enough: a driver's own vectors are named the same way
    // (`i40e-eth0-fdir-3`), and steering one of those moves an interrupt that carries no
    // reply while leaving a real queue where it was. Reject the heads known not to name a
    // ring rather than demand an allow-list, which would silently stop steering on a driver
    // that names its combined rings `i40e-eth0-3`.
    const NOT_A_RING: [&str; 6] = ["fdir", "ctrl", "control", "async", "cmd", "event"];
    let lower = head.to_ascii_lowercase();
    if NOT_A_RING.iter().any(|m| lower.ends_with(m) || lower.ends_with(&format!("{m}s"))) {
        return None;
    }
    Some(queue)
}

/// The NIC whose queues carry the traffic of `iface`: itself when it is a physical device,
/// its single lower device when it is a VLAN (or macvlan) on top of one. `None` for anything
/// else (bridge, bond, loopback): there is no one set of queues to move.
pub fn physical_iface(iface: &str) -> Option<String> {
    let sys = format!("/sys/class/net/{iface}");
    if std::path::Path::new(&format!("{sys}/device")).exists() { return Some(iface.to_string()); }
    let mut lowers = std::fs::read_dir(&sys).ok()?
        .filter_map(|e| e.ok())
        .filter_map(|e| e.file_name().to_str()?.strip_prefix("lower_").map(str::to_string));
    let lower = lowers.next()?;
    if lowers.next().is_some() { return None; }
    std::path::Path::new(&format!("/sys/class/net/{lower}/device")).exists().then_some(lower)
}

/// The other hardware thread of `cpu`'s core, if it has one.
pub fn smt_sibling(cpu: usize) -> Option<usize> {
    let s = std::fs::read_to_string(format!("/sys/devices/system/cpu/cpu{cpu}/topology/thread_siblings_list")).ok()?;
    sibling_in(&s, cpu)
}

/// `thread_siblings_list` is "48,112" or "0-1": the first listed CPU that is not `cpu`.
fn sibling_in(list: &str, cpu: usize) -> Option<usize> {
    for part in list.trim().split(',') {
        let (a, b) = match part.split_once('-') {
            Some((a, b)) => (a.trim().parse::<usize>().ok()?, b.trim().parse::<usize>().ok()?),
            None => { let v = part.trim().parse::<usize>().ok()?; (v, v) }
        };
        if let Some(other) = (a..=b).find(|&c| c != cpu) { return Some(other); }
    }
    None
}

/// Where each queue interrupt goes: queue i on the SMT sibling of worker core i, wrapping
/// when there are more queues than cores. `None` when a core has no sibling (SMT off): the
/// only CPUs left are the workers' own, and putting the softirq there was measured slower.
pub fn plan(queues: &[(u32, u32)], worker_cores: &[usize], sibling: impl Fn(usize) -> Option<usize>) -> Option<Vec<(u32, usize)>> {
    if queues.is_empty() || worker_cores.is_empty() { return None; }
    let targets: Option<Vec<usize>> = worker_cores.iter().map(|&c| sibling(c)).collect();
    let targets = targets?;
    Some(queues.iter().enumerate().map(|(i, &(_, irq))| (irq, targets[i % targets.len()])).collect())
}

/// What an interrupt looked like before it was moved: the mask asked for
/// (`smp_affinity_list`) and the CPU the kernel had chosen inside it
/// (`effective_affinity_list`).
struct Before {
    mask: String,
    effective: String,
}

/// Every interrupt currently moved by this process, by number. Shared by the stacks of one
/// run (an interrupt is moved once) and read by the panic hook: the release profile aborts on
/// panic, so no destructor runs there.
static MOVED: std::sync::Mutex<BTreeMap<u32, Before>> = std::sync::Mutex::new(BTreeMap::new());

fn put_back(irq: u32, before: &Before) {
    let path = format!("/proc/irq/{irq}/smp_affinity_list");
    // Writing the mask alone gives the mask back but leaves the interrupt on the CPU it was
    // moved to whenever that CPU is inside the mask: the kernel keeps the current target when
    // it still fits. Go back to the CPU it was on first, then widen to the mask.
    if !before.effective.is_empty() { let _ = std::fs::write(&path, &before.effective); }
    let _ = std::fs::write(&path, &before.mask);
}

/// Put back everything this process moved. For the panic hook and nothing else: the normal
/// path is the `Drop` of each [`IrqSteering`].
pub fn put_back_all() {
    if let Ok(mut moved) = MOVED.try_lock() {
        for (irq, before) in moved.iter() { put_back(*irq, before); }
        moved.clear();
    }
    if let Ok(mut xps) = XPS_CHANGED.try_lock() {
        for (path, before) in xps.iter() { let _ = std::fs::write(path, before); }
        xps.clear();
    }
    if let Ok(mut queues) = QUEUES_CHANGED.try_lock() {
        for (nic, count, table) in queues.drain(..) { restore_queues(&nic, count, table.as_deref()); }
    }
}

// Transmit side of the same placement (XPS).
//
// A query leaves on the transmit queue the kernel picks for the sending CPU, and its buffer
// is freed by that queue's completion interrupt. Drivers map queue n to CPU n at start-up, so
// worker cores that are not CPUs 0..n have no mapping: the queue then comes from a hash of the
// flow, and the completion runs on some other core's sibling - every buffer is allocated on
// one core and freed on another. Mapping each worker core to the queue whose interrupt was
// just put on its own sibling keeps a query's whole transmit life on one physical core.
// Measured on top of the interrupt move (X710, 16 queues, median of 3): 4.48 -> 4.89 M q/s
// at 64 clients, 4.11 -> 4.69 M at 256.

/// Every `xps_cpus` file this process rewrote, with what it held.
static XPS_CHANGED: std::sync::Mutex<Vec<(String, String)>> = std::sync::Mutex::new(Vec::new());

/// A CPU mask as sysfs prints it (`00000000,00010000`: 32-bit words, most significant
/// first), as words, least significant first.
fn parse_cpumask(text: &str) -> Option<Vec<u32>> {
    let mut words: Vec<u32> = text.trim().split(',')
        .map(|w| u32::from_str_radix(w.trim(), 16).ok()).collect::<Option<_>>()?;
    words.reverse();
    Some(words)
}

fn format_cpumask(words: &[u32]) -> String {
    words.iter().rev().map(|w| format!("{w:08x}")).collect::<Vec<_>>().join(",")
}

fn set_cpu(words: &mut Vec<u32>, cpu: usize, on: bool) {
    if words.len() <= cpu / 32 {
        if !on { return; }
        words.resize(cpu / 32 + 1, 0);
    }
    if on { words[cpu / 32] |= 1 << (cpu % 32); } else { words[cpu / 32] &= !(1 << (cpu % 32)); }
}

/// The transmit-queue map that goes with [`plan`]: worker core i sends on queue
/// `queues[i % queues.len()]`, the one whose interrupt `plan` put on that core's sibling
/// (when there are at least as many queues as cores). `before` is the current mask of every
/// transmit queue, by queue number; the result is the new mask of each queue that changes.
/// The worker cores are removed from every other queue, so that each has exactly one.
pub fn xps_plan(before: &BTreeMap<u32, Vec<u32>>, queues: &[u32], worker_cores: &[usize]) -> BTreeMap<u32, Vec<u32>> {
    let mut after = before.clone();
    if queues.is_empty() { return BTreeMap::new(); }
    for mask in after.values_mut() {
        for &core in worker_cores { set_cpu(mask, core, false); }
    }
    for (i, &core) in worker_cores.iter().enumerate() {
        if let Some(mask) = after.get_mut(&queues[i % queues.len()]) { set_cpu(mask, core, true); }
    }
    after.retain(|q, mask| {
        let old = &before[q];
        let n = old.len().max(mask.len());
        (0..n).any(|w| old.get(w).copied().unwrap_or(0) != mask.get(w).copied().unwrap_or(0))
    });
    after
}

/// Apply [`xps_plan`] to `nic`. Returns the files written (for `Drop`).
fn steer_transmit(nic: &str, queues: &[u32], worker_cores: &[usize]) -> Vec<String> {
    let dir = format!("/sys/class/net/{nic}/queues");
    let mut before: BTreeMap<u32, Vec<u32>> = BTreeMap::new();
    let mut raw: BTreeMap<u32, String> = BTreeMap::new();
    let Ok(entries) = std::fs::read_dir(&dir) else { return Vec::new() };
    for e in entries.filter_map(|e| e.ok()) {
        let name = e.file_name();
        let Some(q) = name.to_str().and_then(|n| n.strip_prefix("tx-")).and_then(|n| n.parse::<u32>().ok()) else { continue };
        let Ok(text) = std::fs::read_to_string(format!("{dir}/tx-{q}/xps_cpus")) else { continue };
        let Some(mask) = parse_cpumask(&text) else { continue };
        before.insert(q, mask);
        raw.insert(q, text.trim().to_string());
    }
    let Ok(mut changed) = XPS_CHANGED.lock() else { return Vec::new() };
    let mut written = Vec::new();
    for (q, mask) in xps_plan(&before, queues, worker_cores) {
        let path = format!("{dir}/tx-{q}/xps_cpus");
        if changed.iter().any(|(p, _)| *p == path) { continue; }
        if std::fs::write(&path, format_cpumask(&mask)).is_ok() {
            changed.push((path.clone(), raw[&q].clone()));
            written.push(path);
        }
    }
    written
}

/// Queue interrupts moved for the run; dropping it puts them back.
pub struct IrqSteering {
    irqs: Vec<u32>,
    xps: Vec<String>,
    nic: String,
    /// Queue numbers in plan order: queue i has its interrupt on the sibling of worker core
    /// `i % workers`.
    queues: Vec<u32>,
    workers: usize,
}

/// The queues whose interrupt [`plan`] puts on the core of worker number `worker` (out of
/// `workers`), among `queues` in plan order. With fewer queues than workers, the queue that
/// worker transmits on (see [`xps_plan`]): not its own core, but one queue for both ways.
pub fn queues_of_worker(queues: &[u32], workers: usize, worker: usize) -> Vec<u32> {
    if queues.is_empty() || workers == 0 { return Vec::new(); }
    // More threads than steered cores (-T above the cores): thread t runs on core t mod workers.
    let worker = worker % workers;
    if queues.len() < workers { return vec![queues[worker % queues.len()]]; }
    queues.iter().enumerate().filter(|(i, _)| i % workers == worker).map(|(_, &q)| q).collect()
}

impl IrqSteering {
    /// Move the queue interrupts of the NIC behind `iface` onto the SMT siblings of
    /// `worker_cores` (the cores this stack's workers are pinned to, in order).
    /// Best effort: returns `None`, having changed nothing, when there is no physical NIC
    /// with queue interrupts behind `iface` (loopback, bridge, bond), when a worker core has
    /// no SMT sibling, when `/proc/irq` cannot be written (not root), or when another stack
    /// of this run has already moved them.
    pub fn steer(iface: &str, worker_cores: &[usize], quiet: bool) -> Option<Self> {
        let nic = physical_iface(iface)?;
        let text = std::fs::read_to_string("/proc/interrupts").ok()?;
        let owned = device_irqs(&nic);
        let queues = queue_irqs(&text, &owned);
        let plan = plan(&queues, worker_cores, smt_sibling)?;
        let mut moved = MOVED.lock().ok()?;
        let mut irqs = Vec::new();
        let mut cpus: Vec<usize> = Vec::new();
        for &(irq, cpu) in &plan {
            if moved.contains_key(&irq) { continue; }
            let dir = format!("/proc/irq/{irq}");
            let Ok(mask) = std::fs::read_to_string(format!("{dir}/smp_affinity_list")) else { continue };
            let effective = std::fs::read_to_string(format!("{dir}/effective_affinity_list")).unwrap_or_default();
            if std::fs::write(format!("{dir}/smp_affinity_list"), cpu.to_string()).is_ok() {
                moved.insert(irq, Before { mask: mask.trim().to_string(), effective: effective.trim().to_string() });
                irqs.push(irq);
                if !cpus.contains(&cpu) { cpus.push(cpu); }
            }
        }
        if irqs.is_empty() { return None; }
        drop(moved);
        let queue_numbers: Vec<u32> = queues.iter().map(|&(q, _)| q).collect();
        // Only with combined vectors: with separate transmit vectors the completion of queue
        // n does not run where its receive interrupt was just put.
        let xps = if has_transmit_only_vectors(&text, &owned) { Vec::new() }
            else { steer_transmit(&nic, &queue_numbers, worker_cores) };
        if !quiet {
            eprintln!(
                "[dnsmark] NIC interrupts: {} queue(s) of {nic} moved to CPUs {:?}, the SMT siblings of \
                 the worker cores, for this run{} (put back at the end; --no-irq-steering to leave them).",
                irqs.len(), cpus,
                if xps.is_empty() { "" } else { "; each worker core sends on the queue it shares a core with (XPS)" });
            if let Some(table) = crate::rss::indirection(&nic) {
                let fed = crate::rss::queues_fed(&table, queues.len() as u32);
                if (fed as usize) < queues.len() {
                    eprintln!(
                        "[dnsmark] note: the RSS table of {nic} sends replies to {fed} of its {} queues \
                         (a table set by hand survives a change of the queue count). The others \
                         receive nothing: ethtool -X {nic} default",
                        queues.len());
                }
            }
            if queues.len() < worker_cores.len() {
                eprintln!(
                    "[dnsmark] note: {nic} has {} queue(s) for {} worker cores. One queue per core \
                     is where the receive side stops being the limit (measured, 16 worker cores, 64 clients: 4.0 M q/s with 8 queues, 8.4 M with 16; --nic-queues auto does it for the run): ethtool -L {nic} combined {}",
                    queues.len(), worker_cores.len(), worker_cores.len());
            }
        }
        Some(Self { irqs, xps, nic, queues: queue_numbers, workers: worker_cores.len() })
    }
}

impl IrqSteering {
    /// The NIC whose queues were placed.
    pub fn nic(&self) -> &str { &self.nic }

    /// See [`queues_of_worker`].
    pub fn queues_of_worker(&self, worker: usize) -> Vec<u32> {
        queues_of_worker(&self.queues, self.workers, worker)
    }
}

impl Drop for IrqSteering {
    fn drop(&mut self) {
        if let Ok(mut moved) = MOVED.lock() {
            for irq in &self.irqs {
                if let Some(before) = moved.remove(irq) { put_back(*irq, &before); }
            }
        }
        if let Ok(mut changed) = XPS_CHANGED.lock() {
            changed.retain(|(path, before)| {
                if !self.xps.contains(path) { return true; }
                if let Err(e) = std::fs::write(path, before) {
                    eprintln!("[dnsmark] warning: could not write {path} back to {before}: {e}");
                }
                false
            });
        }
    }
}

// Number of queues (`--nic-queues`).
//
// The receive side of a kernel run is bounded by the number of queues that feed it: 16 worker
// cores, 64 clients, 4.0 M q/s with 8 queues against 8.4 M with 16. Changing the count takes
// the link down (0.4 to 1.2 s measured on an X710), which is why it is only done when asked.

const ETHTOOL_GCHANNELS: u32 = 0x3c;
const ETHTOOL_SCHANNELS: u32 = 0x3d;

/// `struct ethtool_channels`.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Channels {
    cmd: u32,
    max_rx: u32,
    max_tx: u32,
    max_other: u32,
    max_combined: u32,
    rx_count: u32,
    tx_count: u32,
    other_count: u32,
    combined_count: u32,
}

fn channels(nic: &str) -> Option<Channels> {
    let mut ch = Channels { cmd: ETHTOOL_GCHANNELS, ..Default::default() };
    crate::rss::ethtool(nic, &mut ch as *mut Channels as *mut libc::c_void).then_some(ch)
}

fn set_combined(nic: &str, mut ch: Channels, combined: u32) -> bool {
    ch.cmd = ETHTOOL_SCHANNELS;
    ch.combined_count = combined;
    crate::rss::ethtool(nic, &mut ch as *mut Channels as *mut libc::c_void)
}

/// The combined-queue count to ask for: `wanted`, within what the NIC has. `None` when there
/// is nothing to change, or when the NIC has separate receive and transmit channels (not
/// handled: nothing was measured there).
fn queue_target(current: u32, max: u32, separate: bool, wanted: usize) -> Option<u32> {
    if separate || max == 0 { return None; }
    let target = (wanted as u32).clamp(1, max);
    (target != current).then_some(target)
}

/// NICs whose queue count this process changed, with the count they had: for the panic hook.
static QUEUES_CHANGED: std::sync::Mutex<Vec<ChangedQueues>> = std::sync::Mutex::new(Vec::new());

/// (NIC, the queue count it had, the RSS table it had if that was replaced too).
type ChangedQueues = (String, u32, Option<Vec<u32>>);

fn restore_queues(nic: &str, count: u32, table: Option<&[u32]>) {
    match channels(nic) {
        Some(ch) if ch.combined_count == count => {}
        Some(ch) if set_combined(nic, ch, count) => {}
        _ => eprintln!("[dnsmark] warning: could not set {nic} back to {count} queues: ethtool -L {nic} combined {count}"),
    }
    if let Some(table) = table {
        let as_before = if is_default_table(table, count) { None } else { Some(table) };
        if !crate::rss::set_indirection(nic, as_before) {
            eprintln!("[dnsmark] warning: could not write the RSS indirection table of {nic} back; `ethtool -x {nic}` shows what it is now.");
        }
    }
}

/// A NIC whose number of queues was changed for the run; dropping it sets the count back.
/// The link goes down for about a second each time, and the driver redistributes its
/// interrupts when it comes back: what an operator had pinned by hand is not put back.
pub struct QueueCount {
    nic: String,
    before: u32,
    /// The RSS table as it was, when it had to be replaced for the new queues to be used.
    table_before: Option<Vec<u32>>,
}

fn wait_for_carrier(nic: &str, max: std::time::Duration) {
    let deadline = std::time::Instant::now() + max;
    let carrier = format!("/sys/class/net/{nic}/carrier");
    std::thread::sleep(std::time::Duration::from_millis(200));
    while std::time::Instant::now() < deadline
        && std::fs::read_to_string(&carrier).map(|s| s.trim() != "1").unwrap_or(false)
    {
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

/// True when `table` is what a driver builds by itself for `queues` queues: entry i = i mod
/// queues. Such a table is given back as "default", not as an explicit table: writing it
/// explicitly would mark it as set by hand, and a table set by hand does not follow the next
/// change of the queue count.
fn is_default_table(table: &[u32], queues: u32) -> bool {
    queues > 0 && table.iter().enumerate().all(|(i, &q)| q == i as u32 % queues)
}

impl QueueCount {
    /// Give the NIC behind `iface` `wanted` combined queues, all of them fed by its RSS
    /// table. `None`, having changed nothing, when that is already so, or when it cannot be
    /// done (said on stderr unless `quiet`): separate rx/tx channels, not root.
    pub fn set(iface: &str, wanted: usize, quiet: bool) -> Option<Self> {
        let refused = |why: &str| { if !quiet { eprintln!("[dnsmark] note: --nic-queues not applied to {iface}: {why}."); } };
        let Some(nic) = physical_iface(iface) else { refused("no single physical NIC behind it"); return None };
        let Some(ch) = channels(&nic) else { refused("the driver does not report its channels"); return None };
        if ch.rx_count > 0 || ch.tx_count > 0 || ch.max_combined == 0 {
            refused("separate receive and transmit channels are not handled");
            return None;
        }
        let target = (wanted as u32).clamp(1, ch.max_combined);
        let count_changes = queue_target(ch.combined_count, ch.max_combined, false, wanted).is_some();
        if count_changes {
            if !set_combined(&nic, ch, target) {
                refused(&format!("the queue count could not be set to {target} ({})", std::io::Error::last_os_error()));
                return None;
            }
            // Registered before anything that can fail or print: the release build aborts on
            // panic, and the hook only puts back what is in this list.
            if let Ok(mut all) = QUEUES_CHANGED.lock() { all.push((nic.clone(), ch.combined_count, None)); }
            if !quiet {
                eprintln!("[dnsmark] {nic}: {} -> {target} queues for this run (--nic-queues; the link restarts now and again at the end, when the count is set back).", ch.combined_count);
            }
            // The link is down until the driver has rebuilt its queues.
            wait_for_carrier(&nic, std::time::Duration::from_secs(10));
        }
        // A table that was set by hand is kept by the driver across the change: the new
        // queues exist and receive nothing (measured: 16 queues behaving as 8, 4.4 M q/s
        // instead of 8). Spread it over all of them for the run, and put the old one back at
        // the end - also when the count was already right and only the table was not.
        let table_before = crate::rss::indirection(&nic)
            .filter(|t| crate::rss::queues_fed(t, target) < target)
            .filter(|_| crate::rss::set_indirection(&nic, None));
        if table_before.is_some() {
            if !quiet && !count_changes {
                eprintln!("[dnsmark] {nic}: RSS table spread over its {target} queues for this run (it fed only some of them; put back at the end).");
            }
            if let Ok(mut all) = QUEUES_CHANGED.lock() {
                all.retain(|(n, _, _)| *n != nic);
                all.push((nic.clone(), ch.combined_count, table_before.clone()));
            }
        }
        if !count_changes && table_before.is_none() { return None; }
        Some(Self { nic, before: ch.combined_count, table_before })
    }
}

impl Drop for QueueCount {
    fn drop(&mut self) {
        if let Ok(mut all) = QUEUES_CHANGED.lock() { all.retain(|(n, _, _)| *n != self.nic); }
        restore_queues(&self.nic, self.before, self.table_before.as_deref());
        // Do not hand the host back with the link still restarting: whatever is chained
        // behind this run would lose its first second.
        wait_for_carrier(&self.nic, std::time::Duration::from_secs(5));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const INTERRUPTS: &str = "\
            CPU0       CPU1
 238:          0          0  IR-PCI-MSIX-0000:01:00.0    1-edge      i40e-enp1s0f0np0-TxRx-0
 239:          0          0  IR-PCI-MSIX-0000:01:00.0    2-edge      i40e-enp1s0f0np0-TxRx-1
 240:          0          0  IR-PCI-MSIX-0000:01:00.0   10-edge      i40e-enp1s0f0np0-TxRx-10
 237:          0          0  IR-PCI-MSIX-0000:01:00.0    0-edge      i40e-0000:01:00.0:misc
 300:          0          0  IR-PCI-MSIX-0000:01:00.1    1-edge      i40e-enp1s0f1np1-TxRx-0
 310:          0          0  IR-PCI-MSIX-0000:02:00.0    1-edge      eth0-rx-0
 311:          0          0  IR-PCI-MSIX-0000:02:00.0    2-edge      eth0-tx-0
 312:          0          0  IR-PCI-MSIX-0000:02:00.0    3-edge      eth0-TxRx-1
 NMI:          0          0   Non-maskable interrupts
";

    fn owned(irqs: &[u32]) -> BTreeSet<u32> { irqs.iter().copied().collect() }

    #[test]
    fn the_queue_interrupts_of_a_device_are_found_in_queue_order() {
        // 237 is the same device's control vector: it has no queue number.
        assert_eq!(queue_irqs(INTERRUPTS, &owned(&[237, 238, 239, 240])), vec![(0, 238), (1, 239), (10, 240)]);
        assert_eq!(queue_irqs(INTERRUPTS, &owned(&[300])), vec![(0, 300)]);
    }

    #[test]
    fn an_interrupt_of_another_device_is_never_taken_whatever_its_name() {
        // 300 is named like a queue of the neighbouring port; it is not in this device's list.
        assert_eq!(queue_irqs(INTERRUPTS, &owned(&[238, 239])), vec![(0, 238), (1, 239)]);
        assert_eq!(queue_irqs(INTERRUPTS, &owned(&[])), vec![]);
    }

    #[test]
    fn a_transmit_only_vector_is_left_alone() {
        assert_eq!(queue_irqs(INTERRUPTS, &owned(&[310, 311, 312])), vec![(0, 310), (1, 312)]);
        assert_eq!(queue_of("eth0-tx-0"), None);
        assert_eq!(queue_of("ena0-Tx-Rx-2"), Some(2));
        assert_eq!(queue_of("i40e-0000:01:00.0:misc"), None);
    }

    #[test]
    fn a_vector_that_names_no_ring_is_not_taken_for_a_queue() {
        // Steering one of these moved an interrupt that carries no reply, and left the real
        // queue of that number where it was.
        assert_eq!(queue_of("i40e-eth0-fdir-3"), None);
        assert_eq!(queue_of("mlx5_comp-ctrl-1"), None);
        assert_eq!(queue_of("ice-eth2-async-0"), None);
        // ... while the rings themselves still count, whatever the driver calls them.
        assert_eq!(queue_of("i40e-eth0-TxRx-3"), Some(3));
        assert_eq!(queue_of("eth0-rx-7"), Some(7));
        assert_eq!(queue_of("i40e-eth0-5"), Some(5));
        assert_eq!(queue_of("eth0-12"), Some(12));
    }

    #[test]
    fn the_sibling_is_the_other_thread_of_the_core() {
        assert_eq!(sibling_in("48,112\n", 48), Some(112));
        assert_eq!(sibling_in("48,112\n", 112), Some(48));
        assert_eq!(sibling_in("0-1\n", 0), Some(1));
        assert_eq!(sibling_in("7\n", 7), None);
    }

    #[test]
    fn each_queue_goes_to_the_sibling_of_a_worker_core_and_wraps() {
        let queues = [(0, 238), (1, 239), (2, 240)];
        let sib = |c: usize| Some(c + 64);
        assert_eq!(plan(&queues, &[48, 49], sib), Some(vec![(238, 112), (239, 113), (240, 112)]));
    }

    #[test]
    fn without_smt_nothing_is_moved() {
        let queues = [(0, 238)];
        assert_eq!(plan(&queues, &[48, 49], |_| None), None);
        assert_eq!(plan(&queues, &[48, 49], |c| (c == 48).then_some(112)), None);
        assert_eq!(plan(&[], &[48], |c| Some(c + 64)), None);
    }

    #[test]
    fn a_cpu_mask_survives_a_round_trip_through_its_sysfs_text() {
        let words = parse_cpumask("00000000,00000000,00080000,00000001\n").unwrap();
        assert_eq!(words, vec![1, 0x0008_0000, 0, 0]);
        assert_eq!(format_cpumask(&words), "00000000,00000000,00080000,00000001");
        assert!(parse_cpumask("zz").is_none());
    }

    #[test]
    fn each_worker_core_sends_on_the_queue_that_shares_its_core_and_on_no_other() {
        // Driver default: queue n <- CPU n. Workers on CPUs 48..52, four queues; CPU 49 was
        // already mapped, to the wrong queue.
        let mut before: BTreeMap<u32, Vec<u32>> = (0..4u32).map(|q| (q, vec![1u32 << q, 0])).collect();
        set_cpu(before.get_mut(&3).unwrap(), 49, true);
        let after = xps_plan(&before, &[0, 1, 2, 3], &[48, 49, 50, 51]);
        for (i, core) in [48usize, 49, 50, 51].into_iter().enumerate() {
            let holders: Vec<u32> = (0..4u32).filter(|q| {
                let m = after.get(q).unwrap_or(&before[q]);
                m.get(core / 32).is_some_and(|w| w & (1 << (core % 32)) != 0)
            }).collect();
            assert_eq!(holders, vec![i as u32], "core {core}");
        }
        // What the driver had set for the other CPUs is still there.
        assert_eq!(after[&2][0], 1 << 2);
    }

    #[test]
    fn more_worker_cores_than_queues_share_the_queues_and_an_unchanged_queue_is_not_rewritten() {
        let before: BTreeMap<u32, Vec<u32>> = (0..2u32).map(|q| (q, vec![0u32, 0])).collect();
        let after = xps_plan(&before, &[0, 1], &[32, 33, 34]);
        assert_eq!(after[&0][1], 0b101);
        assert_eq!(after[&1][1], 0b010);
        assert!(xps_plan(&after, &[0, 1], &[32, 33, 34]).is_empty());
        assert!(xps_plan(&before, &[], &[32]).is_empty());
    }

    #[test]
    fn separate_transmit_vectors_are_recognised_and_combined_ones_are_not() {
        let split = " 40: 0 0 PCI-MSIX eth0-rx-0\n 41: 0 0 PCI-MSIX eth0-tx-0\n";
        let combined = " 40: 0 0 PCI-MSIX i40e-eth0-TxRx-0\n 41: 0 0 PCI-MSIX i40e-eth0-TxRx-1\n";
        let owned: BTreeSet<u32> = [40, 41].into_iter().collect();
        assert!(has_transmit_only_vectors(split, &owned));
        assert!(!has_transmit_only_vectors(combined, &owned));
        assert!(!has_transmit_only_vectors(split, &[40].into_iter().collect()), "another device's vector");
    }

    #[test]
    fn a_worker_receives_on_the_queues_of_its_own_core() {
        let q: Vec<u32> = (0..16).collect();
        assert_eq!(queues_of_worker(&q, 16, 3), vec![3]);
        assert_eq!(queues_of_worker(&q, 8, 3), vec![3, 11], "two queues per core");
        assert_eq!(queues_of_worker(&q[..8], 16, 11), vec![3], "fewer queues than workers: the one it sends on");
        assert!(queues_of_worker(&[], 16, 0).is_empty());
    }

    #[test]
    fn the_queue_count_asked_for_stays_within_what_the_nic_has() {
        assert_eq!(queue_target(8, 119, false, 16), Some(16));
        assert_eq!(queue_target(16, 119, false, 16), None, "already there: the link is left alone");
        assert_eq!(queue_target(8, 12, false, 16), Some(12));
        assert_eq!(queue_target(12, 12, false, 16), None);
        assert_eq!(queue_target(8, 119, true, 16), None, "separate rx/tx channels: not handled");
        assert_eq!(queue_target(8, 119, false, 0), Some(1));
    }

    #[test]
    fn a_table_the_driver_would_build_itself_is_given_back_as_default() {
        let built: Vec<u32> = (0..512u32).map(|i| i % 8).collect();
        assert!(is_default_table(&built, 8));
        assert!(!is_default_table(&built, 16), "8 queues of 16: set by hand, or left over");
        let by_hand: Vec<u32> = (0..512u32).map(|i| if i < 256 { 0 } else { 1 }).collect();
        assert!(!is_default_table(&by_hand, 2));
    }
}
