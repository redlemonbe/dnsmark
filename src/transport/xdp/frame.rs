// Ethernet+IPv4+UDP frame builder for the XDP TX hot path.
//
// Pre-builds a 42-byte header template (Eth+IP+UDP) stamped into every UMEM
// slot before the DNS payload is appended.  Per-frame work: copy template,
// patch IP total-length + checksum + UDP length, append DNS bytes.


use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

pub const ETH_HDR:   usize = 14;
pub const IPV4_HDR:  usize = 20;
pub const IPV6_HDR:  usize = 40;
pub const UDP_HDR:   usize = 8;
pub const VLAN_HDR:  usize = 4;
/// The reference figure the doc comments and the tests use: an untagged IPv4 frame's
/// header. The hot path works from `outer()`, which knows about the tag and the family.
#[cfg(test)]
pub const OUTER_HDR: usize = ETH_HDR + IPV4_HDR + UDP_HDR;            // 42 (untagged)
/// Template capacity: Eth + one optional 802.1Q tag + IPv6 (the longer of the two) + UDP.
pub const OUTER_HDR_MAX: usize = ETH_HDR + VLAN_HDR + IPV6_HDR + UDP_HDR;  // 66

/// 802.1Q id out of `/proc/net/vlan/<iface>` ("eth0.100  VID: 100  REORDER_HDR: 1 ...").
fn parse_vlan_id(proc_net_vlan: &str) -> Option<u16> {
    let rest = proc_net_vlan.split("VID:").nth(1)?;
    rest.split_whitespace().next()?.parse::<u16>().ok().filter(|&v| v != 0 && v < 4095)
}

/// 802.1Q tag to put on the frames sent for `iface`: `DNSMARK_VLAN=<vid>` when set (0 =
/// untagged, whatever the interface), otherwise the id of `iface` when it is a VLAN
/// sub-interface. AF_XDP binds the physical NIC, below the kernel's VLAN device, so nothing
/// else would add the tag.
///
/// `looks_like_vlan` only tells whether the NAME looks like one (`eth0.100`): a name is not
/// proof, which is why it gates a warning and nothing else. The VID and the parent come from
/// the kernel.
pub fn looks_like_vlan(iface: &str) -> bool {
    match iface.rsplit_once('.') {
        Some((head, tail)) => !head.is_empty() && !tail.is_empty()
            && tail.chars().all(|c| c.is_ascii_digit()),
        None => false,
    }
}

pub fn vlan_for(iface: &str) -> Option<u16> {
    if let Ok(v) = std::env::var("DNSMARK_VLAN") {
        return v.trim().parse::<u16>().ok().filter(|&v| v != 0);
    }
    parse_vlan_id(&std::fs::read_to_string(format!("/proc/net/vlan/{iface}")).ok()?)
}

/// Pre-built Ethernet(+802.1Q)+IPv4+UDP header template.
///
/// VLAN (#188 / dnsmark#7): with a VLAN id (see `vlan_for`), a single
/// 802.1Q tag is baked into the template (no per-frame shift — the bench hot
/// path stays a copy+patch). All offsets derive from `l2` (14 or 18) so the
/// untagged path is byte-for-byte unchanged.
#[derive(Clone)]
pub struct FrameHeader {
    tpl: [u8; OUTER_HDR_MAX],
    /// Total L2+L3+L4 header length actually used: 42 or 46 over IPv4, 62 or 66 over IPv6.
    outer: usize,
    /// IP header offset: 14 (untagged) or 18 (one VLAN tag).
    l2: usize,
    /// IP header length: 20 over IPv4, 40 over IPv6.
    l3: usize,
    /// One's-complement sum of the constant IPv4 header words (total-length and
    /// checksum fields = 0). Per packet we add only the total-length and fold —
    /// no 10-word recompute on the hot path. 0 over IPv6, which has no header checksum.
    ip_base_sum: u32,
    /// IPv6 only: the constant part of the UDP checksum — the pseudo-header addresses and
    /// next-header, plus both ports. RFC 8200 8.1 makes that checksum mandatory, so the
    /// hot path adds the length twice (pseudo-header and UDP header) and the payload.
    udp_base: u32,
    /// Whether this template is IPv6. The IPv4 path is unchanged, byte for byte.
    v6: bool,
}

impl FrameHeader {
    /// An untagged header template.
    #[cfg(test)]
    pub fn new(
        src_mac:  [u8; 6],
        dst_mac:  [u8; 6],
        src_ip:   Ipv4Addr,
        dst_ip:   Ipv4Addr,
        src_port: u16,
        dst_port: u16,
    ) -> Self {
        Self::new_with_vlan(src_mac, dst_mac, src_ip, dst_ip, src_port, dst_port, None)
    }

