// AF_XDP UMEM — shared memory region between kernel and user space.
// Adapted from Runbound's xdp/umem.rs. One UMEM per socket carries both directions: the
// first RING_SIZE frames feed the fill ring (RX), the rest are the TX pool.


use std::os::fd::RawFd;
use std::sync::atomic::{fence, Ordering};
use std::{ptr, slice};

use libc::{
    MAP_ANONYMOUS, MAP_FAILED, MAP_POPULATE, MAP_SHARED, PROT_READ, PROT_WRITE,
    mmap, munmap,
};

// ── Frame configuration ────────────────────────────────────────────────────

pub const FRAME_SIZE: u32 = 2048;
pub const FRAME_COUNT: u32 = 16384;
pub const RING_SIZE: u32 = 4096;

// ── Kernel constants (from <linux/if_xdp.h>) ──────────────────────────────

pub const SOL_XDP: libc::c_int = 283;
pub const XDP_MMAP_OFFSETS: libc::c_int = 1;
pub const XDP_RX_RING: libc::c_int = 2;
pub const XDP_TX_RING: libc::c_int = 3;
pub const XDP_UMEM_REG: libc::c_int = 4;
pub const XDP_UMEM_FILL_RING: libc::c_int = 5;
pub const XDP_UMEM_COMPLETION_RING: libc::c_int = 6;

pub const XDP_PGOFF_RX_RING: libc::off_t = 0;
pub const XDP_PGOFF_TX_RING: libc::off_t = 0x8000_0000;
pub const XDP_UMEM_PGOFF_FILL_RING: libc::off_t = 0x1_0000_0000;
pub const XDP_UMEM_PGOFF_COMPLETION_RING: libc::off_t = 0x1_8000_0000;

pub const XDP_RING_NEED_WAKEUP: u32 = 1;

pub const XDP_ZEROCOPY: u16 = 1 << 2;
pub const XDP_COPY: u16 = 1 << 1;
pub const XDP_USE_NEED_WAKEUP: u16 = 1 << 3;

#[repr(C)]
pub struct XdpUmemReg {
    pub addr: u64,
    pub len: u64,
    pub chunk_size: u32,
    pub headroom: u32,
    pub flags: u32,
    pub tx_metadata_len: u32,
}

#[repr(C)]
pub struct XdpRingOffsets {
    pub producer: u64,
    pub consumer: u64,
    pub desc: u64,
    pub flags: u64,
}

#[repr(C)]
pub struct XdpMmapOffsets {
    pub rx: XdpRingOffsets,
    pub tx: XdpRingOffsets,
    pub fr: XdpRingOffsets,
    pub cr: XdpRingOffsets,
}

#[repr(C)]
#[derive(Copy, Clone, Default)]
pub struct XdpDesc {
    pub addr: u64,
    pub len: u32,
    pub options: u32,
}

#[repr(C)]
pub struct SockaddrXdp {
    pub sxdp_family: u16,
    pub sxdp_flags: u16,
    pub sxdp_ifindex: u32,
    pub sxdp_queue_id: u32,
    pub sxdp_shared_umem_fd: u32,
}

// ── Fill / completion ring (u64 UMEM offsets) ─────────────────────────────

pub struct AddrRing {
    /// The whole mapping, for `Drop`.
    _map:     *mut u8,
    _mapsize: usize,
    producer: *mut u32,
    consumer: *mut u32,
    flags:    *mut u32,
    descs:    *mut u64,
    pub size: u32,
    pub mask: u32,
}

unsafe impl Send for AddrRing {}

impl Drop for AddrRing {
    fn drop(&mut self) {
        // SAFETY: `_map` / `_mapsize` are exactly what mmap returned for this ring, and no
        // pointer into it outlives the ring. Without this the mapping kept a reference on the
        // socket: close() did not release the queue or the UMEM until the process exited.
        unsafe { munmap(self._map as *mut libc::c_void, self._mapsize); }
    }
}

impl AddrRing {
    pub fn enqueue_batch(&self, addrs: &[u64]) -> usize {
        let prod = unsafe { ptr::read_volatile(self.producer) };
        let cons = unsafe { ptr::read_volatile(self.consumer) };
        let free = self.size.wrapping_sub(prod.wrapping_sub(cons)) as usize;
        let n = addrs.len().min(free);
        for (i, &a) in addrs[..n].iter().enumerate() {
            let idx = prod.wrapping_add(i as u32) & self.mask;
            unsafe { ptr::write_volatile(self.descs.add(idx as usize), a); }
        }
        fence(Ordering::Release);
        unsafe { ptr::write_volatile(self.producer, prod.wrapping_add(n as u32)); }
        n
    }

