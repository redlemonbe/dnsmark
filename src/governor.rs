// CPU frequency governor guard: pin every CPU to `performance` for the duration
// of a benchmark, restore the previous governor on drop. DVFS ramp-up is the #1
// benchmark confounder (the same binary swings several Mqps between a governor
// that is `powersave`/`schedutil` and one pinned to `performance`).

pub struct GovernorGuard;

/// (path, previous governor) of every CPU this process switched. A static, not a field: the
/// release profile aborts on panic, so the panic hook has to be able to reach it.
static SAVED: std::sync::Mutex<Vec<(String, String)>> = std::sync::Mutex::new(Vec::new());

/// Give every CPU its governor back. Called on drop and by the panic hook.
pub fn restore_all() {
    let Ok(mut saved) = SAVED.try_lock() else { return };
    for (p, prev) in saved.drain(..) {
        let _ = std::fs::write(p, prev);
    }
}

impl GovernorGuard {
    /// Best-effort: write `performance` to every CPU's scaling_governor, recording
    /// the previous value. Silently no-ops on anything it cannot read/write (e.g.
    /// a VM without cpufreq, or insufficient privilege).
    pub fn pin_performance() -> Self {
        let mut saved = Vec::new();
        if let Ok(dir) = std::fs::read_dir("/sys/devices/system/cpu") {
            for e in dir.flatten() {
                let p = e.path().join("cpufreq/scaling_governor");
                if let Ok(prev) = std::fs::read_to_string(&p) {
                    let prev = prev.trim().to_string();
                    if prev != "performance"
                        && std::fs::write(&p, "performance").is_ok()
                    {
                        saved.push((p.to_string_lossy().into_owned(), prev));
                    }
                }
            }
        }
        if !saved.is_empty() {
            eprintln!("[dnsmark] CPU governor pinned to performance ({} cores)", saved.len());
        }
        if let Ok(mut all) = SAVED.lock() { all.extend(saved); }
        Self
    }
}

impl Drop for GovernorGuard {
    fn drop(&mut self) {
        restore_all();
    }
}
