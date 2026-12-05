# dnsmark: design and measurement method of a line-rate DNS load generator

*Technical report. Describes dnsmark 1.0.5 and the `--verify` option added after it
(repository state of 2026-12-05). Every mechanism is referenced to the source file that
implements it; every figure is referenced to the document in which it was recorded.
Appendix A lists the provenance of each figure.*

---

## Abstract

The throughput a DNS benchmark reports depends on the load generator as much as on the
server under test. dnsmark is a DNS load generator built to make that dependence visible
and bounded. It offers a closed-loop kernel-UDP path comparable to dnsperf, an open-loop
path, stream transports (TCP, DNS over TLS, DNS over QUIC), and an optional AF_XDP
zero-copy path that reaches the line rate of a 10 GbE link. Throughput is read from the
return NIC's interface counters rather than from the generator's own receive loop. Latency is recorded
only for replies that came back, losses are counted separately, and a capacity search
(Dichotomic Saturation Discovery) narrows the range of tested rates to within 5 % (§5b). In the
archived measurements, the kernel-UDP path reached 8.40 M queries/s against 2.03 M for
dnsperf 2.14 on the same host, and the AF_XDP path saturated a 10 GbE link at about
about 9.85 M replies/s for 103-byte replies. The same server measured under four generators gave
four different results (BIND9: 0.71 to 1.89 M q/s), which is the effect this design is
meant to expose.

---

## 1. Problem statement

A load generator is part of the system it measures. Three of its properties change the
reported result:

1. **Load discipline.** A closed-loop generator waits for replies before sending more; an
   open-loop generator sends at a fixed rate whatever comes back. A server that sheds
   load gracefully under one can collapse under the other (§6.1).
2. **Its own cost.** A reported round-trip time is the sum of server processing, network
   transit and the generator's own client-side overhead (§4.1). Only the first term
   belongs to the server.
3. **Its own receive capacity.** A generator that cannot drain replies fast enough reports
   a lower served rate than the server delivered.

dnsmark addresses these by (a) reading throughput at the NIC, (b) keeping latency and loss
accounting separate and explicit, (c) labelling every capacity figure with the datapath that
produced it, and (d) providing a datapath (AF_XDP) whose ceiling is the link, not the host.
It does not remove the generator effect; it makes it measurable.

---

## 2. Terminology

| Term | Meaning in this document |
|---|---|
| Client | One kernel UDP socket (one source port, one flow), or one TCP / TLS / QUIC connection. Set with `-c`. |
| Worker | One OS thread that drives one or more clients (kernel UDP), or one AF_XDP socket on one NIC queue. TCP, DoT and DoQ clients are async tasks, not workers. |
| Closed loop | At most `--max-outstanding` queries unanswered at a time; a new query is sent only when a slot is free. |
| Open loop (firehose) | `--max-outstanding 0` on UDP: queries are sent at the target rate regardless of replies. |
| Served rate | Replies per second, measured as described in §4.3. |
| `server_rx_qps` | Replies per second counted by the interface counters of the generator's return NIC (§4.3). |
| Line rate | Maximum packets per second a link can carry for a given frame size (§4.4). |

---

## 3. Architecture

### 3.1 Worker placement

On kernel UDP, the number of worker threads is `-T` if given (a warning is printed when it
exceeds the usable cores), otherwise the number of usable physical cores, and never more than
`-c`. Clients are distributed round-robin over the workers (`src/transport/udp.rs:782-790`,
`src/engine/mod.rs:419-428`).
"Usable" means: inside the CPU affinity mask the process was started with (`taskset`,
cpuset), one logical CPU per physical core, cores of the NIC's NUMA node first
(`src/transport/mod.rs:31-41`). Kernel-UDP workers are pinned to their core. TCP, DoT and
DoQ connections are tasks of an async runtime whose thread count is `-T`, or the number of
logical CPUs; they are not pinned (`src/main.rs:564-565`, `src/engine/mod.rs:375-377`).

On the AF_XDP path, the number of workers is min(NIC queues, share of NIC-local physical
cores), the share being the core pool divided by the number of NICs driven on the same NUMA
node (`src/transport/xdp/receiver.rs:818-846`). Workers are placed on physical cores, one
logical CPU per core. Two fallbacks exist: if the affinity mask contains no core of the NIC's
node, workers run on the mask's other cores and a note is printed (`receiver.rs:572-583`);
if no physical core is available at all, workers are pinned to logical CPUs 0, 1, 2, …,
which may be SMT siblings (`receiver.rs:814-825`).

All workers use the default `SCHED_OTHER` policy; dnsmark sets no real-time priority.

### 3.2 Kernel UDP, closed loop (default)

