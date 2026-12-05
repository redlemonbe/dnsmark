// Load the compiled XDP eBPF program, attach it to a NIC, and manage the
// XSKMAP that maps queue_id → AF_XDP socket fd.

use std::os::fd::RawFd;

use aya::{Ebpf, maps::XskMap, programs::{Xdp, XdpFlags}};

/// Compiled XDP program bytes, embedded at build time.
static XDP_PROG: &[u8] = include_bytes!(env!("XDP_BPF_OBJ"));

/// RAII handle — dropping this detaches the XDP program from the NIC.
pub struct XdpHandle {
    _bpf: Ebpf,
    rss: RssRestore,
}

/// Puts the NIC's RSS indirection table back when the run ends. `--xdp` rewrites it
/// (`ethtool -X <if> equal N`, N = 1 in closed-loop mode) and used to leave it that way: after
/// a closed-loop AF_XDP run every later kernel-UDP run on that NIC received all its replies on
/// RX queue 0 (measured: 3.4 M q/s down to 0.63 M) until someone ran `ethtool -X default`.
///
/// What it puts back is the table as it was, read before the first rewrite. Restoring the
/// driver default instead (`ethtool -X <if> default`) was wrong on any host whose table had
/// been set deliberately - a weighted table, or `equal` over a subset - and dnsmark left that
/// host with a table nobody had asked for. The default is still the fallback, for a driver
/// that will not give its table back.
#[derive(Default)]
pub struct RssRestore(std::sync::Mutex<Option<(String, Option<Vec<u32>>)>>);

/// Interfaces whose RSS table is currently rewritten, with the table to put back, for the
/// panic hook (the release profile aborts on panic: `Drop` does not run there).
static RSS_REWRITTEN: std::sync::Mutex<Vec<(String, Option<Vec<u32>>)>> =
    std::sync::Mutex::new(Vec::new());

/// Put `iface`'s table back: the one it had when dnsmark took it, or the driver default when
/// it could not be read.
fn rss_put_back(iface: &str, saved: Option<&Vec<u32>>) {
    if let Some(table) = saved {
        if crate::rss::set_indirection(iface, Some(table)) { return; }
        tracing::warn!(
            "[XDP] could not write {}'s own RSS table back ({} entries): falling back to the \
             driver default, which may not be what it had.", iface, table.len());
    }
    let _ = std::process::Command::new("ethtool").args(["-X", iface, "default"]).output();
}

/// Reset every RSS table this process rewrote. For the panic hook.
pub fn restore_rss_all() {
    let Ok(mut all) = RSS_REWRITTEN.try_lock() else { return };
    for (iface, saved) in all.drain(..) { rss_put_back(&iface, saved.as_ref()); }
}

impl Drop for RssRestore {
    fn drop(&mut self) {
        let entry = self.0.lock().ok().and_then(|mut g| g.take());
        if let Some((iface, saved)) = entry {
            if let Ok(mut all) = RSS_REWRITTEN.lock() { all.retain(|(i, _)| *i != iface); }
            rss_put_back(&iface, saved.as_ref());
        }
    }
}

impl XdpHandle {
    /// Call once the RSS table of `iface` has been rewritten: it is reset to the driver
    /// default when this handle is dropped. (Not on SIGKILL: nothing runs then.)
    pub fn restore_rss_on_drop(&self, iface: &str) {
        // Read before anything else here: this is the table the run found, which is what the
        // host gets back. A driver that does not expose it leaves `None`, and the fallback is
        // the driver default, as before.
        let saved = crate::rss::indirection(iface);
        if saved.is_none() {
            tracing::warn!(
                "[XDP] {} does not give its RSS table back: on exit dnsmark can only reset it \
                 to the driver default.", iface);
        }
        if let Ok(mut g) = self.rss.0.lock() { *g = Some((iface.to_string(), saved.clone())); }
        if let Ok(mut all) = RSS_REWRITTEN.lock() { all.push((iface.to_string(), saved)); }
    }
}

