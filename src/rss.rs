// Kernel-transport receive placement: which NIC queue a client's replies arrive on.
//
// The NIC spreads incoming packets over its queues by a hash of each packet's addresses and
// ports (RSS). For a reply, the only free input is the client's source port: by default the
// kernel picks it, so the replies of a socket owned by worker core A arrive on the queue whose
// interrupt runs on core B's sibling - every reply is received on one core and consumed on
// another, and the queues are loaded unevenly (measured at 64 clients, 16 queues: three
// interrupt CPUs at 97-100 %, most of the others under 25 %).
//
// `irq.rs` puts queue i's interrupt on the SMT sibling of worker core i. Here each client
// socket is bound to a source port whose hash lands on a queue of its own worker's core: the
// reply is received and consumed on one physical core, and every queue carries the same number
// of clients. The placement changes nothing on the NIC: its hash key and indirection table are
// only read. (`set_indirection` below is for `--nic-queues`, which is asked for.)

use std::net::Ipv4Addr;

/// The NIC's RSS configuration for UDP over IPv4, as read from the driver.
pub struct RssMap {
    key: Vec<u8>,
    /// Hash (low bits) -> queue.
    indir: Vec<u32>,
}

const SIOCETHTOOL: libc::c_ulong = 0x8946;
const ETHTOOL_GRXFH: u32 = 0x29;
const ETHTOOL_GRSSH: u32 = 0x46;
const UDP_V4_FLOW: u64 = 0x02;
const RXH_IP_SRC: u64 = 1 << 4;
const RXH_IP_DST: u64 = 1 << 5;
const RXH_L4_B_0_1: u64 = 1 << 6;
const RXH_L4_B_2_3: u64 = 1 << 7;
/// `ETH_RSS_HASH_TOP`: the Toeplitz function.
const HASH_TOEPLITZ: u32 = 1;
const ETHTOOL_SRSSH: u32 = 0x47;

/// The NIC's RSS indirection table (hash -> queue), whatever it hashes on.
pub fn indirection(nic: &str) -> Option<Vec<u32>> {
    let mut head = [ETHTOOL_GRSSH, 0, 0, 0, 0, 0];
    if !ethtool(nic, head.as_mut_ptr() as *mut libc::c_void) { return None; }
    let (indir_size, key_size) = (head[2] as usize, head[3] as usize);
    if indir_size == 0 || indir_size > 65_536 || key_size > 1024 { return None; }
    let mut buf = vec![0u32; 6 + indir_size + key_size.div_ceil(4)];
    buf[0] = ETHTOOL_GRSSH;
    buf[2] = indir_size as u32;
    buf[3] = key_size as u32;
    ethtool(nic, buf.as_mut_ptr() as *mut libc::c_void).then(|| buf[6..6 + indir_size].to_vec())
}

/// Write the indirection table of `nic`: `Some(table)` as given, `None` for the driver's
/// default (every queue, evenly). The hash key and function are left as they are.
pub fn set_indirection(nic: &str, table: Option<&[u32]>) -> bool {
    let entries = table.unwrap_or(&[]);
    // indir_size 0 = default table; key_size 0 and hfunc 0 = no change. The byte after
    // hfunc is the input transform (symmetric hashing) on kernels >= 6.8, where 0xff means
    // "no change" and 0 would switch it off; on older kernels it is reserved and must be 0.
    for input_xfrm in [0xffu32, 0] {
        let mut buf = vec![ETHTOOL_SRSSH, 0, entries.len() as u32, 0, input_xfrm << 8, 0];
        buf.extend_from_slice(entries);
        if ethtool(nic, buf.as_mut_ptr() as *mut libc::c_void) { return true; }
    }
    false
}

/// How many of `queues` queues the table sends anything to.
pub fn queues_fed(table: &[u32], queues: u32) -> u32 {
    (0..queues).filter(|q| table.contains(q)).count() as u32
}

#[repr(C)]
struct IfReq {
    name: [u8; 16],
    data: *mut libc::c_void,
    _pad: [u8; 16],
}

/// One `SIOCETHTOOL` request on `nic`. `data` points at an ethtool command structure.
pub(crate) fn ethtool(nic: &str, data: *mut libc::c_void) -> bool {
    if nic.len() >= 16 { return false; }
    let mut req = IfReq { name: [0; 16], data, _pad: [0; 16] };
    req.name[..nic.len()].copy_from_slice(nic.as_bytes());
    // SAFETY: a datagram socket of our own, closed below; `req` is a properly laid out ifreq
    // whose data pointer the caller keeps valid, and large enough, for the command it holds.
    unsafe {
        let fd = libc::socket(libc::AF_INET, libc::SOCK_DGRAM, 0);
        if fd < 0 { return false; }
        let ok = libc::ioctl(fd, SIOCETHTOOL as _, &mut req) == 0;
        libc::close(fd);
        ok
    }
}