Each client is a `connect`ed UDP socket, so it receives only replies to its own queries.
Each client owns a 65,536-slot in-flight table indexed by the 16-bit DNS id and an
outstanding counter; ids are sequential per socket. No state is shared between workers per
packet and no atomic read-modify-write is done per packet; statistics are folded into the
shared collector every 10 ms (`src/transport/udp.rs:461-475`, `527-572`, `752`).

One worker thread runs `closed_loop_unified` (`udp.rs:544`) over its clients:

- **Send.** Each client has a send interval of `clients / Q` seconds
  (`src/transport/mod.rs:49-52`). On each pass, every query that is due and allowed by the
  client's outstanding window is sent, at most 64 per call (`TX_BATCH`, `udp.rs:79`), in one
  `sendmmsg` call that uses UDP segmentation offload when the kernel and the NIC accept it.
  All queries of one call share a single timestamp taken just before the call
  (`udp.rs:650-674`). If the schedule falls more than 2 ms behind, it is reset to the
  current time instead of being caught up (`udp.rs:661-664`).
- **Receive.** `recvmmsg` drains up to 256 replies per call (`udp.rs:586`, `711-712`), with
  one clock read per batch (`udp.rs:716`). A reply is matched by its id in the client's
  table; its round-trip time is recorded unless it arrived after the timeout, in which case
  it counts as completed without a latency sample (`udp.rs:727-735`).
- **Idle.** A rate-limited run spins; an unlimited run waits in `poll` with a 1 ms timeout
  (`udp.rs:755-769`).
- **Expiry.** Every 10 ms, entries older than the timeout (default 3 s) are counted as
  timeouts and the thread's statistics are folded into the shared collector
  (`udp.rs:16`, `738-750`).

Socket buffers are requested at 8 MiB; when `net.core.rmem_max` clamps them, a warning is
printed (`udp.rs:823-848`).

The default window is 100 queries per client, reduced beyond 32 clients so that the total
in flight stays at 3,200 (`src/main.rs:231-252`). The window is per client: dnsperf's `-q`
is a total, so `dnsperf -q N` corresponds to `--max-outstanding N/clients`.

**Host placement.** A closed-loop kernel-UDP run, when it runs as root, changes four things
for its duration and restores them at the end, including on SIGINT, SIGTERM, SIGHUP, SIGQUIT
and on a panic, but not after SIGKILL (`src/engine/mod.rs:207-220`, `src/irq.rs`):

1. The NIC's queue interrupts are moved to the SMT siblings of the worker cores, so the
   receive softirq of a worker's queue runs on the same physical core
   (`irq.rs:122-152`, `277-331`). Nothing is moved on a host without SMT.
2. Each worker core is mapped to the transmit queue whose interrupt is on its sibling
   (`xps_cpus`, `irq.rs:206-250`). Skipped when the NIC has transmit-only interrupt vectors
   (`irq.rs:304-308`).
3. Each client socket is bound to a source port whose reply hashes, through the NIC's RSS
   key and indirection table, to its worker's queue. The key and table are read with
   `ETHTOOL_GRSSH` and `ETHTOOL_GRXFH`; nothing is written (`src/rss.rs:26-27`, `93-125`).
   Skipped for IPv6 targets, when the driver does not expose its key, does not hash UDP on
   ports, uses a hash function other than Toeplitz, a symmetric hash or a table whose size is
   not a power of two, and whenever step 1 is inactive (`src/engine/mod.rs:454-463`, `rss.rs:119-121`).
4. The CPU frequency governor is set to `performance`. Unlike steps 1-3, this applies to
   every run on every path except `--wire-latency` (`src/governor.rs`, `src/main.rs:506-549`).

For segmentation offload to apply, queries are grouped by length within blocks of 4,096,
so a query is sent within 4,096 positions of its place in the corpus (`src/query/wire.rs:27`,
`51-53`); `--no-gso` keeps strict corpus order. With `--random`, names have a fixed length
and no grouping is needed. The first refusal of segmentation switches that thread to plain
`sendmmsg` for the rest of the run (`udp.rs:152-157`).

`--nic-queues N|auto` additionally sets the NIC's queue count for the run (`auto`: one per
worker core) and restores it, with the RSS table if it had to be replaced. The link
restarts at each change (`irq.rs:416-512`). It is refused with `--compare`
(`src/main.rs:372-373`).

### 3.3 Kernel UDP, open loop

With `--max-outstanding 0`, each worker runs a transmit thread and a receive thread
(`throughput_udp_tx`, `throughput_udp_rx`, `udp.rs:169`, `300`, `887-906`). The transmit
thread sends batches of 64 through `sendmmsg` and segmentation offload; a schedule lag is
reset rather than caught up (`udp.rs:277-281`). The receive thread waits in `poll` with a
200 ms timeout and drains 256 replies per `recvmmsg` (`udp.rs:309`, `369-408`).