    pub fn dequeue_all(&self) -> Vec<u64> {
        // Order: the producer index, THEN the fence, THEN the slots it covers. An acquire
        // fence placed before the index load orders nothing about that load, so on a weakly
        // ordered CPU the slot loads could be satisfied before the index arrived - reading a
        // slot the kernel had not written yet. x86 never reorders load-load, which is why
        // this was invisible on the bench; aarch64 is a published target and does.
        let prod = unsafe { ptr::read_volatile(self.producer) };
        fence(Ordering::Acquire);
        // Our own index: we are its only writer, so it needs no ordering of its own.
        let cons = unsafe { ptr::read_volatile(self.consumer) };
        let available = prod.wrapping_sub(cons) as usize;
        let mut out = Vec::with_capacity(available);
        for i in 0..available {
            let idx = cons.wrapping_add(i as u32) & self.mask;
            out.push(unsafe { ptr::read_volatile(self.descs.add(idx as usize)) });
        }
        if available > 0 {
            // The slots are handed back only once they have been read: without this the
            // kernel could refill one whose load was still in flight.
            fence(Ordering::Release);
            unsafe { ptr::write_volatile(self.consumer, cons.wrapping_add(available as u32)); }
        }
        out
    }

    pub fn needs_wakeup(&self) -> bool {
        // A hint the kernel sets; the fence goes after the load, where it orders what we do
        // about it. Before the load it ordered nothing.
        let flags = unsafe { ptr::read_volatile(self.flags) };
        fence(Ordering::Acquire);
        (flags & XDP_RING_NEED_WAKEUP) != 0
    }
}

// ── RX ring (XdpDesc descriptors) ─────────────────────────────────────────

pub struct DescRing {
    /// The whole mapping, for `Drop`.
    _map:     *mut u8,
    _mapsize: usize,
    producer: *mut u32,
    consumer: *mut u32,
    descs:    *mut XdpDesc,
    pub size: u32,
    pub mask: u32,
}

unsafe impl Send for DescRing {}

impl DescRing {
    /// Descriptors produced and not yet consumed by the other side.
    pub fn pending(&self) -> u32 {
        // SAFETY: both pointers lie inside this ring's live mapping.
        let (prod, cons) = unsafe { (ptr::read_volatile(self.producer), ptr::read_volatile(self.consumer)) };
        prod.wrapping_sub(cons)
    }
}

impl Drop for DescRing {
    fn drop(&mut self) {
        // SAFETY: as for `AddrRing`.
        unsafe { munmap(self._map as *mut libc::c_void, self._mapsize); }
    }
}

impl DescRing {
    /// Submit descriptors to the TX ring.  Returns number actually enqueued.
    pub fn produce_tx(&self, descs: &[XdpDesc]) -> usize {
        let prod = unsafe { ptr::read_volatile(self.producer) };
        let cons = unsafe { ptr::read_volatile(self.consumer) };
        let free = self.size.wrapping_sub(prod.wrapping_sub(cons)) as usize;
        let n = descs.len().min(free);
        // A composite volatile store gives no guarantee of its own about field order or
        // atomicity; what makes this safe is the release fence below, which publishes the
        // index only once every field of every descriptor is written.
        for (i, desc) in descs[..n].iter().enumerate() {
            let idx = prod.wrapping_add(i as u32) & self.mask;
            unsafe { ptr::write_volatile(self.descs.add(idx as usize), *desc); }
        }
        if n > 0 {
            fence(Ordering::Release);
            unsafe { ptr::write_volatile(self.producer, prod.wrapping_add(n as u32)); }
        }
        n
    }

    pub fn consume_rx(&self) -> Vec<XdpDesc> {
        // Same ordering as `AddrRing::dequeue_all`, and for the same reason: the index, the
        // fence, then the descriptors. A descriptor read before its index is published is a
        // descriptor the kernel may not have written.
        let prod = unsafe { ptr::read_volatile(self.producer) };
        fence(Ordering::Acquire);
        let cons = unsafe { ptr::read_volatile(self.consumer) };
        let available = prod.wrapping_sub(cons) as usize;
        if available == 0 { return Vec::new(); }
        let mut out = Vec::with_capacity(available);
        for i in 0..available {
            let idx = cons.wrapping_add(i as u32) & self.mask;
            out.push(unsafe { ptr::read_volatile(self.descs.add(idx as usize)) });
        }
        fence(Ordering::Release);
        unsafe { ptr::write_volatile(self.consumer, cons.wrapping_add(available as u32)); }
        out
    }
}

// ── UMEM ──────────────────────────────────────────────────────────────────