impl RssMap {
    /// Read the RSS key and indirection table of `nic`. `None` when the driver does not
    /// expose them, does not hash with Toeplitz, mixes its inputs (symmetric hashing), or
    /// does not hash UDP on addresses AND ports: in each case the queue of a reply cannot be
    /// chosen through the source port, and sockets are bound as before.
    pub fn read(nic: &str) -> Option<Self> {
        // struct ethtool_rxnfc: cmd, flow_type, data, then the rest (192 bytes in all).
        let mut nfc = [0u64; 32];
        nfc[0] = ETHTOOL_GRXFH as u64 | (UDP_V4_FLOW << 32);
        if !ethtool(nic, nfc.as_mut_ptr() as *mut libc::c_void) { return None; }
        let wanted = RXH_IP_SRC | RXH_IP_DST | RXH_L4_B_0_1 | RXH_L4_B_2_3;
        if nfc[1] & wanted != wanted { return None; }

        // struct ethtool_rxfh: cmd, rss_context, indir_size, key_size, hfunc(u8) input_xfrm(u8)
        // rsvd8[2], rsvd32, then indir_size u32 followed by key_size bytes.
        let mut head = [ETHTOOL_GRSSH, 0, 0, 0, 0, 0];
        if !ethtool(nic, head.as_mut_ptr() as *mut libc::c_void) { return None; }
        let (indir_size, key_size) = (head[2] as usize, head[3] as usize);
        if indir_size == 0 || indir_size > 65_536 || !(4..=1024).contains(&key_size) { return None; }
        let mut buf = vec![0u32; 6 + indir_size + key_size.div_ceil(4)];
        buf[0] = ETHTOOL_GRSSH;
        buf[2] = indir_size as u32;
        buf[3] = key_size as u32;
        if !ethtool(nic, buf.as_mut_ptr() as *mut libc::c_void) { return None; }
        let (hfunc, input_xfrm) = (buf[4] & 0xff, (buf[4] >> 8) & 0xff);
        if (hfunc != 0 && hfunc != HASH_TOEPLITZ) || input_xfrm != 0 { return None; }
        // Hardware indexes the table with the low bits of the hash: only a power-of-two table
        // can be reproduced here.
        if !indir_size.is_power_of_two() { return None; }
        let indir = buf[6..6 + indir_size].to_vec();
        let key: Vec<u8> = buf[6 + indir_size..].iter().flat_map(|w| w.to_ne_bytes()).take(key_size).collect();
        Some(Self { key, indir })
    }

    #[cfg(test)]
    pub fn for_tests(key: Vec<u8>, indir: Vec<u32>) -> Self { Self { key, indir } }

    /// The queue on which a UDP datagram from `src:sport` to `dst:dport` is received.
    pub fn queue_for(&self, src: Ipv4Addr, dst: Ipv4Addr, sport: u16, dport: u16) -> u32 {
        let mut input = [0u8; 12];
        input[0..4].copy_from_slice(&src.octets());
        input[4..8].copy_from_slice(&dst.octets());
        input[8..10].copy_from_slice(&sport.to_be_bytes());
        input[10..12].copy_from_slice(&dport.to_be_bytes());
        self.indir[toeplitz(&self.key, &input) as usize % self.indir.len()]
    }
}

/// The Toeplitz hash of `data` under `key` (Microsoft RSS): for every set bit of the input,
/// XOR in the 32 bits of the key that start at that bit's position.
pub fn toeplitz(key: &[u8], data: &[u8]) -> u32 {
    let key_bit = |i: usize| key.get(i / 8).is_some_and(|b| b >> (7 - i % 8) & 1 == 1);
    let mut window = (0..32).fold(0u32, |w, i| (w << 1) | key_bit(i) as u32);
    let mut hash = 0u32;
    for (n, byte) in data.iter().enumerate() {
        for bit in 0..8 {
            if byte >> (7 - bit) & 1 == 1 { hash ^= window; }
            window = (window << 1) | key_bit(32 + n * 8 + bit) as u32;
        }
    }
    hash
}

/// The range the kernel itself takes source ports from (`ip_local_port_range`): the ports
/// chosen here stay inside it, like the ones the kernel would have picked.
fn local_port_range() -> (u16, u16) {
    std::fs::read_to_string("/proc/sys/net/ipv4/ip_local_port_range").ok()
        .and_then(|s| parse_port_range(&s))
        .unwrap_or((32_768, 60_999))
}

fn parse_port_range(text: &str) -> Option<(u16, u16)> {
    let mut it = text.split_whitespace().map(|v| v.parse::<u16>().ok());
    match (it.next()??, it.next()??) {
        (first, last) if first >= 1024 && last > first => Some((first, last)),
        _ => None,
    }
}

impl RssMap {
    /// True when the table sends anything to `queue`.
    pub fn feeds(&self, queue: u32) -> bool { self.indir.contains(&queue) }
}