    /// Build an IPv6 header template. Same shape as the IPv4 one: Ethernet (+ one optional
    /// 802.1Q tag) + IPv6 + UDP, stamped per frame. The difference that matters is the UDP
    /// checksum: zero is forbidden over IPv6 (RFC 8200 8.1), so it is computed for every
    /// frame over the payload the caller has just written, and fixed up incrementally when
    /// the source port is rewritten. A v6 frame therefore costs a little more to build than
    /// a v4 one, which is worth saying when the two are compared.
    pub fn new_v6_with_vlan(
        src_mac:  [u8; 6],
        dst_mac:  [u8; 6],
        src_ip:   Ipv6Addr,
        dst_ip:   Ipv6Addr,
        src_port: u16,
        dst_port: u16,
        vlan:     Option<u16>,
    ) -> Self {
        let l2 = if vlan.is_some() { ETH_HDR + VLAN_HDR } else { ETH_HDR };
        let outer = l2 + IPV6_HDR + UDP_HDR;

        let mut tpl = [0u8; OUTER_HDR_MAX];
        tpl[0..6].copy_from_slice(&dst_mac);
        tpl[6..12].copy_from_slice(&src_mac);
        if let Some(vid) = vlan {
            tpl[12..14].copy_from_slice(&0x8100u16.to_be_bytes());
            tpl[14..16].copy_from_slice(&(vid & 0x0FFF).to_be_bytes());
            tpl[16..18].copy_from_slice(&[0x86, 0xDD]);
        } else {
            tpl[12..14].copy_from_slice(&[0x86, 0xDD]);
        }
        // IPv6: version 6, no traffic class or flow label, next header UDP, hop limit 64.
        tpl[l2]     = 0x60;
        tpl[l2 + 6] = 17;
        tpl[l2 + 7] = 64;
        tpl[l2 + 8..l2 + 24].copy_from_slice(&src_ip.octets());
        tpl[l2 + 24..l2 + 40].copy_from_slice(&dst_ip.octets());
        // UDP ports; length and checksum are stamped per frame.
        tpl[l2 + IPV6_HDR]     = (src_port >> 8) as u8;
        tpl[l2 + IPV6_HDR + 1] = src_port as u8;
        tpl[l2 + IPV6_HDR + 2] = (dst_port >> 8) as u8;
        tpl[l2 + IPV6_HDR + 3] = dst_port as u8;
        // Constant part of the UDP checksum: the pseudo-header addresses, the next-header
        // value, and both ports. The two length fields are added per frame.
        let mut udp_base: u32 = 17 + src_port as u32 + dst_port as u32;
        for i in 0..16 {
            udp_base += u16::from_be_bytes([tpl[l2 + 8 + 2 * i], tpl[l2 + 9 + 2 * i]]) as u32;
        }
        Self { tpl, outer, l2, l3: IPV6_HDR, ip_base_sum: 0, udp_base, v6: true }
    }

    /// Build a header template for either family, the way the datapath asks for it.
    pub fn for_target(
        src_mac:  [u8; 6],
        dst_mac:  [u8; 6],
        src_ip:   IpAddr,
        dst_ip:   IpAddr,
        src_port: u16,
        dst_port: u16,
        vlan:     Option<u16>,
    ) -> Result<Self, String> {
        match (src_ip, dst_ip) {
            (IpAddr::V4(s), IpAddr::V4(d)) =>
                Ok(Self::new_with_vlan(src_mac, dst_mac, s, d, src_port, dst_port, vlan)),
            (IpAddr::V6(s), IpAddr::V6(d)) =>
                Ok(Self::new_v6_with_vlan(src_mac, dst_mac, s, d, src_port, dst_port, vlan)),
            _ => Err("the source and the target address are not of the same family".to_string()),
        }
    }