/// Best-effort: clear any XDP program already attached to `iface`, via netlink
/// (RTM_NEWLINK + IFLA_XDP{IFLA_XDP_FD = -1}). A program left behind by a
/// previously hard-killed run (SIGKILL never runs `XdpHandle::drop`) otherwise
/// wedges the next attach and silently breaks TX. Doing this automatically keeps
/// dnsmark out-of-the-box: the user never has to run `ip link set <if> xdp off`.
/// What `ip` says is attached to `iface`'s XDP hook, when it can be asked. `None` when
/// nothing is attached, when `ip` is missing, or when its output does not say: this only
/// feeds a warning, so not knowing is not an error.
fn attached_xdp(iface: &str) -> Option<String> {
    let out = std::process::Command::new("ip")
        .args(["-details", "link", "show", "dev", iface])
        .output()
        .ok()?;
    if !out.status.success() { return None; }
    let text = String::from_utf8_lossy(&out.stdout);
    let at = text.find("prog/xdp")?;
    Some(text[at..].split_whitespace().take(6).collect::<Vec<_>>().join(" "))
}

fn force_detach_xdp(iface: &str) {
    let ifindex = {
        let c = match std::ffi::CString::new(iface) { Ok(c) => c, Err(_) => return };
        unsafe { libc::if_nametoindex(c.as_ptr()) }
    };
    if ifindex == 0 { return; }

    const RTM_NEWLINK: u16 = 16;
    const NLM_F_REQUEST: u16 = 0x01;
    const NLM_F_ACK: u16 = 0x04;
    const IFLA_XDP: u16 = 43;
    const IFLA_XDP_FD: u16 = 1;
    const NLA_F_NESTED: u16 = 0x8000;

    let mut buf: Vec<u8> = Vec::with_capacity(48);
    // nlmsghdr (nlmsg_len patched in at the end)
    buf.extend_from_slice(&0u32.to_ne_bytes());
    buf.extend_from_slice(&RTM_NEWLINK.to_ne_bytes());
    buf.extend_from_slice(&(NLM_F_REQUEST | NLM_F_ACK).to_ne_bytes());
    buf.extend_from_slice(&1u32.to_ne_bytes());            // seq
    buf.extend_from_slice(&0u32.to_ne_bytes());            // pid
    // ifinfomsg
    buf.push(libc::AF_UNSPEC as u8);                       // ifi_family
    buf.push(0);                                           // pad
    buf.extend_from_slice(&0u16.to_ne_bytes());            // ifi_type
    buf.extend_from_slice(&(ifindex as i32).to_ne_bytes());// ifi_index
    buf.extend_from_slice(&0u32.to_ne_bytes());            // ifi_flags
    buf.extend_from_slice(&0u32.to_ne_bytes());            // ifi_change
    // IFLA_XDP { IFLA_XDP_FD = -1 }
    let inner_len: u16 = 4 + 4;        // rtattr hdr + i32 fd
    let nest_len: u16 = 4 + inner_len; // nested hdr + inner
    buf.extend_from_slice(&nest_len.to_ne_bytes());
    buf.extend_from_slice(&(IFLA_XDP | NLA_F_NESTED).to_ne_bytes());
    buf.extend_from_slice(&inner_len.to_ne_bytes());
    buf.extend_from_slice(&IFLA_XDP_FD.to_ne_bytes());
    buf.extend_from_slice(&(-1i32).to_ne_bytes());

    let total = buf.len() as u32;
    buf[0..4].copy_from_slice(&total.to_ne_bytes());

    unsafe {
        let fd = libc::socket(libc::AF_NETLINK, libc::SOCK_RAW, libc::NETLINK_ROUTE);
        if fd < 0 { return; }
        let mut addr: libc::sockaddr_nl = std::mem::zeroed();
        addr.nl_family = libc::AF_NETLINK as u16;
        let _ = libc::sendto(
            fd, buf.as_ptr() as *const libc::c_void, buf.len(), 0,
            &addr as *const _ as *const libc::sockaddr,
            std::mem::size_of::<libc::sockaddr_nl>() as u32,
        );
        let mut rbuf = [0u8; 512];
        let _ = libc::recv(fd, rbuf.as_mut_ptr() as *mut libc::c_void, rbuf.len(), 0);
        libc::close(fd);
    }
}

