# dnsmark

**The DNS load generator that measures at the wire — and tells you when the wire is the wall.**

A single static binary that drives a DNS server from a few thousand to **line-rate
millions of queries per second**, reads throughput straight off the NIC hardware
counters, and refuses to quote a number it can't prove. Honest latency, an optional
zero-copy AF_XDP datapath, and a saturation-finding ramp — with every mechanism
written down in the [whitepaper](docs/WHITEPAPER.md), referenced to its source.

[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)
[![Release](https://img.shields.io/github/v/release/redlemonbe/dnsmark)](https://github.com/redlemonbe/dnsmark/releases/latest)
[![GitHub Sponsors](https://img.shields.io/github/sponsors/redlemonbe?style=flat&logo=github&label=Sponsor)](https://github.com/sponsors/redlemonbe)

> **Authorized testing only.**
> Only use dnsmark against DNS servers you own or have explicit written authorization to test.

---

## Why dnsmark

Most DNS benchmarks report a number and ask you to trust it. dnsmark reports a number
**and the evidence behind it** — read at the NIC, decomposed into its parts, and
labelled with what it does and does not mean.

- **Line-rate generation.** An optional zero-copy **AF_XDP** datapath builds DNS frames
  straight into the NIC's UMEM and transmits them with no kernel stack and no per-packet
  syscall. On a 10 GbE NIC it saturates the link — well beyond what a kernel-socket
  generator reaches — and scales per core.

- **Truth read at the wire.** Throughput is the receiver NIC's own hardware counter
  (`rx_packets + rx_missed_errors + rx_fifo_errors + rx_over_errors` — the ring-overflow
  terms recover replies the host never drained), reported by dnsmark itself as
  **`Server throughput (NIC rx)`**. No manual `ethtool -S` step. It counts the replies
  that physically left the server, so it stays comparable across tools and datapaths.

- **It tells you what the wall is.** From its own hardware observations, dnsmark divides
  that authoritative rate by the line-rate ceiling implied by the average on-wire reply
  size and the link speed, and prints a **`% of line rate`** with a verdict —
  **wire-bound** (≥ 90 %, the Ethernet link is the limit) or **link-headroom** (< 90 %,
  the server or the generator is). Self-contained, both AF_XDP and kernel-UDP; emitted for
  fixed/flood runs (in `--ramp`, the DSD Capacity summary is the throughput answer).

- **Honest latency, or none at all.** When the run ends the workers stop sending and keep
  collecting replies for up to `min(timeout, 1 s)`; only what never came back is counted as
  **lost** (`sent == completed + lost`, dnsperf-compatible). Timeouts are never latency
  samples — the histogram holds real responses only, so the tail is never padded with
  fabricated RTTs. And in a pure firehose, dnsmark reports `0.000 ms` rather than a
  meaningless per-batch figure. Absolute latency is validated against a **wire capture**,
  not asserted.

- **Finds the knee, not just an octave.** `--ramp` runs **Dichotomic Saturation Discovery**:
  it doubles QPS to bracket the maximum, then binary-searches inside the bracket to within
  5 % — so it reports the *real* saturation point, not the nearest power of two.

- **Deterministic placement.** Workers pin to NIC-local **physical** cores (HT excluded, no
  real-time scheduling) for repeatable results, and confine themselves to the NIC's NUMA
  node automatically — no `numactl`, no tuning ritual.

The trade-offs and the exact measurement methodology are written down, not glossed over —
see the **[whitepaper](docs/WHITEPAPER.md)**.

---

## Measured — server ceilings (2026-07-03)

Four resolvers in strict parity (forward + cache, DNSSEC off, 100k-domain corpus warmed to
all-cache-hit), single 10 GbE Intel X710 (i40e), driven by four generators.
**Truth = receiver NIC tx_packets ÷ 20 s** — the replies the server actually put on the
wire, the one measure that makes cross-tool numbers comparable. Peak qps over all four
generators:

| Server | Peak (NIC tx) | vs BIND9 |
|---|---:|---:|
| Runbound (xdp:yes) | **12.5 M** | ~6.6× |
| Runbound (xdp:no)  | 6.8 M | ~3.6× |
| Unbound 1.22       | 3.1 M | ~1.6× |
| BIND9 9.x          | 1.9 M | 1× |

Runbound's AF_XDP fast path roughly doubles its own kernel-path ceiling (~6.8 M → ~12.5 M).

> **Read this before quoting a headline.** The number a benchmark reports depends on the
> *generator's* load discipline as much as on the server. Open-loop AF_XDP firehoses
> (dnsmark `--xdp`, kxdpgun) push a robust server hardest — but BIND9 **collapses** under the
> 13 M XDP firehose (872 k / 1.03 M qps) versus 1.89 M under the gentler kernel-UDP load:
> classic receiver livelock. The receiver-NIC-tx counter captures the truth in every case,
> which is exactly why it is the reference here.

Caveats, honestly: single 20 s runs (±10–15 % run-to-run, not averaged). The 12.5 M figure
exceeds the ~9.85 M/s line rate for 103 B replies because this warm produced smaller average
replies (line rate is reply-size dependent). Full method, per-generator table, and analysis:
**[docs/benchmarking.md](docs/benchmarking.md)**.

---

## What dnsmark adds over dnsperf

The canonical closed-loop DNS load tool is **dnsperf** (DNS-OARC). dnsmark speaks the same
UDP/TCP/DoT and is designed to be directly comparable to it — this table is what dnsmark
adds on top.

| | dnsperf | dnsmark |
|---|:---:|:---:|
| UDP / TCP / DoT | ✅ | ✅ |
| Built-in auto-ramp to max QPS | separate companion tool | ✅ `--ramp` (Dichotomic Saturation Discovery) |
| Side-by-side two-server compare | ❌ | ✅ `--compare` |
| Live TUI dashboard | ❌ | ✅ |
| p50 / p95 / p99 / p999 | average + per-query `-v` | ✅ built-in HDR histogram |
| Wire-bound vs. server-bound verdict | ❌ | ✅ line-rate awareness (`% of line rate`) |
| Throughput read at the NIC hardware counter | ❌ | ✅ `Server throughput (NIC rx)` |
| JSON output | ❌ | ✅ `--json` |
| AF_XDP zero-copy datapath | ❌ | ✅ `--xdp` |
| EDNS(0) queries | ✅ `-e` | ✅ `--edns`, at AF_XDP line rate as well |
| Single static binary, no deps | ❌ | ✅ musl |

> **kxdpgun** (the AF_XDP DNS generator shipped with Knot DNS) also does zero-copy XDP and
> JSON — it is the open-loop peer dnsmark is benchmarked against separately in
> [docs/dnsmark-vs-kxdpgun.md](docs/dnsmark-vs-kxdpgun.md). The table above is versus the
> mainstream closed-loop tool.

> **Latency honesty.** A closed-loop generator's absolute latency is never "the server's
> latency" — it includes the tool's own client-side overhead. Anchor on a wire capture; see
> [Measurement accuracy](#measurement-accuracy--transport) and the
> [whitepaper](docs/WHITEPAPER.md).

---

## Install

```bash
# x86_64 static (musl — no dependencies)
curl -Lo dnsmark https://github.com/redlemonbe/dnsmark/releases/latest/download/dnsmark-x86_64-unknown-linux-musl
chmod +x dnsmark && sudo mv dnsmark /usr/local/bin/

# x86_64 glibc (servers with glibc >= 2.17)
curl -Lo dnsmark https://github.com/redlemonbe/dnsmark/releases/latest/download/dnsmark-x86_64-unknown-linux-gnu
chmod +x dnsmark && sudo mv dnsmark /usr/local/bin/

# aarch64 static (Graviton, Raspberry Pi 4/5 — musl)
curl -Lo dnsmark https://github.com/redlemonbe/dnsmark/releases/latest/download/dnsmark-aarch64-unknown-linux-musl
chmod +x dnsmark && sudo mv dnsmark /usr/local/bin/

# aarch64 glibc
curl -Lo dnsmark https://github.com/redlemonbe/dnsmark/releases/latest/download/dnsmark-aarch64-unknown-linux-gnu
chmod +x dnsmark && sudo mv dnsmark /usr/local/bin/
```

> Run dnsmark on a **separate machine** from the DNS server under test.

---

## Quick start

```bash
# Find max sustainable QPS (auto-ramp — no -Q or -l needed, builtin corpus)
dnsmark -s 192.0.2.1

# Fixed load — 5 000 QPS for 60 s
dnsmark -s 192.0.2.1 -Q 5000 -l 60

# Query file (one `name [type]` per line, `#` or `;` comments; omit -d to use the builtin 2000-domain corpus)
dnsmark -s 192.0.2.1 -d queries.txt -l 30

# Compare two servers side by side
dnsmark -s 192.0.2.1 --compare 192.0.2.2 -l 30

# DNS over TCP, DNS over TLS (port 853 by default; --tls-insecure for a self-signed lab target)
dnsmark -s 192.0.2.1 --protocol tcp -l 30
dnsmark -s 192.0.2.1 --protocol dot --tls-insecure -l 30

# JSON output (CI/CD — the complete, stable interface)
dnsmark -s 192.0.2.1 -l 10 -q --json
```

---

### TCP and DoT

`-c` is the number of **persistent connections**; each carries up to `--max-outstanding`
queries at a time (RFC 7766 pipelining), replies matched by DNS id. A connection starts with
one query and opens its window as replies come back. If the target closes a connection with
queries in flight, they are counted as errors and the client adapts to what the target
delivers per connection; a target that limits the connections of one client (Runbound: 20)
shows up as errors and a warning - lower `-c`.

Same target (Runbound), 16 connections, 5 s, median of 3: dnsmark 119,302 q/s, dnsperf
115,046 q/s - both bound by the target. DoT, 8 connections: 61,216 q/s for both.

### DoQ

`--protocol doq` is DNS over QUIC (RFC 9250): one query per bidirectional stream, ALPN `doq`,
port 853 by default, `--tls-insecure` for a self-signed lab target. `-c` counts QUIC
connections (each on its own UDP socket, so its own source port) and `--max-outstanding` the
streams one connection carries at a time; a query's DNS id is 0, as the RFC asks, since the
stream identifies the exchange. The run ends with what the QUIC layer did - connections
established, connections the target or the network ended, and whether 0-RTT was used (it is
not: dnsmark does not resume a session, so every connection pays a 1-RTT handshake).

The QUIC stack is `quinn` over `rustls`. Against a target that serves DoQ with the same stack,
the figures are its datapath; against one that serves it with another, part of what is measured
is the difference between the two implementations - say which, when publishing a DoQ figure.

Measured with the generator and the target sharing one container's 16 cores (so: the cost of
the path, not a server capacity), Runbound as target, 20 s runs, and DoT measured on the same
target at the same `-c` so the two can be compared: DoQ 308,139 q/s at p50 1.93 ms against DoT
638,763 q/s at p50 0.80 ms with 8 connections; DoQ 284,776 q/s at p50 4.02 ms against DoT
1,116,460 q/s at p50 1.24 ms with 16. One stream per query costs more than a pipelined byte
stream, and more connections stop helping DoQ where they still help DoT. On this box the
target's QUIC crypto runs on the generator's cores, so the split between RFC 9250, the shared
CPU and `quinn` itself is not measured here.

Two things to know when reading a DoQ latency: the clock starts before the stream is opened,
so a target that grants fewer streams than `--max-outstanding` shows its queue in the figure;
and a query that never got a stream within `-t` is an error, not a timeout, because the target
never saw it. The run says how many, and how many were cut short by the end of the run.


### Options worth knowing

| Option | What it does |
|---|---|
| `-c N` | Clients. Kernel UDP: UDP sockets / source ports (not threads); default 4 per usable physical core (16 cores: 6.7 M q/s at 1 per core, 8.4 M at 4, 7.6 M at 16). TCP / DoT: persistent connections; default one per core. Minimum 8. Unused with `--xdp`. |
| `-T N` | Worker threads. Default: one per usable physical core, never more than `-c`. A warning is printed if it exceeds the cores. |
| `--no-irq-steering` | Leave the NIC's queue interrupts, its transmit-queue map and the choice of source ports alone. By default a closed-loop kernel-UDP run, for its duration, moves the queue interrupts to the SMT siblings of its worker cores, maps each worker core to the transmit queue on its own core (XPS), and binds each client to a source port whose replies arrive on that same core's queue; the first two are put back at the end, also on a signal or a panic, not after SIGKILL (root only; nothing is done without SMT, in open loop, over TCP/DoT or with `--xdp`). The sibling threads may be outside the `taskset` mask dnsmark runs in: they are the other half of the cores it already occupies. Staying strictly inside the mask was measured: 3.42 M q/s with nothing moved, 2.45 M with 8 worker cores + 8 interrupt cores, 4.39 M on the siblings (before the other three changes). `irqbalance` can undo the placement during the run. |
| `--nic-queues N\|auto` | Closed-loop kernel UDP: give the NIC N queues for the run (`auto`: one per worker core) and set the previous count back at the end, with the RSS table if it had to be replaced. The link restarts each time, for about a second, and the driver hands its interrupts out again: not for a NIC that carries anything else. |
| `--no-gso` | Kernel UDP: one datagram per send, strictly in corpus order. By default runs of equal-length queries are handed to the kernel as one segmented send (UDP GSO): the same datagrams on the wire, crossing the socket, IP, queueing and driver layers once per run instead of once per query (4.5 -> 5.7 M q/s at 64 clients on its own). To make such runs exist the corpus is grouped by length inside blocks of 4096 queries: every query is still sent once per pass, within 4096 positions of its place in the file. Falls back by itself where the kernel or the device refuses. |
| `--max-outstanding N` | In-flight window **per client** (with `--xdp`: one global window). Default on kernel UDP, TCP and DoT, fixed run and `--ramp` alike: 100, fewer past 32 clients so that the total in flight stays at 3,200 (64 clients: 50, 128: 25). 0 = open loop on UDP; on TCP / DoT it means 1024 per connection. An explicit value is used as given, up to 65,535. To mimic `dnsperf -q N`, use `N / clients`. |
| `-Q N` | Total rate cap, honoured in closed loop **and** in open loop, shared exactly between the clients (`-Q 50 -c 64` offers 50, not 64). Not with `--ramp`. |
| `--edns [BUFSIZE]` | Every query carries an EDNS(0) OPT RR advertising BUFSIZE (default 1232, RFC 9715 §4), DO bit clear, on every transport including the AF_XDP firehose. Off by default, and without it no query carries an OPT at all, so figures measured before 1.0.5 stay comparable. It matters because real resolver traffic is overwhelmingly EDNS and a server's answer path is not the same code with and without it: a cache that stores one canonical answer has to add or remove that OPT depending on what the client sent, and that half of the path cannot be reached by a query that carries none. A bufsize under 512 is refused rather than silently raised (RFC 6891 §6.2.3). |
| `--random` | A never-repeated name for every query (`<32 hex>.<--random-domain>`), rewritten in place in the pre-built packet: every query is a cache miss on the target. |
| `--verify-unique` | Verification mode: hashes every query name actually sent and prints `Distinct names sent` next to `Queries sent`. Kernel UDP only; costs 8 bytes per query, not for throughput figures. |
| `-S N` | Interval statistics (sent / completed q/s) on stderr every N seconds, as `dnsperf -S`. Off by default. |
| `--no-xdp` | Forces kernel UDP even if `--xdp` is present, so one command line can be run both ways. |
| `-p N` | Target port. Default 53, or 853 with `--protocol dot` and `--protocol doq`. |
| `-t MS` | Reply timeout (default 3000). A query unanswered by then is lost, never a latency sample. |
| `-q` / `-v` | Final result only (no dashboard, no banners) / debug log on stderr. |
| `--no-tui` | No live dashboard (it is never shown for a ramp, whose step table is the live display). |
| `--json` / `--csv FILE` | The result as one JSON document on stdout (informational lines go to stderr) / as a CSV file. |
| `--protocol udp\|tcp\|dot\|doq` | UDP (kernel socket, or AF_XDP with `--xdp`), TCP, DNS over TLS, DNS over QUIC. One transport per run: they are not comparable with each other on the same figure. |
| `--random-domain D` / `--random-type a\|aaaa` | Base domain and record type of `--random` names. |
| `--nic-stats` | Per-NIC breakdown in multi-NIC mode. |
| `--wire-latency` | A mode of its own: serial probe timed by the kernel at the driver (`SO_TIMESTAMPING`), which leaves the generator's own overhead out. Kernel UDP, one target, text report; `-Q` is the probe rate (default 5000). |

### Kernel UDP: what it does, and what it changes on the host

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

## AF_XDP zero-copy — 10G line-rate generation

With `--xdp`, dnsmark builds DNS query frames straight into the NIC's UMEM and transmits
them zero-copy (no kernel, no per-packet syscall). One independent worker runs per NIC-local
physical core; each owns its own queue, UMEM and rings — no shared per-packet state. On a
10 GbE NIC this **saturates the link** and scales per core, well beyond a kernel-socket
generator (see the [benchmarking guide](docs/benchmarking.md)).

> **`--xdp` is opt-in.** The default transport is the UDP kernel socket (a standard kernel
> UDP client). Use `--xdp` only against a server that is *itself* AF_XDP (symmetric
> measurement) or for raw saturation throughput — never an XDP generator against a kernel
> server. For latency comparisons against unbound/BIND, use the default UDP path.

```bash
# grant capabilities once (or run as root)
sudo setcap cap_net_raw,cap_net_admin,cap_bpf+eip $(which dnsmark)

# zero-copy flood, all NIC-local cores
# --xdp defaults to firehose (--max-outstanding 0) and auto-confines to the NIC's NUMA
# node — no numactl, no DNSMARK_SPORT_SPREAD, no ethtool tuning needed.
dnsmark -s 10.0.0.2 -d queries.txt --xdp
```

**Requirements to reach line rate (all matter):**

1. **Physical NIC only.** XDP binds a physical interface + queue. It **cannot** bind a
   virtual interface (bond, bridge/`vmbr*`, `veth`, `macvlan`) — dnsmark detects these and
   retries the physical parent, or stops with an error (no fallback to the kernel path).
2. **Disable flow control on the sender NIC.** Otherwise 802.3x PAUSE frames from the
   receiver throttle TX to a hard cap that vanishes once flow control is off:
   ```bash
   ethtool -A <nic> rx off tx off
   ```
3. **The server's MAC must be ARP-resolvable.** dnsmark sends a packet to trigger ARP and
   waits up to 2 s; if the MAC still cannot be resolved the run stops with an error (it does
   not fall back to the kernel path behind `--xdp`). Pin it if needed:
   ```bash
   ip neigh replace 10.0.0.2 lladdr <server-mac> dev <nic> nud permanent
   ```

**CPU governor.** Every run — kernel-UDP and `--xdp` alike — pins every CPU to the
`performance` governor for the duration and restores the previous governor on exit, including
Ctrl-C (best-effort: it silently does nothing if it can't write `/sys`, e.g. unprivileged or no
`cpufreq`). DVFS ramp-up is the #1 benchmark confounder — the same binary can swing several
Mqps between `powersave`/`schedutil` and `performance`, on any transport, which is why this
isn't XDP-only. After a hard kill or a crash (the binary is built with `panic = "abort"`) the
restore cannot run — if a crashed run left cores pinned, reset them:
`echo schedutil | sudo tee /sys/devices/system/cpu/cpu*/cpufreq/scaling_governor`.

### Native multi-NIC — saturate 2×10G from one process

Repeat `-s`, one target per physical port (each on its own subnet routed via its own NIC). A
single dnsmark instance drives one AF_XDP stack per card; each stack pins to **its own NIC's
NUMA node**, so two cards on separate PCIe buses / sockets scale independently:

```bash
# one instance, two cards (X710 on node 1 + X520 on node 0) — no numactl, no per-NIC tuning
dnsmark -s 10.71.10.1 -s 10.51.10.1 -d queries.txt --xdp --nic-stats
```

Each target must route via a distinct NIC (dnsmark refuses two targets on the same
interface). Link **bonding** is unsupported — a bond is a virtual interface, and XDP binds a
physical NIC + queue, so use the per-port targets above.

### Tagged VLAN

A target reached through a VLAN sub-interface (`eth0.100`) needs no setting: AF_XDP zero-copy
cannot bind a sub-interface, so dnsmark binds the **physical parent**, reads the 802.1Q id from
the sub-interface and puts the tag on every frame. `DNSMARK_VLAN=<vid>` overrides the id
(`0` = untagged). Replies are accepted tagged or untagged, i.e. with the NIC's
`rx-vlan-offload` on or off.

Measured on an X710 (VLAN 100, 100,000 q/s for 3 s, kernel-mode target): 300,499 of 300,506
queries completed with rx-vlan-offload on, 300,882 of 300,888 with it off. At line rate
against an AF_XDP target (Runbound behind VLAN 100): 10.83 M q/s on the wire (a tagged query
is 4 bytes longer; 11.22 M untagged), 9.81 M q/s answered and completed in both cases.

### Spreading load across the server's cores

dnsmark fans load across the server's RX queues through **source-port diversity**: on the
default path each `-c` client is a socket with its own source port; with `--xdp` each worker
*cycles* its UDP source port over a wide range (`10000 + (counter mod 2048)`, with a
per-worker phase offset), producing thousands of distinct flows across the server's RSS. For
this to reach all queues, the **server's NIC must hash UDP on L4 ports** (most default to IPs
only, pinning the whole flood to one queue → one core):

```bash
# on the SERVER under test
ethtool -N <nic> rx-flow-hash udp4 sdfn   # hash src/dst IP + src/dst port
ethtool -A <nic> rx off tx off            # no PAUSE-frame throttling
```

For a single-flow / single-core test, run a single client (`-c 1`).

> 📖 **Full 10G benchmarking methodology** — NIC tuning checklist, how to read NIC counters
> correctly (AF_XDP ZC TX bypasses standard `tx_packets`), CPU-bound vs. fill-ring diagnosis,
> and gotchas: **[docs/benchmarking.md](docs/benchmarking.md)**

---

## Ramp mode — Dichotomic Saturation Discovery

```bash
# auto-DSD (default when neither -Q nor -l is given, nor --random, --compare or --wire-latency)
dnsmark -s 192.0.2.1

# explicit ramp with a custom corpus
dnsmark -s 192.0.2.1 -d top-10000-domains.txt --xdp --ramp
```

`--ramp` doesn't just climb and stop — it runs a two-phase **Dichotomic Saturation Discovery
(DSD)** to pinpoint the *exact* saturation knee, which a plain doubling ramp cannot:

1. **Logarithmic discovery** — start at 100k QPS and double every step until the median (p50)
   round-trip latency breaks the SLO (auto-computed as `max(3 × floor, floor + 1 ms)`, floor
   = the minimum p50 observed at low load). This brackets the maximum in `log₂` steps.
2. **Dichotomic convergence** — binary-search inside that bracket (test the midpoint, move the
   edge toward it, repeat) until within 5 %, converging on the real knee instead of falling
   back to a power of two.

The **median (p50)** is the saturation signal, not p95/p99: a small fraction of forwarded
cache-misses produces large tail outliers that belong to the *workload*, not to server
saturation, and would trip a tail-based test prematurely. Each step measures its own window
(the histogram is reset per step).

**Reading the live per-step output.** Each 5 s step prints a line tagged with its DSD phase
and progress, e.g. `Ramp step [bisecting 3/14, bracket [2400000;3200000]]: offered ... | served
...`. During bisection the *offered* target legitimately jumps both above and below the
previous one every step (it's probing the bracket midpoint, not climbing) — that's normal
convergence, not a stall. The whole DSD is hard-capped at `(20 doublings + 14 bisection
steps) × 5 s ≈ 170 s` worst case; real runs are almost always much shorter, since the
logarithmic phase typically saturates within a handful of doublings.

At convergence it prints the idle-latency floor, the NIC-verified Capacity, the Within-SLO
rate, and the DSD knee bracket:

```
  Idle latency:  <floor> ms   (floor — minimum p50 observed)
  Capacity:      <max>        (NIC-verified — max replies/s on the wire)
  Within SLO:    <rate>       (p50 stays under the SLO at this rate)
Knee bracket (DSD bisection): [<low> ; <high>] q/s  (±%)
```

**What "Capacity" means depends on the datapath — read the label.** The `--xdp` ramp is an
**open-loop firehose with a lossless zero-copy RX**, so its Capacity genuinely *is* the max
replies/s on the wire (labelled *NIC-verified*). The kernel-UDP ramp is a **gated closed
loop** (dnsperf-comparable, latency-honest) with the same in-flight window as a fixed run: it
cannot offer more than `in flight / round-trip time`, and past a few million queries per second
the generator's own kernel path is the limit. So the kernel-UDP DSD figure is the **closed-loop
knee, not the server's raw max**, and is labelled accordingly, with a pointer to the open-loop
command for the raw ceiling. (Until 1.0.1 the ramp window was 32 per client, 512 in flight by
default: it reported 2.1 M q/s for a target the same binary measures at 6.8 M with 64 clients.)

```
  Capacity:      <knee>  (closed-loop knee — kernel-recv bound, NOT the server's raw max)
  -> for the raw ceiling, run open-loop:  dnsmark -s <ip> -Q 0 --max-outstanding 0
     (reports "Server throughput (NIC rx)" = server_rx_qps, the authoritative reply rate)
```

See **[WHITEPAPER.md §5b](docs/WHITEPAPER.md)** for the full algorithm.

---

## Measurement accuracy & transport

dnsmark sends over a **UDP kernel socket by default** — the same datapath as a standard kernel
UDP client — so latency is directly comparable to dnsperf. `--xdp` is **opt-in** and changes
the datapath: use it only when the server under test is itself AF_XDP (a symmetric
**XDP-vs-XDP** measurement) or for raw saturation. **Never compare an XDP generator against a
kernel server.** The rule is simple: *the generator's datapath must match the server's.*

A closed-loop generator's reported RTT is **`server processing + network + the tool's own
client-side overhead`** — only the first term belongs to the server, and the third differs
between any two generators. So **absolute** latency is a property of the *(server, generator,
rig)* triple, not of the server alone: validate the server's term against the **wire** (a
`tcpdump` capture, paired by DNS transaction id) and compare servers with **one fixed
generator on one rig**. dnsmark's client path is deliberately light (batched `recvmmsg`, a
tight send/poll loop), so its figure sits close to the wire — but the **wire**, not any tool,
is the reference.

See **[docs/benchmarking.md §7](docs/benchmarking.md)** for the full three-term decomposition
and the exact commands to reproduce it.

> **Clients and threads (`-c`, `-T`).** As in dnsperf, `-c` counts **clients** — UDP sockets,
> i.e. source ports and flows — not threads. Clients are dealt over the worker threads: one
> thread per usable physical core by default (HT excluded), never more than `-c`, capped by
> `-T`. So `-c 64` on 16 cores is 16 threads driving 4 sockets each, and raising `-c` no longer
> oversubscribes the CPU. `-c auto` (the default) is four clients per usable physical core on kernel UDP, one on TCP / DoT, with
> a floor of 8. `--max-outstanding` is **per client**.
>
> **CPU affinity.** The mask the process starts with (`taskset`, a cpuset cgroup, a container)
> is respected: workers are pinned one per physical core *inside* it, NIC-local NUMA node
> first, and the automatic NIC-node confinement only ever narrows it. `taskset -c 48-63
> dnsmark …` stays on 48-63.

---

## Output

Every run produces the same underlying metrics through four sinks: a live **TUI**, **JSON**
(`--json`), **CSV** (`--csv`), and plain text. **JSON is the complete, stable interface** and
the recommended one for automation — the TUI and CSV are focused live/tabular views that
surface the headline counters and percentiles. A real `--xdp` firehose run against a warmed
resolver on a single 10 GbE X710 (latency reads `0.000 ms` — an open-loop firehose does not
sample RTT; use a fixed-load or `--ramp` run for latency):

```
DNS Performance Testing Tool — dnsmark 1.0.2
[DISCLAIMER: authorized testing only]

Parameters:

  Server:       192.0.2.1:53
  Protocol:     UDP
  Clients:      20
  QPS cap:      13000000
  Duration:     12 s
  Timeout:      3000 ms
  Mode:         fixed
  Source:       file (corpus-100k.txt)

Statistics:

  Queries sent:         145251413
  Queries completed:    118209415   (81.38%)
  Queries lost:         27041998    (18.62%)

  Response codes:
    NOERROR:            118190692   (99.98%)
    NXDOMAIN:           13055       (0.01%)
    SERVFAIL:           5668        (0.00%)
    REFUSED:            0           (0.00%)

  Send throughput (egress):  12099464 qps  ← match this to rx_packets on receiver NIC
  Wire egress (NIC PHY):     12098517 qps  (confirmed transmitted)
  Round-trip completed:      9846874 qps  (81.4% of egress, userspace)
  Server throughput (NIC rx):  9850308 qps  (authoritative — replies on the wire)
  Line rate:                 100% of 10 Gb/s wire  (103 B replies, ceiling 9.85 M/s)
    → WIRE-BOUND: the Ethernet link is saturated — this IS the max for this
      reply size on this link. Use faster/more NICs (25/40/100G) to push higher.

  Latency:
    min:       0.000 ms
    avg:       0.000 ms
    p50:       0.000 ms
    p95:       0.000 ms
    p99:       0.000 ms
    p999:      0.000 ms
    max:       0.000 ms

  Run time: 12.005 s
```

---

## Documentation

- **[Whitepaper](docs/WHITEPAPER.md)** — architecture, the worker loop, how latency is measured, and the generator effect (§7a).
- **[Benchmarking methodology](docs/benchmarking.md)** — throughput at NIC counters + the wire-validated latency decomposition; the 2026-07-03 four-server reference result.
- **[Cross-validation vs dnsperf](docs/cross-validation-dnsperf.md)** — dnsmark vs dnsperf across BIND9, Unbound, Runbound.
- **[dnsmark vs kxdpgun](docs/dnsmark-vs-kxdpgun.md)** — the two open-loop AF_XDP generators, measured at the receiver NIC.
- **[unbound vs BIND9 methodology](docs/server-comparison-methodology.md)** — the closed-loop DSD / latency comparison method.
- **[Empirical validation](docs/empirical-validation.md)** — how dnsmark's figures are cross-validated.
- **[Engineering notes](docs/FINDINGS.md)** — datapath findings and known limitations.

---

## Support the project

[![GitHub Sponsors](https://img.shields.io/github/sponsors/redlemonbe?style=flat&logo=github&label=Sponsor%20on%20GitHub)](https://github.com/sponsors/redlemonbe)

**Bitcoin** — `3FP8hkkiu4kwCD1PDFgAv2oq1ZTyXwy3yy`
**Ethereum** — `0xB5eEAf89edA4204Aa9305B068b37A93439cBb680`

---

## License

MIT, see [LICENSE](LICENSE). The in-kernel XDP program (`ebpf/dns_xdp_client.c`) is
GPL-2.0, as the kernel requires.

---

## Part of RunASM

dnsmark is part of **[RunASM](https://www.runasm.com)** — high-performance infrastructure in Rust, with benchmarks measured at the NIC hardware counters, not asserted.