    /// Build a header template: `Some(vid)` bakes one 802.1Q tag into it, `None` is untagged.
    pub fn new_with_vlan(
        src_mac:  [u8; 6],
        dst_mac:  [u8; 6],
        src_ip:   Ipv4Addr,
        dst_ip:   Ipv4Addr,
        src_port: u16,
        dst_port: u16,
        vlan:     Option<u16>,
    ) -> Self {
        let l2 = if vlan.is_some() { ETH_HDR + VLAN_HDR } else { ETH_HDR };
        let outer = l2 + IPV4_HDR + UDP_HDR;

        let mut tpl = [0u8; OUTER_HDR_MAX];
        // Ethernet MACs
        tpl[0..6].copy_from_slice(&dst_mac);
        tpl[6..12].copy_from_slice(&src_mac);
        if let Some(vid) = vlan {
            // 802.1Q: TPID 0x8100, TCI = PCP(0)|DEI(0)|VID(12 bits), inner=IPv4.
            tpl[12..14].copy_from_slice(&0x8100u16.to_be_bytes());
            tpl[14..16].copy_from_slice(&(vid & 0x0FFF).to_be_bytes());
            tpl[16..18].copy_from_slice(&[0x08, 0x00]);
        } else {
            tpl[12..14].copy_from_slice(&[0x08, 0x00]);
        }
        // IPv4 (ver=4, IHL=5, TTL=64, proto=17=UDP, DF flag)
        tpl[l2]     = 0x45;
        tpl[l2 + 6] = 0x40; // flags: DF
        tpl[l2 + 8] = 64;
        tpl[l2 + 9] = 17;
        tpl[l2 + 12..l2 + 16].copy_from_slice(&src_ip.octets());
        tpl[l2 + 16..l2 + 20].copy_from_slice(&dst_ip.octets());
        // UDP
        tpl[l2 + IPV4_HDR]     = (src_port >> 8) as u8;
        tpl[l2 + IPV4_HDR + 1] = src_port as u8;
        tpl[l2 + IPV4_HDR + 2] = (dst_port >> 8) as u8;
        tpl[l2 + IPV4_HDR + 3] = dst_port as u8;
        // IP checksum = 0 and UDP checksum = 0 until write_frame patches them.
        // Precompute the constant part of the IPv4 header checksum once.
        let mut ip_base_sum: u32 = 0;
        for i in 0..(IPV4_HDR / 2) {
            ip_base_sum += u16::from_be_bytes([tpl[l2 + 2*i], tpl[l2 + 2*i + 1]]) as u32;
        }
        Self { tpl, outer, l2, l3: IPV4_HDR, ip_base_sum, udp_base: 0, v6: false }
    }

    /// Total header length stamped before the DNS payload: 42 (untagged) or
    /// 46 (one 802.1Q tag). The caller writes the DNS query at `out[outer()..]`.
    #[inline(always)]
    pub fn outer(&self) -> usize {
        self.outer
    }

    /// Stamp a complete Ethernet frame into `out` for DNS payload `dns`.
    /// Returns total frame length. `out` must be >= OUTER_HDR + dns.len().
    #[cfg(test)]
    pub fn write_frame(&self, out: &mut [u8], dns: &[u8]) -> usize {
        let total = self.outer + dns.len();
        debug_assert!(out.len() >= total);
        // DNS payload
        out[self.outer..total].copy_from_slice(dns);
        self.write_header(out, dns.len())
    }

    /// Patch the Eth+IP+UDP header for a payload of `dns_len` bytes that the
    /// caller has ALREADY written at `out[OUTER_HDR..OUTER_HDR + dns_len]`.
    /// Zero-copy hot path: the DNS query is written straight into the UMEM frame
    /// by the wire pool, then this stamps the headers — no intermediate buffer,
    /// no double copy (the Runbound model).
    #[inline]
    pub fn write_header(&self, out: &mut [u8], dns_len: usize) -> usize {
        let l2      = self.l2;
        let total   = self.outer + dns_len;
        let udp_len = (UDP_HDR + dns_len) as u16;

        out[..self.outer].copy_from_slice(&self.tpl[..self.outer]);
        if self.v6 {
            // The payload is already at out[outer..]; sum it before writing anything into
            // the header, so the sum covers the frame as it will be sent.
            let mut sum = self.udp_base + 2 * udp_len as u32;
            let payload = &out[self.outer..total];
            let mut i = 0;
            while i + 1 < payload.len() {
                sum += u16::from_be_bytes([payload[i], payload[i + 1]]) as u32;
                i += 2;
            }
            if i < payload.len() { sum += (payload[i] as u32) << 8; }
            while sum >> 16 != 0 { sum = (sum & 0xFFFF) + (sum >> 16); }
            // RFC 768 / RFC 8200: a computed zero goes on the wire as 0xFFFF, because 0
            // means "no checksum" and that is forbidden over IPv6.
            let ck = match !(sum as u16) { 0 => 0xFFFF, c => c };
            let u = l2 + IPV6_HDR;
            out[l2 + 4] = (udp_len >> 8) as u8;   // IPv6 payload length
            out[l2 + 5] = udp_len as u8;
            out[u + 4]  = (udp_len >> 8) as u8;   // UDP length
            out[u + 5]  = udp_len as u8;
            out[u + 6]  = (ck >> 8) as u8;
            out[u + 7]  = ck as u8;
            return total;
        }
        // IPv4 only, and computed after the IPv6 return: it was an addition per v6 frame for
        // a value that path never reads.
        let ip_tot = (IPV4_HDR as u16) + udp_len;
        // IP total length
        out[l2 + 2] = (ip_tot >> 8) as u8;
        out[l2 + 3] = ip_tot as u8;
        // IP checksum: constant base + this packet's total-length, folded once
        // (RFC 1071) — no per-packet 10-word sum.
        let mut sum = self.ip_base_sum + ip_tot as u32;
        sum = (sum & 0xFFFF) + (sum >> 16);
        sum = (sum & 0xFFFF) + (sum >> 16);
        let cksum = !(sum as u16);
        out[l2 + 10] = (cksum >> 8) as u8;
        out[l2 + 11] = cksum as u8;
        // UDP length
        out[l2 + IPV4_HDR + 4] = (udp_len >> 8) as u8;
        out[l2 + IPV4_HDR + 5] = udp_len as u8;
        total
    }