impl XdpHandle {
    /// Load, attach, setrlimit MEMLOCK, and return the handle.
    pub fn load(iface: &str) -> Result<Self, String> {
        // RLIMIT_MEMLOCK must be infinite for UMEM allocation.
        // For a CLI tool (not systemd), setrlimit works correctly.
        unsafe {
            let rl = libc::rlimit {
                rlim_cur: libc::RLIM_INFINITY,
                rlim_max: libc::RLIM_INFINITY,
            };
            if libc::setrlimit(libc::RLIMIT_MEMLOCK, &rl) != 0 {
                return Err(format!(
                    "setrlimit(RLIMIT_MEMLOCK): {}",
                    std::io::Error::last_os_error()
                ));
            }
        }

        // aya's ELF parser requires 8-byte alignment.
        let words = XDP_PROG.len().div_ceil(8);
        let mut storage: Vec<u64> = vec![0u64; words];
        unsafe {
            std::ptr::copy_nonoverlapping(
                XDP_PROG.as_ptr(),
                storage.as_mut_ptr() as *mut u8,
                XDP_PROG.len(),
            );
        }
        let aligned = unsafe {
            std::slice::from_raw_parts(storage.as_ptr() as *const u8, XDP_PROG.len())
        };

        let mut bpf = Ebpf::load(aligned)
            .map_err(|e| format!("BPF_PROG_LOAD: {e}"))?;

        let program: &mut Xdp = bpf
            .program_mut("dns_xdp_client")
            .ok_or_else(|| "dns_xdp_client section not found in ELF".to_string())?
            .try_into()
            .map_err(|e| format!("program type mismatch: {e}"))?;

        program.load().map_err(|e| format!("XDP prog load: {e}"))?;

        // Clear any stale XDP program from a previously killed run before we attach ours
        // (otherwise the attach can succeed while TX stays wedged). This removes WHATEVER is
        // attached, ours or not, so say what is being removed: on a host where something
        // else owns the XDP hook, a run used to take it away without a word.
        if let Some(attached) = attached_xdp(iface) {
            tracing::warn!(
                "[XDP] {} already has an XDP program attached ({}): dnsmark is removing it to \
                 attach its own, and does not put it back. Stop that program yourself, or \
                 bench another interface, if it was not a leftover dnsmark run.",
                iface, attached);
        }
        force_detach_xdp(iface);

        // Which mode attached matters for every figure that follows: native (DRV) runs in the
        // driver, generic (SKB) allocates an skb per frame and costs several times more. The
        // fallback used to be silent, so a slow run looked like a slow server.
        let mode = match program.attach(iface, XdpFlags::DRV_MODE) {
            Ok(_) => "native (DRV_MODE)",
            Err(drv_err) => {
                program.attach(iface, XdpFlags::SKB_MODE)
                    .map_err(|e| format!("XDP attach to {iface}: {e}"))?;
                tracing::warn!(
                    "[XDP] {} does not take a native XDP program ({}): attached in GENERIC \
                     mode (SKB), which allocates a socket buffer per frame. Expect a fraction \
                     of the rate, and do not read it as the server's ceiling.",
                    iface, drv_err);
                "generic (SKB_MODE)"
            }
        };
        tracing::info!("[XDP] program attached to {} in {} mode", iface, mode);

        Ok(XdpHandle { _bpf: bpf , rss: RssRestore::default() })
    }

    /// Register an AF_XDP socket in the XSKMAP at `queue_id`.
    pub fn register_socket(&mut self, queue_id: u32, sock_fd: RawFd) -> Result<(), String> {
        let map = self._bpf
            .map_mut("XSKS")
            .ok_or_else(|| "XSKS map not found in BPF object".to_string())?;

        let mut xsk_map = XskMap::try_from(map)
            .map_err(|e| format!("XSKS is not XskMap: {e}"))?;

        xsk_map
            .set(queue_id, sock_fd, 0)
            .map_err(|e| format!("XskMap::set q={queue_id}: {e}"))
    }
}
