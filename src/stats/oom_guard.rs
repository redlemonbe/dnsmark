use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};

use crate::autodetect::read_proc_meminfo_total_and_avail_kb;

pub async fn run(shutdown: Arc<AtomicBool>) {
    let mut interval = tokio::time::interval(std::time::Duration::from_secs(2));
    // A host that is already short of *available* memory before the run (a ZFS hypervisor:
    // the ARC is not counted as available) is not a run eating the memory: the guard only
    // acts on a host that had room to begin with. It used to stop such a run at t = 0.
    let mut armed: Option<bool> = None;
    loop {
        interval.tick().await;
        if shutdown.load(Ordering::Relaxed) {
            break;
        }
        let (total, avail) = read_proc_meminfo_total_and_avail_kb();
        if total == 0 {
            continue;
        }
        let pct = avail * 100 / total;
        if armed.is_none() && pct < 10 {
            eprintln!("[dnsmark] note: under 10 % of this host's memory is available before the run ({avail} kB): the memory guard is off for this run.");
        }
        if !*armed.get_or_insert(pct >= 10) { continue; }
        if pct < 10 {
            eprintln!("[dnsmark] STOPPING THE RUN: less than 10 % of the memory is available ({avail} kB). The figures below cover the part that ran.");
            shutdown.store(true, Ordering::Relaxed);
            break;
        } else if pct < 20 {
            tracing::warn!("RAM < 20% available ({} kB free)", avail);
        }
    }
}