/// Where the replies of one worker's clients should arrive.
#[derive(Clone)]
pub struct RxPlace {
    pub map: std::sync::Arc<RssMap>,
    /// The queues whose interrupt runs on this worker's core.
    pub queues: Vec<u32>,
}

impl RxPlace {
    /// A source port, at or after `start` in the range tried, for which the replies of
    /// `server` to `local` arrive on one of this worker's queues. `tried` is how many ports
    /// have been looked at so far (the caller moves on when a port is taken).
    pub fn port(&self, server: std::net::SocketAddrV4, local: Ipv4Addr, start: u16, tried: &mut u32) -> Option<u16> {
        let (first, last) = local_port_range();
        let span = (last - first + 1) as u32;
        while *tried < span {
            let port = (first as u32 + (start as u32 + *tried) % span) as u16;
            *tried += 1;
            if self.queues.contains(&self.map.queue_for(*server.ip(), local, server.port(), port)) {
                return Some(port);
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The verification key and vectors of the Microsoft RSS specification.
    const KEY: [u8; 40] = [
        0x6d, 0x5a, 0x56, 0xda, 0x25, 0x5b, 0x0e, 0xc2, 0x41, 0x67, 0x25, 0x3d, 0x43, 0xa3, 0x8f, 0xb0,
        0xd0, 0xca, 0x2b, 0xcb, 0xae, 0x7b, 0x30, 0xb4, 0x77, 0xcb, 0x2d, 0xa3, 0x80, 0x30, 0xf2, 0x0c,
        0x6a, 0x42, 0xb7, 0x3b, 0xbe, 0xac, 0x01, 0xfa,
    ];

    fn input(src: [u8; 4], sport: u16, dst: [u8; 4], dport: u16) -> [u8; 12] {
        let mut v = [0u8; 12];
        v[0..4].copy_from_slice(&src);
        v[4..8].copy_from_slice(&dst);
        v[8..10].copy_from_slice(&sport.to_be_bytes());
        v[10..12].copy_from_slice(&dport.to_be_bytes());
        v
    }

    #[test]
    fn the_hash_matches_the_published_verification_vectors() {
        let cases = [
            (([66, 9, 149, 187], 2794u16, [161, 142, 100, 80], 1766u16), 0x51cc_c178u32, 0x323e_8fc2u32),
            (([199, 92, 111, 2], 14230, [65, 69, 140, 83], 4739), 0xc626_b0ea, 0xd718_262a),
            (([24, 19, 198, 95], 12898, [12, 22, 207, 184], 38024), 0x5c2b_394a, 0xd2d0_a5de),
        ];
        for ((src, sport, dst, dport), with_ports, addresses_only) in cases {
            let v = input(src, sport, dst, dport);
            assert_eq!(toeplitz(&KEY, &v), with_ports, "{src:?}:{sport}");
            assert_eq!(toeplitz(&KEY, &v[..8]), addresses_only, "{src:?}");
        }
    }

    #[test]
    fn a_port_is_found_for_each_queue_and_lands_on_it() {
        let map = std::sync::Arc::new(RssMap { key: KEY.to_vec(), indir: (0..512u32).map(|i| i % 16).collect() });
        let server = std::net::SocketAddrV4::new(Ipv4Addr::new(10, 159, 0, 2), 53);
        let local = Ipv4Addr::new(10, 159, 0, 1);
        for q in 0..16u32 {
            let place = RxPlace { map: map.clone(), queues: vec![q] };
            let mut tried = 0;
            let port = place.port(server, local, 1234, &mut tried).expect("a port for every queue");
            assert_eq!(map.queue_for(*server.ip(), local, 53, port), q);
            // The next call moves on: a port that is taken is not proposed again.
            let next = place.port(server, local, 1234, &mut tried).unwrap();
            assert_ne!(next, port);
        }
        let nowhere = RxPlace { map, queues: vec![99] };
        assert_eq!(nowhere.port(server, local, 0, &mut 0), None);
    }

    #[test]
    fn a_table_left_on_eight_queues_is_seen_as_feeding_eight_of_sixteen() {
        let eight: Vec<u32> = (0..512u32).map(|i| i % 8).collect();
        let sixteen: Vec<u32> = (0..512u32).map(|i| i % 16).collect();
        assert_eq!(queues_fed(&eight, 16), 8);
        assert_eq!(queues_fed(&sixteen, 16), 16);
        assert_eq!(queues_fed(&sixteen, 8), 8);
    }

    #[test]
    fn the_port_range_is_the_kernels_own_or_a_sane_default() {
        assert_eq!(parse_port_range("32768\t60999\n"), Some((32_768, 60_999)));
        assert_eq!(parse_port_range("1024 65535"), Some((1024, 65_535)));
        assert_eq!(parse_port_range("80 90"), None, "privileged ports are never used");
        assert_eq!(parse_port_range("garbage"), None);
    }
}