    /// Patch the UDP source port in an already-stamped frame (RSS spread). VLAN aware via
    /// `self.l2`. Over IPv4 the UDP checksum is 0, so there is nothing else to do; over IPv6
    /// it is mandatory, and it is updated incrementally (RFC 1624) rather than recomputed
    /// over the payload a second time.
    #[inline]
    pub fn set_src_port(&self, out: &mut [u8], port: u16) {
        let p = self.l2 + self.l3;
        if self.v6 {
            let old = u16::from_be_bytes([out[p], out[p + 1]]);
            let c = p + 6;
            let hc = u16::from_be_bytes([out[c], out[c + 1]]);
            let fixed = checksum_after_word_change(hc, old, port);
            out[c]     = (fixed >> 8) as u8;
            out[c + 1] = fixed as u8;
        }
        out[p]     = (port >> 8) as u8;
        out[p + 1] = port as u8;
    }

}

/// A one's-complement checksum after one 16-bit word of the summed data changed
/// (RFC 1624, equation 3). `hc` is the checksum field as it stands, `old` the word that was
/// summed into it, `new` the word replacing it. A result of 0 becomes 0xFFFF: over UDP a
/// zero checksum means "none", which IPv6 forbids.
#[inline]
fn checksum_after_word_change(hc: u16, old: u16, new: u16) -> u16 {
    let mut sum = (!hc) as u32 + (!old) as u32 + new as u32;
    while sum >> 16 != 0 { sum = (sum & 0xFFFF) + (sum >> 16); }
    match !(sum as u16) { 0 => 0xFFFF, c => c }
}

#[cfg(test)]
fn ipv4_checksum(hdr: &[u8]) -> u16 {
    let mut sum: u32 = 0;
    for i in 0..(hdr.len() / 2) {
        sum += u16::from_be_bytes([hdr[2 * i], hdr[2 * i + 1]]) as u32;
    }
    while sum >> 16 != 0 { sum = (sum & 0xFFFF) + (sum >> 16); }
    !(sum as u16)
}

/// Read local MAC from /sys/class/net/<iface>/address.
pub fn local_mac(iface: &str) -> Option<[u8; 6]> {
    let s = std::fs::read_to_string(format!("/sys/class/net/{iface}/address")).ok()?;
    parse_mac(s.trim())
}

/// Read a local IPv6 address of `iface` via getifaddrs, of the same scope as `target`: a
/// link-local target is answered from a link-local address, anything else from a global or
/// ULA one. Picking the wrong scope produces frames a router drops and a target ignores.
pub fn local_ipv6(iface: &str, target: Ipv6Addr) -> Option<Ipv6Addr> {
    let want_link_local = is_link_local(target);
    let mut ifap: *mut libc::ifaddrs = std::ptr::null_mut();
    if unsafe { libc::getifaddrs(&mut ifap) } != 0 { return None; }
    let mut result = None;
    let mut cur = ifap;
    while !cur.is_null() {
        let ifa = unsafe { &*cur };
        cur = ifa.ifa_next;
        if ifa.ifa_addr.is_null() { continue; }
        if unsafe { (*ifa.ifa_addr).sa_family } as libc::c_int != libc::AF_INET6 { continue; }
        let name = unsafe { std::ffi::CStr::from_ptr(ifa.ifa_name) }.to_str().unwrap_or("");
        if name != iface { continue; }
        let sin6 = unsafe { &*(ifa.ifa_addr as *const libc::sockaddr_in6) };
        let addr = Ipv6Addr::from(sin6.sin6_addr.s6_addr);
        if addr.is_loopback() || addr.is_unspecified() { continue; }
        if is_link_local(addr) != want_link_local { continue; }
        result = Some(addr);
        break;
    }
    unsafe { libc::freeifaddrs(ifap); }
    result
}

/// `fe80::/10`.
fn is_link_local(a: Ipv6Addr) -> bool {
    let o = a.octets();
    o[0] == 0xfe && (o[1] & 0xc0) == 0x80
}