In a fixed open-loop run, replies are counted by response code and are not matched to
queries; no latency is recorded (`udp.rs:242`, `422-433`). In an open-loop `--ramp`, each
sent id is written into a shared 65,536-slot table only if its slot is free, and a reply
gives a latency sample if it returns within 200 ms (`udp.rs:41-55`, `338-339`, `432`). Host
placement steps 1-3 of §3.2 do not apply to this path, and its receive thread is not pinned
(`src/engine/mod.rs:376-402`, `udp.rs:906-910`).

The kernel may accept many more datagrams than the link carries in open loop and drop the
excess in its transmit queue. Such a run therefore reports the NIC's physical transmit
counter next to what the kernel accepted (`src/engine/mod.rs:799-814`).

### 3.4 Stream transports

**TCP and DoT.** Each client is a persistent connection, one async task, carrying up to
`--max-outstanding` pipelined queries matched by DNS id (RFC 7766). A window of 0 means
1,024 per connection (`src/transport/stream.rs:22`, `56-58`, `279`).

**DoQ (RFC 9250).** Each client is one QUIC connection on its own UDP socket. Each query
uses one bidirectional stream: the client writes the 2-byte length prefix and the message,
closes its side and reads the reply on the same stream, so the DNS id is 0 as the RFC
requires. `--max-outstanding` is the number of concurrent streams per connection. The
latency of a query runs from just before the stream is opened to the last byte of the
reply, so a server's stream limit appears in the measured latency. A query that obtained
no stream before the timeout is counted as an error, not a timeout. The QUIC stack is
`quinn` over `rustls` (`src/transport/doq.rs`, `Cargo.toml:39`).

`--edns` adds an OPT record to the queries of every transport (`src/dns/mod.rs:23-43`).

### 3.5 AF_XDP (`--xdp`)

**Receive filter.** An XDP program redirects every UDP frame with source port 53 to the
AF_XDP socket of its queue through the `XSKS` map. It accepts IPv4 without options, IPv6,
and one 802.1Q tag; it does not check the source address, so any port-53 reply reaching
that NIC is counted. The map has 64 entries (`ebpf/dns_xdp_client.c:13-74`). Consequently,
`--xdp` with a target port other than 53 is refused (`src/main.rs:325-326`).

**Send.** Frames are written from a pre-built template into a UMEM of 32 MiB per worker,
backed by 2 MiB huge pages when available and bound to the NIC's NUMA node
(`src/transport/xdp/umem.rs:17-18`, `271-290`; `receiver.rs:904-908`). After each
submitted batch of up to 64 frames, the worker issues one `sendto` to kick the driver
(`receiver.rs:212`, `405-412`). `XDP_USE_NEED_WAKEUP` is set at bind and its flag is checked on the
fill ring only; the transmit side is always kicked (`socket.rs:65-66`, `receiver.rs:524-528`).

**Flows.** Each worker cycles its source port over 10000 + (counter mod 2039), with a
starting offset of 257 × worker index; 2039 is prime, so an (id, port) pair repeats only
after id-span × 2039 queries (`receiver.rs:267-272`). All workers share the range
10000-12038, so a run presents up to 2,039 source ports per source address to the server's
RSS. A fixed port per worker gave only as many flows as workers and was abandoned.

