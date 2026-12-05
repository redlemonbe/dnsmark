# Using dnsmark

Transports, options, the ramp, and what a run prints. Back to the [README](../README.md).

## TCP and DoT

`-c` is the number of **persistent connections**; each carries up to `--max-outstanding`
queries at a time (RFC 7766 pipelining), replies matched by DNS id. A connection starts with
one query and opens its window as replies come back. If the target closes a connection with
queries in flight, they are counted as errors and the client adapts to what the target
delivers per connection; a target that limits the connections of one client (Runbound: 20)
shows up as errors and a warning - lower `-c`.

Same target (Runbound), 16 connections, 5 s, median of 3: dnsmark 119,302 q/s, dnsperf
115,046 q/s - both bound by the target. DoT, 8 connections: 61,216 q/s for both.

## DoQ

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

## Options worth knowing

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
| `--verify` | With `--random --xdp`: checks every reply against the names this run sent and counts replies that match no query of the run, and names answered more than once. Off by default: it costs one decode per reply, not for throughput figures. |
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

See **[WHITEPAPER.md §5b](WHITEPAPER.md)** for the full algorithm.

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