/// The MAC address of an IPv6 target, out of the kernel's neighbour table.
///
/// IPv6 has no `/proc/net/arp`, so this reads `ip -6 neigh show`, and makes the kernel do
/// the neighbour discovery the same way the IPv4 path does: by sending a datagram to the
/// target and letting the stack resolve it. dnsmark builds no NDP packet of its own.
pub fn resolve_server_mac_v6(server: Ipv6Addr, iface: &str) -> Option<[u8; 6]> {
    for round in 0..40 {
        if round % 8 == 0 { trigger_neighbour(IpAddr::V6(server)); }
        if let Some(mac) = lookup_neigh_v6(&neigh_table_v6(iface), server) { return Some(mac); }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    None
}

/// `ip -6 neigh show dev <iface>`, or the whole table when the interface is not known to it.
fn neigh_table_v6(iface: &str) -> String {
    let out = std::process::Command::new("ip")
        .args(["-6", "neigh", "show", "dev", iface])
        .output()
        .ok();
    match out {
        Some(o) if o.status.success() && !o.stdout.is_empty() =>
            String::from_utf8_lossy(&o.stdout).into_owned(),
        _ => std::process::Command::new("ip")
            .args(["-6", "neigh", "show"])
            .output()
            .ok()
            .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
            .unwrap_or_default(),
    }
}

/// The MAC of `server` in `ip -6 neigh` output. A line reads
/// `fd00:159:0::2 dev g0 lladdr 3c:fd:fe:a1:b2:c3 router REACHABLE`. An entry without an
/// `lladdr`, or one that failed, is not an answer.
fn lookup_neigh_v6(table: &str, server: Ipv6Addr) -> Option<[u8; 6]> {
    for line in table.lines() {
        let mut fields = line.split_whitespace();
        let addr = fields.next()?.parse::<Ipv6Addr>().ok();
        if addr != Some(server) { continue; }
        if line.contains("FAILED") || line.contains("INCOMPLETE") { continue; }
        let rest: Vec<&str> = fields.collect();
        let at = rest.iter().position(|f| *f == "lladdr")?;
        return parse_mac(rest.get(at + 1)?);
    }
    None
}

/// Read local IPv4 address of `iface` via getifaddrs.
pub fn local_ipv4(iface: &str) -> Option<Ipv4Addr> {
    let mut ifap: *mut libc::ifaddrs = std::ptr::null_mut();
    if unsafe { libc::getifaddrs(&mut ifap) } != 0 { return None; }
    let mut result = None;
    let mut cur = ifap;
    while !cur.is_null() {
        let ifa = unsafe { &*cur };
        cur = ifa.ifa_next;
        if ifa.ifa_addr.is_null() { continue; }
        if unsafe { (*ifa.ifa_addr).sa_family } as libc::c_int != libc::AF_INET { continue; }
        let name = unsafe { std::ffi::CStr::from_ptr(ifa.ifa_name) }.to_str().unwrap_or("");
        if name != iface { continue; }
        let sin = unsafe { &*(ifa.ifa_addr as *const libc::sockaddr_in) };
        result = Some(Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr)));
        break;
    }
    unsafe { libc::freeifaddrs(ifap); }
    result
}

/// Resolve server MAC via /proc/net/arp; triggers ARP ping if not cached.
pub fn resolve_server_mac(server: Ipv4Addr) -> Option<[u8; 6]> {
    if let Some(m) = lookup_arp(server) { return Some(m); }
    // Retry for ~2s, re-triggering ARP each round (a fresh link may have no entry).
    for i in 0..40 {
        if i % 8 == 0 { trigger_neighbour(IpAddr::V4(server)); }
        std::thread::sleep(std::time::Duration::from_millis(50));
        if let Some(m) = lookup_arp(server) { return Some(m); }
    }
    None
}

fn lookup_arp(server: Ipv4Addr) -> Option<[u8; 6]> {
    let target = server.to_string();
    let content = std::fs::read_to_string("/proc/net/arp").ok()?;
    for line in content.lines().skip(1) {
        let mut c = line.split_whitespace();
        let ip    = c.next()?;
        if ip != target { continue; }
        let _hw   = c.next()?;
        let flags = c.next()?;
        if flags == "0x0" { return None; } // incomplete
        return parse_mac(c.next()?);
    }
    None
}

fn trigger_neighbour(server: IpAddr) {
    // connect() alone does not emit a packet; send a byte so the kernel actually resolves
    // the route and emits the ARP request (IPv4) or the neighbour solicitation (IPv6).
    let bind: &str = match server { IpAddr::V4(_) => "0.0.0.0:0", IpAddr::V6(_) => "[::]:0" };
    if let Ok(s) = std::net::UdpSocket::bind(bind) {
        if s.connect(std::net::SocketAddr::from((server, 9))).is_ok() {
            let _ = s.send(&[0u8]);
        }
    }
}