pub struct Umem {
    pub area:     *mut u8,
    pub area_len: usize,
    pub fill:     AddrRing,
    pub comp:     AddrRing,
}

unsafe impl Send for Umem {}

/// Migrate the UMEM pages to NUMA `node` (the NIC's node). MAP_POPULATE faults the
/// pages on the allocating thread's node, which is usually REMOTE to the NIC — then
/// every DMA and every worker access crosses the interconnect (measured: the X520 on
/// node 4 while workers ran on node 0 capped per-core throughput). Binding with
/// MPOL_MF_MOVE migrates the already-faulted pages to the NIC's local node.
pub fn mbind_to_node(area: *mut u8, len: usize, node: usize) -> bool {
    const MPOL_BIND: libc::c_long = 2;
    const MPOL_MF_MOVE: libc::c_long = 1 << 1;
    let mut nodemask: [u64; 16] = [0; 16]; // up to 1024 NUMA nodes
    if node / 64 >= nodemask.len() { return false; }
    nodemask[node / 64] = 1u64 << (node % 64);
    let rc = unsafe {
        libc::syscall(
            libc::SYS_mbind,
            area as usize as libc::c_long,
            len as libc::c_long,
            MPOL_BIND,
            nodemask.as_ptr() as libc::c_long,
            1024i64, // maxnode (bits in the mask)
            MPOL_MF_MOVE,
        )
    };
    rc == 0
}

impl Umem {
    /// Returns (Umem, tx_pool) where tx_pool contains UMEM frame offsets
    /// for the TX path (frames RING_SIZE..FRAME_COUNT).
    pub unsafe fn new(xsk_fd: RawFd) -> Result<(Self, Vec<u64>), String> {
        // UMEM is FRAME_COUNT*FRAME_SIZE (~32 MiB) per worker, touched randomly at
        // multi-Mpps. 4 KiB pages => heavy dTLB pressure; back it with 2 MiB huge
        // pages when available (one TLB entry per 2 MiB), fall back to 4 KiB.
        const HUGE_2M: usize = 2 * 1024 * 1024;
        let raw_len = (FRAME_COUNT * FRAME_SIZE) as usize;
        let area_len = (raw_len + HUGE_2M - 1) & !(HUGE_2M - 1);

        let mut area = mmap(
            ptr::null_mut(),
            area_len,
            PROT_READ | PROT_WRITE,
            MAP_SHARED | MAP_ANONYMOUS | MAP_POPULATE | libc::MAP_HUGETLB,
            -1,
            0,
        );
        if area == MAP_FAILED {
            // No huge pages provisioned — fall back to 4 KiB (area_len is a
            // multiple of 2 MiB, hence also of 4 KiB, so munmap/REG stay valid).
            area = mmap(
                ptr::null_mut(),
                area_len,
                PROT_READ | PROT_WRITE,
                MAP_SHARED | MAP_ANONYMOUS | MAP_POPULATE,
                -1,
                0,
            );
        }
        if area == MAP_FAILED {
            return Err(format!("UMEM mmap: {}", std::io::Error::last_os_error()));
        }
        let area = area as *mut u8;

        let reg = XdpUmemReg {
            addr: area as u64,
            len: area_len as u64,
            chunk_size: FRAME_SIZE,
            headroom: 0,
            flags: 0,
            tx_metadata_len: 0,
        };
        let rc = libc::setsockopt(
            xsk_fd, SOL_XDP, XDP_UMEM_REG,
            &reg as *const _ as *const libc::c_void,
            std::mem::size_of::<XdpUmemReg>() as libc::socklen_t,
        );
        if rc != 0 {
            munmap(area as *mut libc::c_void, area_len);
            return Err(format!("XDP_UMEM_REG: {}", std::io::Error::last_os_error()));
        }

        for (opt, sz) in [
            (XDP_UMEM_FILL_RING, RING_SIZE),
            (XDP_UMEM_COMPLETION_RING, RING_SIZE),
        ] {
            let rc = libc::setsockopt(
                xsk_fd, SOL_XDP, opt,
                &sz as *const _ as *const libc::c_void,
                std::mem::size_of::<u32>() as libc::socklen_t,
            );
            if rc != 0 {
                munmap(area as *mut libc::c_void, area_len);
                return Err(format!("setsockopt ring ({opt}): {}", std::io::Error::last_os_error()));
            }
        }

        let offsets = get_mmap_offsets(xsk_fd)
            .inspect_err(|_| { unsafe { munmap(area as *mut libc::c_void, area_len); } })?;

        let fill = mmap_addr_ring(xsk_fd, XDP_UMEM_PGOFF_FILL_RING, &offsets.fr, RING_SIZE)
            .inspect_err(|_| { unsafe { munmap(area as *mut libc::c_void, area_len); } })?;
        let comp = mmap_addr_ring(xsk_fd, XDP_UMEM_PGOFF_COMPLETION_RING, &offsets.cr, RING_SIZE)
            .inspect_err(|_| { unsafe { munmap(area as *mut libc::c_void, area_len); } })?;

        // RX fill ring: frames 0..RING_SIZE
        let rx_addrs: Vec<u64> = (0..RING_SIZE).map(|i| (i * FRAME_SIZE) as u64).collect();
        fill.enqueue_batch(&rx_addrs);
        // TX pool: remaining frames RING_SIZE..FRAME_COUNT (already mmap'd)
        let tx_pool: Vec<u64> = (RING_SIZE..FRAME_COUNT).map(|i| (i * FRAME_SIZE) as u64).collect();

        Ok((Umem { area, area_len, fill, comp }, tx_pool))
    }