**Ids and matching.** Worker *w* of *N* allocates ids from its own range starting at
*w* × 65536/*N* (`receiver.rs:242-244`, `389`).
- In closed loop, one shared table of 65,536 atomic slots matches a reply arriving on any
  queue to its send time; worker 0 alone runs the 10 ms expiry and the end-of-run drain
  (`receiver.rs:57-66`, `509-511`, `536-562`). Ids wrap every 65536/*N* queries per worker;
  an id reused while its query is still pending evicts it as a timeout. A note is printed
  at start-up when `--max-outstanding` exceeds 65536/*N* (`receiver.rs:432-440`, `847-853`).
- In firehose (the `--xdp` default), replies are counted by response code and not matched.
- In a firehose `--ramp`, 1 id in 64 is sampled for latency, keyed on (id, source port). A
  slot older than 200 ms may be overwritten by a new sample; a reply whose slot was not
  reused is recorded whatever its age (`receiver.rs:52-55`, `84-104`, `238`).
- `--verify`, with `--random`, decodes each reply and checks the run nonce and per-query
  counter written into every query name. It reports replies that belong to no query of the
  run and names answered more than once (`src/verify.rs`, `src/query/wire.rs:60-68`). It is
  the only reply-identity check available in firehose. It costs one decode per reply and is
  off by default.

**RSS.** The NIC's indirection table is set for the run and restored at exit, including from
the panic hook (`src/transport/xdp/loader.rs:17-77`). In closed loop, all replies are sent
to one queue (`equal 1`) so that queue is drained continuously; in firehose, they are spread
over the queues of the workers actually started (`receiver.rs:855-873`, `955-976`).

**Robustness.** Any XDP program already attached to the interface is detached through
netlink before attach, with a warning (`loader.rs:81-152`, `203-210`). Zero-copy falls back
to copy mode and native XDP to generic mode, each with a warning (`receiver.rs:892-897`,
`loader.rs:212-226`). An attach failure ends the run with an error; there is no fallback to
the kernel path (`src/engine/mod.rs:335-352`). After an AF_XDP run, dnsmark waits up to
1.5 s until the target answers over kernel UDP again, so that a chained command starts on a
working link (`src/engine/mod.rs:913-929`).

**Interfaces.** A virtual interface is retried on its physical parent, and the run fails only
if there is none (`receiver.rs:667-690`). A VLAN sub-interface is bound through its parent,
with the 802.1Q tag read from the sub-interface (`DNSMARK_VLAN` overrides it) and written
into the frame template (`src/transport/xdp/frame.rs:28-45`, `111-116`). IPv6 targets are
supported: the frame template carries an IPv6 header and the UDP checksum is computed per
frame (`frame.rs:105-125`).

---

## 4. Measurement model

### 4.1 Latency

Round-trip times are recorded in an HDR histogram with a range of 1 µs to 60 s and three
significant digits (`src/stats/mod.rs:79-83`); min, mean, p50, p95, p99, p999 and max are read
from it. Only replies are recorded. A query without a reply is a loss, never a latency sample.

A reported round-trip time is

    RTT_reported = T_server + T_network + T_generator

where `T_generator` covers the generator's send and receive path, including the batching
described in §3.2 (queries of one batch share a send timestamp). Two consequences:
absolute latency is a property of the (server, generator, host) triple; and servers can be
ranked only with the same generator on the same host. The server's own term can be
isolated only by a packet capture on the server (`docs/benchmarking.md` §7).

`--wire-latency` reduces `T_generator`: it sends one query at a time and takes kernel
`SO_TIMESTAMPING` transmit and receive stamps, so the generator's user-space and socket
overhead is excluded. It reports `T_server + T_network`. Hardware stamps are used when they
are present for both directions; dnsmark does not enable hardware timestamping on the NIC
itself, so this requires it to be enabled beforehand. Otherwise driver-level software stamps
are used, and the output states which (`src/transport/wire_latency.rs:156-161`). On the X710
(i40e), hardware stamps exist only for PTP; no run with hardware stamps is recorded.

### 4.2 Loss accounting

`queries_lost` is computed as sent − completed, saturating at zero
(`src/stats/mod.rs:294`). Timeouts are counted separately and are a subset of losses. In a
kernel-UDP closed loop and on the stream transports, queries in flight when the measurement
window opens are carried into it as sent, so sent = completed + lost holds across the
warm-up to within one 10 ms statistics fold. Open-loop runs, including the AF_XDP firehose,
start the window from zero (`stats/mod.rs:106-126`, `src/engine/mod.rs:787-793`).

Outstanding depth (mean and maximum in flight) is sampled only on the AF_XDP closed loop;
elsewhere it reads 0 (`receiver.rs:441-442`).

### 4.3 Throughput counters

A run reports up to four rates:

| Line | Source |
|---|---|
| Send throughput (egress) | Queries handed to the kernel or submitted to the AF_XDP TX ring, per second. |
| Wire egress (NIC PHY) | The NIC's physical transmit counter (`tx_pkts_nic`, `port.tx_unicast` or `tx_unicast`, through ethtool). Printed for AF_XDP and open-loop kernel UDP (`src/engine/mod.rs:27-47`, `799-814`). On a single NIC that exposes none of these counters it reads 0 and triggers the warning below; see §8. |
| Round-trip completed | Replies drained by dnsmark, per second. In closed loop, a lower bound on the served rate. In the AF_XDP firehose, every port-53 frame reaching the NIC is counted, so it can exceed what the server sent to this run (§3.5). |
| Server throughput (NIC rx) | `server_rx_qps`, defined below. |

`server_rx_qps` is read from the netdev statistics (`/sys/class/net/<if>/statistics`) of the
generator's return NIC as

    rx_packets + rx_missed_errors + rx_fifo_errors + rx_over_errors

(`src/engine/mod.rs:61-69`). The three error counters add replies that reached the NIC but
were dropped before the host read them. On a point-to-point link carrying only the test
traffic, this equals the number of replies the server transmitted; that equality is assumed,
not checked by dnsmark. `server_rx_qps` is available for UDP to a non-loopback target, in a
build with the `xdp` feature (the default); it is not available for TCP, DoT or DoQ
(`engine/mod.rs:821-835`).

With AF_XDP, the "sent" count is the number of descriptors submitted to the TX ring, not
the number of completions (`receiver.rs:446-455`). If the physical transmit counter
is below 50 % of the reported send rate (and that rate exceeds 1,000 q/s), the report prints
a warning next to the figure (`src/output/text.rs:124-139`).

### 4.4 Line rate

For Ethernet, the maximum packet rate of a link is

    line_rate_pps = link_bits_per_s / ((avg_reply_bytes + 24) × 8)

where 24 bytes are the frame check sequence (4), preamble and start delimiter (8) and
inter-frame gap (12) (`src/output/mod.rs:35-37`). `avg_reply_bytes` is rx_bytes / rx_packets
on the return NIC over the run (`src/engine/mod.rs:85-99`). The report prints
`server_rx_qps / line_rate_pps` and classifies the run as *wire-bound* at 90 % or more,
otherwise *link-headroom* (`output/mod.rs:45`). When `server_rx_qps` is missing, the
user-space completed rate is used instead (`output/mod.rs:29`). The line is omitted in
`--ramp`, where the counters span several load levels.

Worked example: for 103-byte replies on 10 Gb/s, the ceiling is
10¹⁰ / (127 × 8) ≈ 9.84 M packets/s. (`docs/FINDINGS.md` rounds the same ceiling to
9.85 M/s.)

---

## 5. Rate control and warm-up

`-Q` caps the total rate and is shared between clients in floating point, so a cap below the
client count is still honoured (`src/transport/mod.rs:44-52`). On AF_XDP, each worker uses a
token bucket of at most 64 tokens over its share of the rate (`receiver.rs:350-358`). When a
fixed-rate run sends less than 97 % of `-Q`, the report and the JSON `notes` say so
(`src/output/mod.rs:59`).

A measurement window starts after a warm-up of 5 s (`DNSMARK_WARMUP`), skipped for `--ramp`
and when `-l` is not longer than the warm-up (`src/engine/mod.rs:744-765`).

---

## 5b. Capacity discovery: Dichotomic Saturation Discovery

`--ramp` (and any run given neither `-Q` nor `-l`, nor `--random`, `--compare` or
`--wire-latency`, `src/main.rs:441-443`) searches for the highest rate the target sustains.

**Procedure** (`src/engine/ramp.rs`, `src/engine/mod.rs:549-665`):

1. A 5 s prime at 100 k q/s warms the target; its results are discarded
   (`DNSMARK_RAMP_PRIME`, 0 disables it).
2. Each step is a 1 s warm-up at the step's rate followed by a 4 s measured window; the
   latency histogram is reset at the start of each window.
3. *Ranging.* Starting at 100 k q/s, the rate doubles after each sustained step, for at most
   20 steps (up to 100 k × 2¹⁹), until a step fails. If all 20 pass, there is no bracket. This brackets the capacity in [lo, hi].
4. *Bisection.* The midpoint of [lo, hi] is tested and replaces lo or hi, at most 14 times,
   until hi − lo ≤ max(lo / 20, 5,000) q/s (`ramp.rs:94`). The bracket is a range of
   *target* rates. On paths with the 80 % delivery criterion below, lo can exceed the rate
   actually served by up to 25 %; on AF_XDP the bracket can lie above anything served. The
   reported Capacity (served) is therefore the throughput answer, not the bracket.

**Step criterion.** A step is sustained when its p50 latency is non-zero and at most the SLO,
where SLO = max(3 × floor, floor + 1 ms) and floor is the lowest non-zero p50 observed so far
(`ramp.rs:16-17`, `54-57`, `118-124`). The median is used rather than a tail percentile
because a small share of slow replies (for example forwarded cache misses) belongs to the
workload, not to saturation. Outside AF_XDP, a step must in addition deliver at least 80 % of
its target rate (`ramp.rs:121`, `135`): a closed loop with a bounded window can hold p50 at the
floor while failing to offer the target, so latency alone would not detect its limit. An
AF_XDP firehose is judged on latency only.

**Output.** Each step prints its progress (`ranging, doubling d/20` or
`bisecting n/14, bracket [lo;hi]`), the offered and served rates, the number of latency
samples and p50, p95 and p99. The summary gives:
- *Idle latency*: the floor.
- *Capacity*: the highest served rate over all steps. With AF_XDP and a NIC counter it is
  labelled NIC-verified. On kernel UDP it is labelled a closed-loop knee bound by the
  generator's receive path, not the server's maximum; on stream transports, a
  generator-bound figure.
- *Within SLO*: the highest served rate among steps that met the latency criterion.
- *Knee bracket*: [lo; hi] and its half-width in percent. Replaced by a note when lo exceeds
  1.25 × Capacity, and omitted when hi ≤ lo.

"Served" is the return NIC's counter when available, otherwise dnsmark's completed rate
(`engine/mod.rs:538-547`, `594-599`).

**Bounds.** Each bisection step sets lo or hi to the tested midpoint, so the bracket halves
whatever the noise in a single step; the search ends after at most 34 steps
(5 s prime + 34 × 5 s ≈ 175 s, plus counter reads).

**Attribution.** The criterion cannot tell a saturated generator from a saturated server: both
raise latency. When the offered column stops following the targets, or when the send rate
plateaus below target while the target's NIC counters show all offered queries answered, the
limit is the generator's.

---

## 6. Archived measurements

The results below were recorded in the repository's documentation. Raw output is archived in
`benchmarks/` only for the 2026-06-24 runs; for the other results, only the summary figures
exist (Appendix A).

### 6.1 One server, four generators (2026-07-03)

**Setup** (`docs/benchmarking.md:510-571`). Generator: dual Xeon E5-2690 v2. Server host:
Threadripper PRO 5995WX. One Intel X710 (i40e) link, 10 GbE, direct-attach cable. Four
servers in the same configuration: forwarding to public resolvers with a cache, DNSSEC off,
minimal responses, cache pre-warmed with a 100,000-name corpus so that every measured query
was a cache hit. Metric: the server NIC's transmit-packet delta over 20 s. Single runs.

Generators: dnsperf (`-c 500 -T 20 -q 100000`, closed loop); dnsmark kernel UDP, open loop,
capped at 6 M q/s; dnsmark AF_XDP firehose capped at 13 M q/s; kxdpgun 3.4.6 at 13 M q/s.
The dnsmark command lines are archived as `-Q 6M` and `-Q 13M`, a form the current parser
rejects (`-Q` is an integer), and without `-l`; the exact command used is therefore not
recorded.

| Server | dnsperf | dnsmark UDP | dnsmark AF_XDP | kxdpgun |
|---|--:|--:|--:|--:|
| BIND9 9.x | 0.711 M | **1.89 M** | 0.872 M | 1.03 M |
| Unbound 1.22 | 1.55 M | 2.57 M | **3.06 M** | 2.80 M |
| Runbound (kernel path) | 1.26 M | 3.40 M | **6.81 M** | 5.50 M |
| Runbound (AF_XDP) | 1.65 M | 5.27 M | **12.5 M**\* | 10.1 M |

\* See the limitations below: this value is physically inconsistent with the stated workload.

Observations:
- The served rate of one server varies by a factor of 2.0 (Unbound) to 7.6 (Runbound,
  AF_XDP) across generators. A throughput figure is a property of the server and the generator.
- The closed-loop generator gives the lowest value in every row.
- BIND9 serves less under the two AF_XDP firehoses (0.87 M, 1.03 M) than under the kernel
  firehose (1.89 M). This is consistent with receive livelock: under excess ingress, the
  host spends its time receiving and dropping packets. The CPU profile of the server was not
  recorded, so this explanation is not verified.
- Ranking by the highest value per row: Runbound AF_XDP 12.5 M, Runbound kernel 6.81 M,
  Unbound 3.06 M, BIND9 1.89 M. Runbound's AF_XDP path served 1.84 × its kernel path.

Limitations specific to this table: single 20 s runs (the documentation estimates
±10-15 % between runs); no raw counter output archived. The 12.5 M figure exceeds the
9.84 M/s ceiling computed in §4.4 for 103-byte replies. On a 10 GbE link it requires a mean
frame of at most 76 bytes (without FCS), that is a DNS payload of at most 34 bytes. A reply
with a 12-byte header, one question and one compressed A record needs 32 bytes plus the
question name, so only names of at most 2 bytes on the wire (the root) would fit. The mean
reply size of that run was not archived. The figure is inconsistent with replies carrying an
answer for the 100,000-name corpus and should not be reused until it is re-measured.

### 6.2 Kernel-UDP throughput by client count

**Setup** (`CHANGELOG.md:310-324`, `docs/kernel-udp.md`). Threadripper PRO 5995WX, two X710
connected back to back, target Runbound on AF_XDP with 8 cores, generator on 16 cores with
16 NIC queues, 5 s runs, median of 3, M q/s. Reference: `dnsperf -T 16 -q 20000`.

| Clients | Before audit (`e32c923`) | After audit (`164d2ed`) | 1.0.2 | dnsperf 2.14 |
|--:|--:|--:|--:|--:|
| 8 | 2.40 | 2.44 | 3.38 | 1.92 |
| 16 | 4.00 | 4.89 | 6.73 | 2.07 |
| 32 | 4.48 | 7.12 | 8.27 | 1.99 |
| 64 | 4.29 | 6.93 | 8.36 | 2.03 |
| 128 | 4.26 | 7.03 | 8.03 | 1.98 |
| 256 | 4.10 | 6.64 | 7.55 | 1.91 |
| default `-c` | 3.71 | 6.79 | 8.40 | — |

No query was lost in the 21 runs of the 1.0.2 column (`CHANGELOG.md:324`). This series was
not re-measured on 1.0.3 to 1.0.5. Throughput peaks between
32 and 64 clients and declines beyond; the kernel's per-packet cost grows with the number of
sockets per thread. System calls are not the limit: about 1.2 M calls/s for 8.2 M packets/s,
estimated at 1.5 % of worker CPU time (`docs/kernel-udp.md`).

### 6.3 Effect of host placement

Same bench as §6.2 unless stated. Median of 3, M q/s.

| Change | Condition | Off | On | Source |
|---|---|--:|--:|---|
| Interrupts on worker siblings | 16 queues, 16 / 64 / 256 clients | 3.25 / 3.44 / 3.16 | 4.13 / 4.38 / 4.09 | `CHANGELOG.md:539-540` |
| Interrupts on worker siblings | 8 queues, 16 / 64 / 256 clients | 2.99 / 3.54 / 3.39 | 3.36 / 3.80 / 3.80 | `CHANGELOG.md:539-540` |
| Queue count 8 → 16 | 64 clients | 4.0 | 8.4 | `docs/kernel-udp.md` |
| `--nic-queues auto` from 8 queues | three runs | — | 8.30 / 8.33 / 8.30 | `docs/kernel-udp.md` |

A queue-count change restarted the X710 link for 0.4 to 1.2 s, which is why dnsmark does not
change it unless asked. An RSS table set by hand survives a queue-count increase and leaves
the new queues without traffic (16 queues, 4.4 M q/s); dnsmark reports this at start-up.

### 6.4 Line rate on 10 GbE with AF_XDP

On an X710 + X520 dual-link bench with 103-byte replies, `server_rx_qps` reached about
9.85 M/s on one link (at line rate) and about 19 M/s over two links (about 97 %)
(`docs/FINDINGS.md:60-69`). In that series, one worker per NIC and a two-core send/receive
split gave the same throughput, which places the limit at the link. The two-core split no
longer exists in the code, so that comparison cannot be repeated with the current version.

### 6.5 VLAN

On an X710 with VLAN 100 at 100,000 q/s for 3 s against a kernel-mode target, 300,499 of
300,506 queries completed with receive VLAN offload on and 300,882 of 300,888 with it off.
At line rate against an AF_XDP target behind VLAN 100: 10.83 M q/s tagged on the wire
(11.22 M untagged), 9.81 M q/s answered and completed in both cases (`docs/af-xdp.md`).

---

## 7. Threats to validity and limitations

**Measurement design**
- The archived results in §6 are single runs (§6.1) or medians of three (§6.2-6.3). Hosts:
  AMD Threadripper PRO 5995WX (Zen 3) and, as generator in §6.1 and §6.4, dual Intel Xeon
  E5-2690 v2; NICs: Intel X710 and X520 only. No other NIC family was measured.
- `server_rx_qps` equals the server's transmit count only on a link that carries no other
  traffic to the generator's NIC; the XDP program also counts any port-53 frame (§3.5). It is
  read from netdev counters, which some drivers may not increment for frames redirected by
  XDP (`src/engine/mod.rs:106-124`); the ramp uses the ethtool `rx_unicast` counter instead.
- The wire-capture validation of latency (`docs/benchmarking.md` §7) is described
  qualitatively; its paired figures are not archived.
- `--compare` runs both targets at once with half of the usable cores each; on the kernel
  path both sides also share softirq work. A target measured in `--compare` reads lower
  than alone. Saturation figures should be measured one target at a time.
- A ramp step lasts 5 s. Effects slower than that (cache pollution, thermal limits) can let a
  step pass that would fail in steady state. A capacity figure should be confirmed by a
  fixed-rate run at that rate.
- With several NICs, each aggregate percentile is the maximum of that percentile across
  NICs (p50 and p99 may come from different NICs), not a true combined percentile; throughput, mean, min and max are exact
  (`src/engine/multi_nic.rs:28-31`, `79-104`).

**Coverage**
- IPv6 over AF_XDP is covered by unit tests of the frame builder but has not been measured
  on a physical link.
- For IPv6 targets on the kernel path, NUMA confinement and interrupt placement are
  skipped, because that interface lookup reads the IPv4 route table. NIC counters are still
  read, from the interface chosen by address prefix, then the IPv4 default route, then
  `eth0`, which may not be the NIC that carried the traffic (`src/autodetect.rs:113-127`).
- The AF_XDP loader, UMEM and socket layers have no unit tests; they are validated on
  hardware only. Integration tests require a live server:
  `DNSMARK_TEST_SERVER=<ip> cargo test --test integration -- --ignored --test-threads 1`.

**Operation**
- dnsmark calls `ethtool` (physical transmit and `rx_unicast` counters, AF_XDP RSS table)
  and `ip` (IPv6 neighbour lookup, attached-XDP check) at run time. The static build has no
  library dependency; interrupt, XPS and RSS-port placement use only ioctl, procfs and sysfs.
- AF_XDP requires `CAP_NET_RAW`, `CAP_NET_ADMIN` and `CAP_BPF` (or root), and flow control
  disabled on the sending NIC to reach line rate.
- Queries are sent with the recursion-desired bit set. A "no recursion" workload is a
  property of the server's configuration, not of the queries.
---

## 8. Known defects (2026-12-05)

- **Raw-ceiling hint.** At the end of every ramp not run with `--xdp`, dnsmark suggests
  `dnsmark -s <ip> -Q 0 --max-outstanding 0` to measure the raw ceiling
  (`src/engine/mod.rs:673-681`). Without `-l`, that command starts another ramp
  (`src/main.rs:441-443`). On kernel UDP the correct form is
  `dnsmark -s <ip> --max-outstanding 0 -l 20`. On TCP, DoT and DoQ the hint does not apply:
  `--max-outstanding 0` means a window of 1,024 there and `server_rx_qps` does not exist.
  `docs/FINDINGS.md` repeats the same command.
- **Wire egress without a PHY counter.** On a single NIC exposing none of the counters listed
  in §4.3, the wire egress line reads 0 and the "TX path" warning fires although sending
  works (`src/engine/mod.rs:802-814`, `src/output/text.rs:124-139`).
- **`--help` text.** `--tls-insecure` is described as "DoT only", but it is accepted for
  DoQ as well (`src/main.rs:334`).

---

## 9. Reproducing a measurement

    # closed loop, fixed rate, latency
    dnsmark -s <ip> -Q 500000 -l 30 --json

    # kernel UDP, open loop, raw served rate (the -l avoids the automatic ramp)
    dnsmark -s <ip> --max-outstanding 0 -l 20

    # AF_XDP firehose (open loop by default)
    dnsmark -s <ip> --xdp -l 20

    # capacity search
    dnsmark -s <ip> --ramp

    # wire-level latency, server + network only
    dnsmark -s <ip> --wire-latency -l 10

`-Q` takes an integer (6000000, not 6M). The JSON output records the generator host (CPU,
cores, NUMA nodes, memory, egress NIC driver, speed and node) with every result. Before
comparing servers, keep the generator, host, NIC settings and corpus fixed, and run each
configuration at least three times.

---

## 10. Design note: the hot-path copy

A query is built by copying a pre-built template into the send buffer and writing the
transaction id (and, with `--random`, 16 hexadecimal characters of the name)
(`src/query/wire.rs:106-117`). The copy is the standard library's `copy_from_slice`; dnsmark
contains no hand-written SIMD copy, and CPU feature detection is used only for the start-up
banner (`src/simd.rs`). Source comments state that `copy_from_slice` was measured to be as
fast as a hand-written AVX2/SSE2 loop for 30-60-byte templates (`src/simd.rs:9-12`,
`src/query/wire.rs:99-104`). That measurement is not archived, so no performance claim is
made here.

---

## Appendix A. Provenance of figures

| Figure | Recorded in | Raw data archived |
|---|---|---|
| Four servers × four generators (§6.1) | `docs/benchmarking.md:536-542` | No |
| Kernel-UDP series (§6.2) | `CHANGELOG.md:310-324` | No |
| Interrupt placement (§6.3) | `CHANGELOG.md:539-540` | No |
| Queue count, `--nic-queues` (§6.3) | `docs/kernel-udp.md` | No |
| Line rate 9.85 M / 19 M (§6.4) | `docs/FINDINGS.md:60-69` | No |
| VLAN (§6.5) | `docs/af-xdp.md` | No |
| Server comparisons of 2026-06-24 | `benchmarks/2026-06-24/` | Yes |

Figures that appeared in earlier versions of this document and are recorded only in source
comments, or nowhere, have been removed.

## Appendix B. Source map

| Subject | Files |
|---|---|
| Command line, defaults, automatic ramp | `src/main.rs` |
| Run orchestration, counters, warm-up, ramp loop | `src/engine/mod.rs` |
| Ramp state machine | `src/engine/ramp.rs` |
| Kernel UDP paths | `src/transport/udp.rs`, `src/transport/mod.rs` |
| Interrupts, XPS, queue count | `src/irq.rs` |
| RSS-aware source ports | `src/rss.rs` |
| TCP, DoT / DoQ | `src/transport/stream.rs` / `src/transport/doq.rs` |
| AF_XDP | `src/transport/xdp/` (`receiver.rs`, `socket.rs`, `umem.rs`, `frame.rs`, `loader.rs`), `ebpf/dns_xdp_client.c` |
| Reply verification | `src/verify.rs` |
| Statistics, histogram | `src/stats/` |
| Line rate, reports | `src/output/` |
| `--wire-latency` | `src/transport/wire_latency.rs` |