fn parse_mac(s: &str) -> Option<[u8; 6]> {
    let p: Vec<&str> = s.split(':').collect();
    if p.len() != 6 { return None; }
    let mut m = [0u8; 6];
    for (i, x) in p.iter().enumerate() {
        m[i] = u8::from_str_radix(x, 16).ok()?;
    }
    Some(m)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_checksum_valid() {
        let hdr = FrameHeader::new(
            [0x00, 0x11, 0x22, 0x33, 0x44, 0x55],
            [0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF],
            "192.168.1.1".parse().unwrap(),
            "192.168.1.2".parse().unwrap(),
            12345, 53,
        );
        let dns = b"hello dns payload";
        let mut buf = vec![0u8; OUTER_HDR + dns.len()];
        let n = hdr.write_frame(&mut buf, dns);
        assert_eq!(n, buf.len());
        // Ethernet type
        assert_eq!(&buf[12..14], &[0x08, 0x00]);
        // IPv4 ver+IHL
        assert_eq!(buf[ETH_HDR] >> 4, 4);
        assert_eq!(buf[ETH_HDR] & 0xF, 5);
        // Protocol = UDP
        assert_eq!(buf[ETH_HDR + 9], 17);
        // Payload
        assert_eq!(&buf[OUTER_HDR..], dns.as_slice());
        // Verifying checksum: summing all 16-bit words incl. checksum == 0
        assert_eq!(ipv4_checksum(&buf[ETH_HDR..ETH_HDR + IPV4_HDR]), 0);
    }

    #[test]
    fn a_sub_interface_name_is_recognised_without_asking_the_kernel() {
        // Only gates the warning of #29, so it must not fire on a physical NIC name.
        assert!(looks_like_vlan("g0.100"));
        assert!(looks_like_vlan("eth0.4094"));
        assert!(!looks_like_vlan("eth0"));
        assert!(!looks_like_vlan("enp1s0f0"));
        assert!(!looks_like_vlan("eth0."));
        assert!(!looks_like_vlan(".100"));
        assert!(!looks_like_vlan("bond0.lan"));
    }

    #[test]
    fn the_vlan_id_of_a_sub_interface_is_read_from_proc() {
        let proc = "enp1s0f1np1.100  VID: 100\t REORDER_HDR: 1  dev->priv_flags: 1021\n         total frames received            0\n";
        assert_eq!(parse_vlan_id(proc), Some(100));
        assert_eq!(parse_vlan_id("no such line"), None);
        assert_eq!(parse_vlan_id("x  VID: 0\t"), None);
        assert_eq!(parse_vlan_id("x  VID: 4095\t"), None);
    }

    #[test]
    fn parse_mac_ok() {
        assert_eq!(parse_mac("aa:bb:cc:dd:ee:ff").unwrap(),
                   [0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF]);
    }

    // #188: a tagged frame must match the 802.1Q wire layout EXACTLY (checked
    // against the spec, not against the code's own constants), or the receiver
    // NIC / resolver will drop it. This is the offset-bug guard.
    #[test]
    fn vlan_frame_layout_matches_8021q_spec() {
        let dst = [0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF];
        let src = [0x00, 0x11, 0x22, 0x33, 0x44, 0x55];
        let hdr = FrameHeader::new_with_vlan(
            src, dst,
            "10.8.0.2".parse().unwrap(), "10.8.0.1".parse().unwrap(),
            12345, 53, Some(2126),
        );
        assert_eq!(hdr.outer(), 46, "tagged outer header = 14+4+20+8");
        let dns = b"q";
        let mut buf = vec![0u8; hdr.outer() + dns.len()];
        let n = hdr.write_frame(&mut buf, dns);
        assert_eq!(n, buf.len());
        // L2: dst MAC, src MAC, then the 802.1Q tag — NOT the EtherType.
        assert_eq!(&buf[0..6],  &dst, "dst MAC");
        assert_eq!(&buf[6..12], &src, "src MAC");
        assert_eq!(&buf[12..14], &[0x81, 0x00], "TPID 0x8100");
        // TCI: PCP=0, DEI=0, VID=2126=0x84E
        assert_eq!(u16::from_be_bytes([buf[14], buf[15]]), 2126 & 0x0FFF, "VID");
        assert_eq!(&buf[16..18], &[0x08, 0x00], "inner EtherType IPv4");
        // L3 starts at 18 (14 + 4-byte tag), not 14.
        assert_eq!(buf[18] >> 4, 4, "IPv4 version");
        assert_eq!(buf[18] & 0xF, 5, "IHL=5");
        assert_eq!(buf[18 + 9], 17, "proto UDP");
        // IPv4 header checksum valid at the shifted offset.
        assert_eq!(ipv4_checksum(&buf[18..18 + IPV4_HDR]), 0, "IPv4 checksum");
        // DNS payload sits after the full 46-byte tagged header.
        assert_eq!(&buf[46..], dns.as_slice(), "DNS payload at offset 46");
    }

    // Tagging must shift L3+ by exactly 4 and change nothing else (idempotent IP).
    #[test]
    fn vlan_only_shifts_by_four() {
        let dst = [0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF];
        let src = [0x00, 0x11, 0x22, 0x33, 0x44, 0x55];
        let a = "10.8.0.2".parse().unwrap();
        let b = "10.8.0.1".parse().unwrap();
        let untag = FrameHeader::new_with_vlan(src, dst, a, b, 12345, 53, None);
        let tag   = FrameHeader::new_with_vlan(src, dst, a, b, 12345, 53, Some(100));
        let dns = b"payload!";
        let mut bu = vec![0u8; 64];
        let mut bt = vec![0u8; 64];
        let nu = untag.write_frame(&mut bu, dns);
        let nt = tag.write_frame(&mut bt, dns);
        assert_eq!(untag.outer(), 42);
        assert_eq!(nt, nu + 4, "tagged frame is exactly 4 bytes longer");
        // The IPv4 header is identical, just at offset 14 vs 18.
        assert_eq!(&bu[14..14 + IPV4_HDR], &bt[18..18 + IPV4_HDR], "IPv4 header unchanged by tagging");
    }
}