    pub unsafe fn frame(&self, offset: u64, len: usize) -> &[u8] {
        debug_assert!((offset as usize).saturating_add(len) <= self.area_len);
        slice::from_raw_parts(self.area.add(offset as usize), len)
    }

    /// Raw mutable pointer into UMEM at `offset`. Used by XDP TX senders to
    /// write Ethernet frames directly into shared memory.
    pub fn ptr_at(&self, offset: u64) -> *mut u8 {
        unsafe { self.area.add(offset as usize) }
    }
}

impl Drop for Umem {
    fn drop(&mut self) {
        unsafe { munmap(self.area as *mut libc::c_void, self.area_len); }
    }
}

// ── Ring setup helpers ─────────────────────────────────────────────────────

pub unsafe fn get_mmap_offsets(fd: RawFd) -> Result<XdpMmapOffsets, String> {
    let mut offsets = std::mem::MaybeUninit::<XdpMmapOffsets>::uninit();
    let mut optlen = std::mem::size_of::<XdpMmapOffsets>() as libc::socklen_t;
    let rc = libc::getsockopt(
        fd, SOL_XDP, XDP_MMAP_OFFSETS,
        offsets.as_mut_ptr() as *mut libc::c_void,
        &mut optlen,
    );
    if rc != 0 {
        return Err(format!("XDP_MMAP_OFFSETS: {}", std::io::Error::last_os_error()));
    }
    Ok(offsets.assume_init())
}

pub unsafe fn get_rx_tx_offsets(fd: RawFd) -> Result<(XdpRingOffsets, XdpRingOffsets), String> {
    let o = get_mmap_offsets(fd)?;
    Ok((o.rx, o.tx))
}

unsafe fn mmap_addr_ring(
    fd: RawFd,
    pgoff: libc::off_t,
    off: &XdpRingOffsets,
    size: u32,
) -> Result<AddrRing, String> {
    let mapsize = off.desc as usize + size as usize * std::mem::size_of::<u64>();
    let map = mmap(
        ptr::null_mut(), mapsize,
        PROT_READ | PROT_WRITE,
        MAP_SHARED | MAP_POPULATE,
        fd, pgoff,
    );
    if map == MAP_FAILED {
        return Err(format!("addr ring mmap (pgoff={pgoff:#x}): {}", std::io::Error::last_os_error()));
    }
    let map = map as *mut u8;
    Ok(AddrRing {
        _map: map, _mapsize: mapsize,
        producer: map.add(off.producer as usize) as *mut u32,
        consumer: map.add(off.consumer as usize) as *mut u32,
        flags:    map.add(off.flags    as usize) as *mut u32,
        descs:    map.add(off.desc     as usize) as *mut u64,
        size, mask: size - 1,
    })
}

pub unsafe fn mmap_desc_ring(
    fd: RawFd,
    pgoff: libc::off_t,
    off: &XdpRingOffsets,
    size: u32,
) -> Result<DescRing, String> {
    let mapsize = off.desc as usize + size as usize * std::mem::size_of::<XdpDesc>();
    let map = mmap(
        ptr::null_mut(), mapsize,
        PROT_READ | PROT_WRITE,
        MAP_SHARED | MAP_POPULATE,
        fd, pgoff,
    );
    if map == MAP_FAILED {
        return Err(format!("desc ring mmap (pgoff={pgoff:#x}): {}", std::io::Error::last_os_error()));
    }
    let map = map as *mut u8;
    Ok(DescRing {
        _map: map, _mapsize: mapsize,
        producer: map.add(off.producer as usize) as *mut u32,
        consumer: map.add(off.consumer as usize) as *mut u32,
        descs:    map.add(off.desc     as usize) as *mut XdpDesc,
        size, mask: size - 1,
    })
}
