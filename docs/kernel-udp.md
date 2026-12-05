# Kernel UDP path

The default transport: how it reaches its figures, and what it changes on the host while it runs. Back to the [README](../README.md).

Measured on a Threadripper PRO 5995WX, two X710 back to back, Runbound (AF_XDP, 8 cores) as
target, generator on 16 cores with 16 NIC queues, 5 s runs, median of 3, M q/s
(`dnsperf -T 16 -q 20000` for reference):

| clients | before the 2026-11-14 audit (`e32c923`) | this version | dnsperf 2.14 |
|---|---|---|---|
| 8 | 2.40 | 3.38 | 1.92 |
| 16 | 4.00 | 6.73 | 2.07 |
| 32 | 4.48 | 8.27 | 1.99 |
| 64 | 4.29 | 8.36 | 2.03 |
| 128 | 4.26 | 8.03 | 1.98 |
| 256 | 4.10 | 7.55 | 1.91 |
| default (`-c` not given) | 3.71 (16 clients) | 8.40 (64 clients) | |

No query lost in any of the 21 runs of the "this version" column (33 to 43 million each).

A kernel-UDP run is kernel time: 91-95 % of the worker CPUs is spent in the kernel, 1-4 % in
dnsmark. So the gains come from how the kernel is used, not from user code. For a query and
its reply to stay on one physical core from end to end:

- **the queue interrupts next to the workers**: the receive softirq of queue i runs on the SMT
  sibling of worker core i;
- **each worker core on its own transmit queue** (XPS): the buffer of a query is freed on the
  core that allocated it;
- **each client on a source port whose replies arrive on its own core's queue**: the NIC picks
  the receive queue by a hash of the reply's addresses and ports (RSS), so dnsmark reads the
  NIC's hash key and table and binds each socket to a port that hashes to the right queue.
  The clients are then spread over the queues as evenly as their numbers divide (left to chance, three interrupt CPUs
  sat at 97-100 % with the others under 25 %), and the loss on the generator's own RX ring
  goes away;
- **segmented sends** (UDP GSO): a run of equal-length queries crosses the stack once.

**The number of NIC queues decides how far this goes.** With 8 queues for 16 worker cores the
receive side is the limit: 4.0 M q/s at 64 clients, against 8.4 M with 16. Either set it once
(`ethtool -L <nic> combined 16`) or let dnsmark do it for the run with `--nic-queues auto`
(8.30 / 8.33 / 8.30 M q/s from a NIC left at 8 queues, count and RSS table put back after each
run). The link restarts each time the count changes (0.4 to 1.2 s on an X710), which is why it
is not done unasked. A NIC whose RSS table was set by hand keeps it when its queue count grows:
the new queues then receive nothing (4.4 M q/s with "16" queues); dnsmark says so at start-up.

For the duration of a run, and put back at the end - including on SIGINT, SIGTERM, SIGHUP,
SIGQUIT and on a panic, but not after SIGKILL - dnsmark changes on the host, when it runs as
root: the CPU frequency governor (`performance`); for a closed-loop kernel-UDP run, the
affinity of the generator NIC's queue interrupts and its `xps_cpus` maps
(`--no-irq-steering` leaves both alone, and the source ports to the kernel); with
`--nic-queues`, the queue count and, if it has to, the RSS table (the driver hands out its
interrupt affinities and transmit-queue maps again when the count changes: what had been set
by hand there is not put back); with `--xdp`, the RSS table
and the attached XDP program. Nothing else: not the ring sizes, not the qdisc.

What bounds a kernel-UDP run past its peak (32 to 64 clients here) is the kernel's cost per packet,
which grows with the number of sockets a thread serves: 7.55 M q/s at 256 clients against
8.36 M at 64. Syscall entry is not that cost: 1.2 M syscalls per second for 8.2 M packets,
about 1.5 % of the worker CPUs - an io_uring loop would recover no more than that. For more
than the kernel path gives, `--xdp`.