#[cfg(test)]
mod v6_tests {
    use super::*;

    const SRC_MAC: [u8; 6] = [0x02, 0x00, 0x00, 0x00, 0x00, 0x01];
    const DST_MAC: [u8; 6] = [0x02, 0x00, 0x00, 0x00, 0x00, 0x02];

    fn src() -> Ipv6Addr { "fd00:159:0::1".parse().unwrap() }
    fn dst() -> Ipv6Addr { "fd00:159:0::2".parse().unwrap() }

    /// What a receiver does: sum the pseudo-header, the UDP header and the payload as they
    /// arrive. A correct checksum makes the whole thing fold to 0xFFFF.
    fn udp6_checksum_holds(frame: &[u8], l2: usize) -> bool {
        let u = l2 + IPV6_HDR;
        let udp_len = u16::from_be_bytes([frame[u + 4], frame[u + 5]]) as usize;
        let mut sum: u32 = 0;
        for i in 0..16 {
            sum += u16::from_be_bytes([frame[l2 + 8 + 2 * i], frame[l2 + 9 + 2 * i]]) as u32;
        }
        sum += udp_len as u32 + 17;
        let udp = &frame[u..u + udp_len];
        let mut i = 0;
        while i + 1 < udp.len() {
            sum += u16::from_be_bytes([udp[i], udp[i + 1]]) as u32;
            i += 2;
        }
        if i < udp.len() { sum += (udp[i] as u32) << 8; }
        while sum >> 16 != 0 { sum = (sum & 0xFFFF) + (sum >> 16); }
        sum as u16 == 0xFFFF
    }

    fn stamp(hdr: &FrameHeader, dns: &[u8]) -> Vec<u8> {
        let mut buf = vec![0u8; hdr.outer() + dns.len()];
        let n = hdr.write_frame(&mut buf, dns);
        assert_eq!(n, buf.len());
        buf
    }

    #[test]
    fn an_ipv6_frame_carries_the_header_rfc_8200_describes() {
        let hdr = FrameHeader::new_v6_with_vlan(SRC_MAC, DST_MAC, src(), dst(), 1234, 53, None);
        let dns = [0xAAu8; 41]; // odd length: the checksum has to pad the last byte
        let f = stamp(&hdr, &dns);
        assert_eq!(&f[0..6], &DST_MAC);
        assert_eq!(&f[6..12], &SRC_MAC);
        assert_eq!(&f[12..14], &[0x86, 0xDD]);          // EtherType IPv6
        assert_eq!(f[14] >> 4, 6);                      // version
        assert_eq!(u16::from_be_bytes([f[18], f[19]]) as usize, UDP_HDR + dns.len());
        assert_eq!(f[20], 17);                          // next header: UDP
        assert_eq!(f[21], 64);                          // hop limit
        assert_eq!(&f[22..38], &src().octets());
        assert_eq!(&f[38..54], &dst().octets());
        let u = ETH_HDR + IPV6_HDR;
        assert_eq!(u16::from_be_bytes([f[u], f[u + 1]]), 1234);
        assert_eq!(u16::from_be_bytes([f[u + 2], f[u + 3]]), 53);
        assert_eq!(u16::from_be_bytes([f[u + 4], f[u + 5]]) as usize, UDP_HDR + dns.len());
        assert_eq!(&f[u + 8..], &dns);
    }

    #[test]
    fn an_ipv6_udp_checksum_is_present_and_correct() {
        // Zero is what IPv4 sends and what IPv6 forbids (RFC 8200 8.1): a target drops a
        // frame whose checksum does not hold, so a wrong one here means a run of zeroes.
        for len in [1usize, 12, 41, 64, 512] {
            let hdr = FrameHeader::new_v6_with_vlan(SRC_MAC, DST_MAC, src(), dst(), 4321, 53, None);
            let dns: Vec<u8> = (0..len).map(|i| (i * 7 % 251) as u8).collect();
            let f = stamp(&hdr, &dns);
            let u = ETH_HDR + IPV6_HDR;
            assert_ne!(u16::from_be_bytes([f[u + 6], f[u + 7]]), 0, "len {len}");
            assert!(udp6_checksum_holds(&f, ETH_HDR), "len {len}");
        }
    }

    #[test]
    fn rewriting_the_source_port_keeps_the_ipv6_checksum_correct() {
        // The RSS spread rewrites the port in a frame that is already stamped; over IPv6 the
        // checksum has to follow, or every spread frame is dropped by the target.
        let hdr = FrameHeader::new_v6_with_vlan(SRC_MAC, DST_MAC, src(), dst(), 1234, 53, None);
        let dns = [0x5Au8; 37];
        let mut f = stamp(&hdr, &dns);
        for port in [1u16, 1234, 32768, 49152, 65535] {
            hdr.set_src_port(&mut f, port);
            let u = ETH_HDR + IPV6_HDR;
            assert_eq!(u16::from_be_bytes([f[u], f[u + 1]]), port);
            assert!(udp6_checksum_holds(&f, ETH_HDR), "port {port}");
        }
    }

    #[test]
    fn a_vlan_tag_shifts_an_ipv6_frame_by_four_bytes_and_nothing_else() {
        let plain = FrameHeader::new_v6_with_vlan(SRC_MAC, DST_MAC, src(), dst(), 1234, 53, None);
        let tagged = FrameHeader::new_v6_with_vlan(SRC_MAC, DST_MAC, src(), dst(), 1234, 53, Some(100));
        assert_eq!(tagged.outer(), plain.outer() + VLAN_HDR);
        let dns = [0x11u8; 30];
        let p = stamp(&plain, &dns);
        let t = stamp(&tagged, &dns);
        assert_eq!(&t[12..14], &0x8100u16.to_be_bytes());
        assert_eq!(u16::from_be_bytes([t[14], t[15]]) & 0x0FFF, 100);
        assert_eq!(&t[16..18], &[0x86, 0xDD]);
        assert_eq!(&t[18..], &p[14..]);                       // same IPv6 + UDP + payload
        assert!(udp6_checksum_holds(&t, ETH_HDR + VLAN_HDR));
    }

    #[test]
    fn a_checksum_that_would_be_zero_goes_out_as_ffff() {
        // 0 means "no checksum" in UDP, which IPv6 does not allow.
        assert_eq!(checksum_after_word_change(0x0001, 0x0000, 0x0001), 0xFFFF);
    }

    #[test]
    fn a_template_needs_both_addresses_of_one_family() {
        let v4: IpAddr = "10.0.0.1".parse().unwrap();
        let v6: IpAddr = "fd00::1".parse().unwrap();
        assert!(FrameHeader::for_target(SRC_MAC, DST_MAC, v4, v6, 1, 53, None).is_err());
        assert!(FrameHeader::for_target(SRC_MAC, DST_MAC, v6, v4, 1, 53, None).is_err());
        assert!(FrameHeader::for_target(SRC_MAC, DST_MAC, v6, v6, 1, 53, None).is_ok());
        assert!(FrameHeader::for_target(SRC_MAC, DST_MAC, v4, v4, 1, 53, None).is_ok());
    }

    #[test]
    fn a_neighbour_entry_without_an_address_is_not_an_answer() {
        let table = "\
fd00:159:0::2 dev g0 lladdr 3c:fd:fe:a1:b2:c3 router REACHABLE
fd00:159:0::3 dev g0  INCOMPLETE
fd00:159:0::4 dev g0 lladdr 02:00:00:00:00:09 FAILED
";
        let want: Ipv6Addr = "fd00:159:0::2".parse().unwrap();
        assert_eq!(lookup_neigh_v6(table, want), Some([0x3c, 0xfd, 0xfe, 0xa1, 0xb2, 0xc3]));
        assert_eq!(lookup_neigh_v6(table, "fd00:159:0::3".parse().unwrap()), None);
        assert_eq!(lookup_neigh_v6(table, "fd00:159:0::4".parse().unwrap()), None);
        assert_eq!(lookup_neigh_v6(table, "fd00:159:0::9".parse().unwrap()), None);
    }

    #[test]
    fn the_source_scope_follows_the_target() {
        assert!(is_link_local("fe80::1".parse().unwrap()));
        assert!(!is_link_local("fd00::1".parse().unwrap()));
        assert!(!is_link_local("2001:db8::1".parse().unwrap()));
    }
}
