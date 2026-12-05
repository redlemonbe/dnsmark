# dnsmark — Architecture & Measurement Methodology

*A technical whitepaper on how dnsmark generates load and measures latency.*
*Every mechanism below is described from the source; file references are given so
any claim can be checked against the code.*

---

## 1. What dnsmark is, and what it optimises for

dnsmark is a **closed-loop** DNS load generator: it sends a query, waits for the
response, measures the round-trip, and paces itself to a target query rate. It is
built around three goals, in order:

1. **Honest measurement** — a latency number must be reproducible and decomposable,
   never flattering. The slow tail must be counted, not dropped.
2. **Low generator overhead** — the tool should add as little of *its own* latency to
   the measurement as possible (see §7 for why this matters and how it is bounded).
3. **Headroom** — when you need to saturate a fast server, an optional AF_XDP datapath
   removes the kernel from the send/receive path entirely.

It speaks **UDP (default), TCP, DoT**, and — opt-in — **AF_XDP**. The transport is
chosen explicitly; dnsmark never silently changes datapath
(`engine/mod.rs`, `use_xdp = config.force_xdp && protocol == Udp`).

---

## 2. Worker pool

A run spawns **N worker threads**, each pinned to a CPU core
(`tokio::task::spawn_blocking` + `pin_to_cpu(worker_id)`). Nothing is shared across
workers on the hot path — each owns its sockets, their in-flight tables, and its own
send/receive loop; the outstanding gate is a **per-client local counter, not a shared
atomic** (see §5), and statistics are batched per thread and folded into the shared
collector every 10 ms.

- For kernel UDP, `--clients` (`-c`) is the number of **sockets**, and
  N = min(`-c`, `-T` or the usable physical cores): the sockets are dealt round-robin over the
  N threads. One busy-polling thread per client past the core count is what made throughput
  collapse (issue #20: 2.99 M q/s at 16 clients, 0.79 M at 32, on 16 cores). "Usable" means
  inside the affinity mask the process inherited (`taskset`, cpuset), one logical CPU per
  physical core, NIC-local NUMA node first.
- **Where the receive softirq runs decides the kernel-transport ceiling.** A kernel run is
  kernel time (1-4 % user, 91-95 % system on the worker CPUs), and its receive half runs in
  softirq on the CPUs the NIC's queue interrupts are routed to. Left to the kernel those
  land on a few CPUs of the NIC's node, some of them worker CPUs: they sit at 100 %, the
  workers sharing a CPU with them starve, and throughput is bounded there. For a closed-loop
  kernel-UDP run dnsmark moves the queue interrupts to the SMT siblings of that run's worker
  cores and puts them back at the end - the mask and the CPU the kernel had chosen in it,
  also after SIGINT, SIGTERM, SIGHUP, SIGQUIT or a panic; not after SIGKILL
  (`--no-irq-steering` to opt out; needs root; nothing is moved without SMT). The sibling
  threads can lie outside the affinity mask dnsmark was started with: they are the other
  half of the cores it already occupies. X710, 16 worker cores, median of 3, steering off
  then on, same interrupt placement before each run: 16 queues 3.25 -> 4.13 M q/s at 16
  clients, 3.44 -> 4.38 M at 64, 3.16 -> 4.09 M at 256; 8 queues 2.99 -> 3.36 M, 3.54 ->
  3.80 M, 3.39 -> 3.80 M. dnsmark does not change the number of queues (that resets the
  link); it says so when there are fewer queues than worker cores.
- **Each worker core sends on the transmit queue of its own core.** The buffer of a query
  is freed by the completion interrupt of the transmit queue it left on. Drivers map queue n
  to CPU n; a worker core that is not one of CPUs 0..n has no mapping, the queue then comes
  from a hash of the flow, and the buffer is freed on another core than the one that
  allocated it (73 cache misses per query measured on the worker CPUs). With the interrupts
  on the workers' siblings, dnsmark maps each worker core (`xps_cpus`) to the queue whose
  interrupt is on its own sibling, and writes the previous maps back at the end. Median of
  3, 16 queues: 4.48 -> 4.89 M q/s at 64 clients, 4.11 -> 4.69 M at 256.
- **Each client receives on the queue of its own core.** The NIC picks the receive queue of
  a reply by the Toeplitz hash of its addresses and ports, through an indirection table.
  The only input a generator controls is the client's source port, and the kernel picks
  that: the replies of a socket owned by worker core A arrive on the queue served by core
  B's sibling, and the queues are loaded by chance (64 clients, 16 queues: three interrupt
  CPUs at 97-100 %, most others under 25 %; at 16 clients three queues received nothing).
  dnsmark reads the NIC's hash key, hash fields and indirection table (`ETHTOOL_GRSSH`,
  `ETHTOOL_GRXFH`; nothing is written), and binds each client socket to a port whose hash
  lands on a queue of its worker's own core. Per-queue receive counters, 64 clients, 5 s:
  1.0 to 2.8 M packets per queue before, 2.4 to 2.6 M after. Median of 3, same binary,
  placement off then on (an A/B series of its own; the table in the README is a later
  series of the final binary): 3.03 -> 3.42 M q/s at 8 clients, 5.00 -> 6.68 M at 16, 6.49 ->
  8.37 M at 32, 6.81 -> 8.26 M at 64, 6.90 -> 8.03 M at 128, 6.50 -> 7.54 M at 256; lost
  queries per run: up to 5,970 before, none after. Skipped, with sockets bound as before,
  when the driver does not expose its key, does not hash UDP on ports (ixgbe by default:
  `ethtool -N <nic> rx-flow-hash udp4 sdfn`), or uses a symmetric hash.
- **Runs of equal-length queries are one segmented send (UDP GSO).** `sendmmsg` saves the
  system calls; each datagram still crosses the socket, IP, queueing and driver layers on
  its own, and that is where the time goes. With `UDP_SEGMENT` a run of consecutive queries
  of one length is one buffer through those layers, cut into datagrams by the NIC (or by
  the kernel just before the driver). The datagrams on the wire are unchanged. For runs to
  exist the templates are grouped by length inside blocks of 4096; `--no-gso` restores one
  datagram per send in strict corpus order. The first refusal (old kernel, device without
  checksum offload) switches the thread back to plain sends for good. Median of 3:
  4.48 -> 5.74 M q/s at 64 clients alone, 7.02 M with the transmit-queue mapping. In open
  loop the kernel then accepts far more than the link carries (17 M q/s handed over, 5.8 M
  on the wire) and drops the rest in its transmit queue: an open-loop kernel run therefore
  reports the NIC's transmit counter next to what the kernel accepted, and says so.
- **What is not the bottleneck: system calls.** At 4.4 M q/s the 16 workers make 0.40 M
  system calls per second (22 packets per call), 1.2 M at 256 clients: at most 1.5 % of
  their time in syscall entry and exit. The rest is the kernel's per-packet work
  (instructions per cycle 0.55: it waits on memory). An io_uring loop removes the entry
  cost and nothing else, which is why there is none.
- **The queue count sets the receive limit.** 8 queues for 16 worker cores: 4.0 M q/s at
  64 clients whatever else is done; 16 queues: 8.4 M. Changing the count takes the link
  down (0.4 to 1.2 s measured on an X710, three changes each way), so it is done only on
  request: `--nic-queues auto` sets one queue per worker core for the run and puts the
  count back (8.30 / 8.33 / 8.30 M q/s from a NIC left at 8). One trap, measured: an RSS
  table that was set by hand - `ethtool -X <nic> equal 8`, even `default` at the old count
  on some drivers - is kept when the count grows, and the new queues receive nothing (16
  queues, 4.4 M q/s). `--nic-queues` replaces such a table for the run and writes it back;
  without the flag dnsmark reports it at start-up.
- For TCP/DoT, `-c` is the number of persistent connections (one async task each), each
  carrying up to `--max-outstanding` pipelined queries matched by DNS id.
- For **DoQ** (RFC 9250), `-c` is the number of QUIC connections, each on its own UDP socket
  and its own driver task, and `--max-outstanding` the number of bidirectional streams a
  connection carries at a time. One query per stream: the client writes the 2-byte length
  prefix and the message, closes its side of the stream, and reads the reply on the same
  stream, so nothing is matched by DNS id and the id is 0 as the RFC asks. A query whose
  stream fails is an error, a query with no reply within `-t` is a timeout, and the stream is
  the unit of latency - from just before `open_bi` to the last byte of the reply, which
  includes the time the server's own stream limit makes a query wait. A query that never got
  a stream before `-t` ran out is an error rather than a timeout, because the target never saw
  it; the run reports how many of those there were, and how many queries the end of the run
  cut short (loss, not timeouts). The queries carry no EDNS0/OPT.
  The stack is `quinn` over `rustls`, chosen because Runbound serves DoQ with it: measuring a
  target that runs another QUIC implementation measures part of that implementation too.
  Nothing of QUIC is reimplemented here, so a change in the datagram layer underneath (the
  subject of Runbound #399) shows up on the server side only.
- For AF_XDP, N is **auto-detected** from the NIC and **capped to the NIC-local physical
  cores**: N = min(RX queue count, NIC-local physical core count). Binding one XSK per
  HW queue oversubscribes the few NIC-local cores and collapses throughput (a
  "peak then collapse"): many more workers than NIC-local cores contend and read *far
  less* than a worker count matched to the cores. The pool is **strictly NIC-local** — the
  physical cores whose NUMA node matches the NIC's (`autodetect.rs::physical_cores_numa_sorted`
  filtered to the NIC's node; `transport/xdp/receiver.rs`); a wider cross-NUMA budget was
  evaluated and removed, so no cross-socket cores are added. Workers pin to **physical**
  cores, never an HT sibling; a global cross-NIC cursor gives a second NIC distinct cores,
  and when the core pool is spent no further workers spawn.

The target rate is divided by the number of **actually spawned** workers, not by
`--clients`, so a low-queue NIC still drives the full target
(`qps_per_worker = total_qps / N_spawned`).

---

## 3. The default datapath — the unified UDP worker

The core of the default path is a **single-threaded** send-and-receive loop, one per worker
(`transport/udp.rs::closed_loop_unified`). Send and receive happen in the *same* thread
on the *same* clock, so an RTT is measured start-to-finish with no inter-thread
hand-off. The loop, each iteration:

```
1. SEND (if a slot is free)
     timestamp = clock.now()        ← taken BEFORE send(), the conventional timestamp point
     send(fd, query, MSG_DONTWAIT)
     in_flight.insert(id, timestamp)
     in_flight_count += 1           (per-worker counter — the § 5 gate)
     advance next_send by send_interval   (bounded catch-up; a stall > 2 ms resets it — § 5)

2. WAIT  poll(fd, POLLIN, µs_until_next_send)
     wakes immediately on a response, or at the next send deadline — never overshoots.
     For sub-millisecond intervals it busy-spins with a non-blocking peek instead
     (poll() has only ms resolution).

3. DRAIN recvmmsg(fd, …, 256, MSG_DONTWAIT)       ← up to 256 responses per syscall
     for each response:
       timestamp = clock.now()
       rtt = timestamp − in_flight.take(id)
       histogram.record(rtt); in_flight_count −= 1

4. SWEEP (every 10 ms) expire in-flight entries older than the timeout
```

Why this shape:

- **One thread, one clock.** A split send/receive design across two threads would add a
  context switch (~34 µs) to every measured RTT; unifying the loop removes it.
- **`poll` with a deadline of "time until next send"** means the worker sleeps exactly
  as long as it should: it wakes the instant a response arrives (low latency) but also
  in time to send the next query (accurate rate). It never blocks past a send deadline.
- **`recvmmsg` batches** up to 256 datagrams per syscall — the receive path is cheap, so
  it contributes little of the generator's own overhead.
- Send and receive sockets carry **8 MB** SO_SNDBUF/SO_RCVBUF so bursts are not dropped
  by the kernel before the loop drains them.

---

## 3b. The throughput datapath (saturation mode)

The unified loop above is **latency-accurate**, but it pays for that accuracy: every
iteration is ~3 syscalls (`sendmsg` + `poll` + `recvmmsg`) plus per-query bookkeeping
(timestamp, histogram, the outstanding atomic). That is the right trade-off when you
*measure* latency — but it caps the raw send rate.

When all you need is **maximum offered load** — `--max-outstanding 0` (saturation /
flood) — dnsmark switches to a dedicated **throughput path that splits TX and RX across
two threads** (`transport/udp.rs::throughput_udp_tx` and `throughput_udp_rx`), stripping
everything not needed to bombard:

- **`sendmmsg`, batch 64** — one syscall pushes 64 queries instead of one `send` per
  packet, amortising the syscall-entry cost (the dominant per-packet overhead in
  kernel mode).
- **bulk `recvmmsg`, drained periodically** — not after every packet; responses are
  counted for loss accounting, never timed per query.
- **no `poll`** per packet — no latency-precise wake-up is needed when flooding.
- **no shared atomic on the hot path** — the outstanding gate is off in unlimited
  mode, so each worker keeps a purely local counter and flushes in batches: zero
  cross-core cache-line traffic per packet.

Measured at the CPU-cycle level (`perf`), the generator's **own** (user-space) cost
collapses — the per-packet bookkeeping is gone — leaving the loop essentially
**kernel-bound** (the irreducible UDP-stack traversal). dnsmark then sends *more* packets
at *fewer* cycles each.

In pure kernel mode the throughput path is **CPU-bound on the physical cores**, each
contributing an irreducible slice of kernel skb/UDP traversal (`sendmmsg` is non-blocking,
so the cores busy-loop at ~100 % system time). Two levers that look promising change
nothing here: the kernel already maps a TX queue per core (XPS + an `mq` qdisc by default),
and NUMA placement is within run-to-run noise (cross-socket TX costs no measurable
throughput for this workload). A third actively **lowers** the rate — spreading the workers
onto the HyperThread siblings (logical vs physical) contends the wire-build and the TX
syscall on the same physical core, which is why dnsmark pins **physical cores only**. The
single way past the per-skb cost is the AF_XDP datapath (§6): it never builds an skb, so it
scales to the wire ceiling (§7). Rule of thumb: reach for `--xdp` to saturate a fast server;
kernel mode is the portable default below the per-skb wall.

**The `--ramp` saturation search (§5b) also runs on this path**, rate-paced to the ramp's current
target QPS with per-query **RTT sampled** into the histogram. So that latency tracking never caps the
offered load, the kernel-UDP throughput path **splits TX and RX across two threads**: a
TX thread floods/paces and records each send time into a lock-free in-flight table (one `AtomicU64`
slot per 16-bit DNS id — the id is the index, so no lock and no collision), while a **dedicated RX
thread** drains responses (`poll`+`recvmmsg`), matches ids and records RTT + completions. A single
shared clock keeps `RTT = recv - send` exact. Draining RX in the TX thread would starve
TX — the per-iteration `recvmmsg` caps the kernel-UDP ramp far below the flood rate; the split lets
the dichotomy offer up to the flood rate and find the server's real knee. The AF_XDP ramp needs
**no** split — its ring-based RX drain is cheap enough to run inside the unified worker (§6), with q0
RSS concentration keeping that one queue continuously drained. Pure flood (`--max-outstanding 0`
without `--ramp`) skips the RTT sampling for raw maximum offered load.

> **Pure flood (`--max-outstanding 0` without `--ramp`) is NOT a latency measurement.** There, send
> timestamps are per-batch, so the p50/p99 reported are throughput-mode figures, not comparable to a
> closed-loop latency figure. For an exact per-query latency comparison use `--max-outstanding > 0`
> (the closed-loop unified path of §3); `--ramp` reports a sampled latency at each offered load (§5b).

---

## 4. In-flight tracking and the latency histogram

**In-flight tracking is per-worker on the kernel path, shared on AF_XDP** — the two
datapaths reach correctness differently, so their tables differ.

- **UDP path (`transport/udp.rs`) — per-socket by construction.** Each client is a socket
  **`connect`ed** to the server, so it only ever receives responses to *its own* queries;
  correctness comes from per-socket isolation, not from a globally-unique id. In closed-loop /
  latency mode (`--max-outstanding > 0`, the kernel-path default) a worker thread walks its
  clients; each has a **thread-local**, direct-indexed table of 65 536 slots (the 16-bit id
  **is** the slot index — O(1), no collisions) and a local outstanding counter; **no atomics,
  no `Arc`, nothing shared between workers**. Ids are sequential per socket, so pending
  queries sit in send order inside an id window, and the 10 ms timeout pass walks that window
  instead of scanning the table. At unlimited rate (`-Q 0`) the gate is refilled with one
  `sendmmsg` per batch, the batch sharing one timestamp taken just before the syscall; a
  rate-limited run sends one query per `send(2)`, each with its own timestamp. In open-loop
  flood mode (`--max-outstanding 0`) a worker splits TX and RX into two threads that share one
  id sequence and one `SharedInFlight` (a 65 536-slot `Box<[AtomicU64]>`) across the worker's
  sockets, so the RX thread can complete what the TX thread sent — still per worker, not
  shared across workers. (A kernel `--ramp` stays on the single-thread closed-loop path — its
  default gate is 32, not 0.)
- **AF_XDP path (`transport/xdp/receiver.rs`, `InFlight`) — one shared table, by necessity.**
  A single `Arc`-shared 65 536-slot `Box<[AtomicU64]>` indexed directly by the **global
  16-bit DNS id** (ids are allocated in disjoint per-worker ranges, so globally unique; §6),
  with **no per-worker table partition**: each bound RX queue has its own XSK (with its own
  UMEM and rings), and the NIC's RSS scatters replies across those queues, so a reply may
  return on *any* worker's queue and must still match its send timestamp. Only worker 0 runs
  the 10 ms timeout sweep and the end-of-run drain over the shared table (one scan, no
  cross-worker double-counting).

**The latency histogram.** Completed RTTs go into an HDR histogram
(`stats/mod.rs`, range **1 µs – 60 s, 3 significant figures**), from which
p50/p95/p99/p999, min, mean and max are read at the end. HDR gives constant-time
recording and bounded relative error across six orders of magnitude.

**Honest tail — slow responses count, losses are losses.** A *slow response* — one that
arrives within the timeout (default 3 s) — is recorded at its real RTT, so p99/p999
include the genuinely slow responses; the tail is never truncated by a generator that
keeps only the fast ones. A query that gets **no** response (a *timeout*) is a different
thing: it is a **loss**, not a completion and not a latency sample. The 10 ms sweep and
the end-of-run drain mark such queries as timeouts (`inc_timeout`); they move into
`queries_lost`, never into `queries_completed` or the latency histogram. This keeps three counters clean: `queries_completed` = real responses,
`queries_lost` = `sent - completed`, and `sent == completed + lost` exactly: over the
measurement window a closed loop counts as sent the queries that were in flight when the window
opened (their replies are counted in it), so the identity also holds across the warm-up.

**Outstanding depth** (mean and max concurrent in-flight) is sampled on the **AF_XDP path**
only (`stats.record_inflight`, `transport/xdp/receiver.rs`) and reported in JSON. On the
kernel path the outstanding counter stays a worker local and is not recorded, so
`inflight_mean` / `inflight_max` read 0 there.

---

## 5. Rate control and the outstanding gate

Two independent limits shape the send side:

- **Rate** — each worker holds a `send_interval = 1 / qps_per_worker`. It sends when
  `now ≥ next_send`, then advances `next_send += send_interval`. Small lags are caught up
  in a **bounded** burst (the send-fill loop emits the queued slots to hold the offered
  rate — the same discipline dnsperf uses), but a real stall (falling **> 2 ms** behind)
  resets the schedule (`next_send = now`), so a scheduler hiccup cannot produce a thundering
  send, and the outstanding gate bounds the burst regardless (`closed_loop_unified`,
  `udp.rs`).
- **Outstanding** — a closed-loop window bounded by `--max-outstanding` (kernel-UDP
  default 100 per client, reduced past 32 clients so that the total in flight stays at
  3,200: throughput and generator-side loss follow the total, not the client count - #25). On the **kernel** path each worker bounds its **own** in-flight with a
  purely local counter — a per-worker window, no shared atomic. On the **AF_XDP** path the
  workers share one `global_in_flight` atomic, so there `--max-outstanding` is a **global**
  cap. In firehose mode (`--max-outstanding 0`) the gate is off on both.

  > **On the kernel path, `--max-outstanding` is PER CLIENT (per socket), not a global cap.**
  > dnsperf's `-q` is a **total** outstanding cap; dnsmark's kernel-path value is multiplied
  > by the client count (`-c`). To reproduce a dnsperf `-q N` run, set `--max-outstanding N/clients`
  > (a swept, bounded closed-loop then reads the same served rate on both tools; see
  > `docs/cross-validation-dnsperf.md`). Setting `--max-outstanding` far above the queue depth
  > over-fills the queue and *lowers* goodput at higher latency — the expected closed-loop
  > over-pipelining, not a server change. (On AF_XDP the workers share one gate, so the value
  > is a global cap there.)

  > Why per-worker on the kernel path: gating on one shared counter would split
  > `--max-outstanding 100` across *N* workers, leaving only ~`100/N` in flight *per worker*
  > (~5 on a 20-worker host) — a starved closed loop whose reported rate is a small fraction
  > of what the server is actually serving in the same mode: a generator artefact misread as a
  > slow server. So `closed_loop_unified` keeps only its local counter; the `global_in_flight`
  > argument it is passed is unused on that path.

`--ramp` replaces the fixed rate with the two-phase saturation search described in
§5b (`engine/ramp.rs`): it climbs QPS until the step saturates — the latency SLO breaks,
or (kernel-UDP) the served throughput stops tracking the target — then binary-searches
the exact knee.

---

## 5b. Dichotomic Saturation Discovery (the `--ramp` algorithm)

Finding a server's real maximum is the hard part of DNS benchmarking, and the common
approaches are coarse:

- **Fixed-load** requires you to already know the answer — you guess a rate and check
  whether it holds. Wrong guesses either under-load the server or drown it.
- **Linear step-ramp** (e.g. +100k each step) is slow over a wide range and still lands
  on whichever step boundary you happened to pick.
- **Geometric (doubling) ramp** covers the range fast but its resolution is a *whole
  octave*: if a server saturates between 8M and 16M, a doubling ramp can only tell you
  "more than 8M, less than 16M" and will report 8M. The true knee is invisible.

dnsmark's `--ramp` uses a two-phase **Dichotomic Saturation Discovery (DSD)**:

1. **Logarithmic discovery.** Start at 100k QPS and double each 5 s step (1 s paced
   warm-up **at the step's target rate** — not a flood burst, which would build an
   in-flight backlog and poison the window — followed by a 4 s paced measurement) until a
   step *breaks the latency SLO*. This brackets the maximum between the last sustained step
   (`lo`) and the first broken one (`hi`) in `log₂` steps.
2. **Dichotomic convergence.** Binary-search inside `[lo, hi]` — test the midpoint, move
   `lo` or `hi` toward it, repeat — until the bracket is within 5 %. e.g. 6.4M ok /
   12.8M broken → try 9.6M, 11.2M, 12.0M, 11.6M … converging on the real knee instead of
   falling back to a power of two.

**Saturation criterion.** A step is "sustained" when its **p50** round-trip latency is
under the SLO. The median — not p95/p99 — is the signal on purpose: a small fraction of
forwarded cache-misses produces large tail outliers that are a property of the *workload*,
not of server saturation, and would trip a tail-based test prematurely. Each step measures
its own window: the latency histogram is reset at the start of every step
(`ramp_step_latency()`), so the percentiles are the load *at that step*, never a cumulative
blur.

> **In kernel-UDP the criterion also gates on delivered throughput.** The
> kernel ramp is a gated closed loop: the shallow in-flight budget keeps p50 pinned at the
> floor even once the generator's kernel-recv can no longer *offer* the doubled target, so
> latency alone never trips and the exponential phase would climb to `MAX_DOUBLINGS` and
> quote a rate it never served. A kernel step is therefore sustained only when p50 held
> **and** the NIC-served rate reached ≥ 80 % of the target (`offer_ok`); saturation brackets
> at the real ceiling. **The `--xdp` ramp stays latency-only** — an open-loop firehose
> legitimately under-offers the (huge) target while the XSK ramps, so offer-gating it would
> false-saturate on the first step; its SLO genuinely trips at the wire ceiling. The
> bisection is additionally capped at `MAX_BISECT` iterations so a noisy served signal always
> terminates on the tightest bracket found.

> **Termination is structural, not probabilistic.** Every Bisect-phase step sets `lo` or `hi`
> to the just-tested midpoint, so the bracket width exactly halves each step *regardless of
> whether that step's `offer_ok`/`latency_ok` reading was itself noisy* — a wrong reading
> only changes which side of the true knee the bracket ends up biased toward, never whether
> it narrows. So the whole DSD is hard-bounded at `(MAX_DOUBLINGS + MAX_BISECT) × 5 s ≈ 170 s`
> worst case and cannot hang; a run that looks like it's "not converging" (the offered target
> jumping both up and down step to step, which is bisection probing the midpoint — expected,
> not a runaway) is either still within that bound, or points at a noisy *generator-side*
> served-throughput signal degrading bracket *accuracy* (see the CPU governor guard above and
> the attribution paragraph below), not a broken search.

> **The SLO is auto-calculated from the latency floor — never hardcoded.**
> A fixed 1 ms is wrong the moment the baseline RTT exceeds it (two switches + a router, or
> a kernel/VM resolver with a ~ms service floor) — every step would "fail" and the knee
> would read 0. The ramp records the lowest p50 it sees (the floor) and sets the SLO to
> `max(3 × floor, floor + 1 ms)`: it reduces to ~1 ms on an AF_XDP fast path (a
> sub-100-µs floor) and scales up on its own for a slower server or a real network.
> The SLO is fully auto-derived; there is no manual override flag.

> **The knee is reported as SERVED throughput, not offered.** The ramp reports the max
> **served** (completed at the NIC) over the SLO-holding steps — served caps at the server's
> real ceiling on its own, so the reported knee is the server's. In `--xdp` the open-loop
> offer climbs past the ceiling (unanswered queries never come back, so their latency is
> never sampled); in kernel-UDP the offer gate (above) stops the climb at the ceiling. Either
> way the reported figure is the served peak, not the offered target.

> **Two Capacity meanings, one per datapath — read the label.** What
> "Capacity" measures depends on the datapath, because the two ramps are not the same shape:
> - In **kernel-UDP** the ramp is a **gated closed loop** (dnsperf-comparable, latency-honest).
>   The generator's own kernel receive path drops replies under load, and those drops clog the
>   outstanding slots, so the *offered* rate is capped well below the server's real capacity.
>   The kernel-UDP DSD figure is therefore the **closed-loop SLO knee, generator-recv bound —
>   NOT the server's raw ceiling**, and it is labelled as such:
>   `Capacity: … (closed-loop knee — kernel-recv bound, NOT the server's raw max)`. To read the
>   server's raw ceiling from kernel-UDP, the ramp prints a pointer to the open-loop command —
>   `dnsmark -s <ip> -Q 0 --max-outstanding 0` — which reports `Server throughput (NIC rx)` =
>   `server_rx_qps` (§7), the authoritative reply rate. The kernel-UDP closed-loop knee sits
>   well below the same server's open-loop-flooded `server_rx_qps`, because the generator's own
>   kernel recv drops a large fraction of the replies under load. Kernel-UDP is generator-recv
>   bound; the AF_XDP datapath (§6) exists to remove exactly that bound with a lossless
>   zero-copy RX.
> - The **`--xdp` ramp is unaffected**: it is an open-loop firehose with a lossless zero-copy
>   RX, so its `Capacity` genuinely *is* the max replies/s on the wire.

**The SLO test cannot tell *whose* saturation it is.** A closed-loop generator at its
own limit inflates the measured RTT exactly like a saturating server, so a `--ramp`
knee is the knee of the *whole path*, generator included. Attribute it before quoting
it: if the breaking step's achieved q/s falls well short of its target (the per-step
`offered q/s` column stops tracking the doubling/bisection targets), or the reported
"Send throughput (egress)" plateaus below target while the receiver's NIC counters
confirm everything offered is being served, the knee is the **generator's**, not the
server's. Re-run on a faster rig (or split across NICs) before publishing the number
as a server maximum.

**What the two phases yield.** Both phases print the **same** one-line-per-step format —
`Ramp step: offered <N> q/s | served <N> q/s | rtt-samples <N> | p50 <ms> p95 <ms> p99 <ms>`
— for every doubling step and every bisection step (there are no per-step status labels; the
SLO decision is internal). At convergence the run prints a four-line summary:
`Idle latency: <ms> (floor — minimum p50 observed)`, `Capacity: <N> (NIC-verified — max
replies/s on the wire)` (the label differs in kernel-UDP — see above), `Within SLO: <N> (p50
stays under <ms>)`, and `Knee bracket (DSD bisection): [<lo> ; <hi>] q/s (±<pct>)`. A pure doubling ramp could only report the last clean
octave; DSD narrows that octave to a few-percent bracket and shows *exactly* where p50
turns, so one `--ramp` command answers "what is the real maximum, and what is the latency
right at it?".

Two properties of the output that are algorithm-, not rig-, specific: the very low-QPS
steps can show inflated p95/p99 when a small fraction of forwarded cache-misses dominates
a thin sample (which is why the **median** is the saturation signal, not the tail); and
`rtt-samples` is the *round-trip* count the generator could drain back — a lower bound on
what the server actually answered, so DSD characterises the **latency envelope** while the
**receiver's NIC counters** give the authoritative **throughput**. See
[benchmarking.md](benchmarking.md).

---

## 6. The AF_XDP datapath (opt-in)

With `--xdp`, dnsmark bypasses the kernel network stack on both send and receive.
Query frames are written straight into the NIC's **UMEM** and submitted to the **TX
ring**; responses are delivered to the **RX ring** by a tiny XDP/eBPF program that
redirects DNS replies (`udp src port 53`) into the per-queue `XSKS` socket map.
(`XDP_REDIRECT` into an AF_XDP socket is the kernel's native mechanism for handing a
frame straight from the NIC driver to a userspace socket — no network-stack
traversal, no copy; `XSKS` is the BPF map that points the redirect at the right
per-queue socket.) There is no `sendmsg`/`recvmsg`, no per-packet syscall, and no
socket-buffer copy.

Design points that make this fast *and* correct:

- **One worker per bound RX queue, capped to NIC-local physical cores** (see §2): one
  busy-poll worker per physical core is the stable point — more than that overdrives
  the ixgbe zero-copy datapath and collapses throughput. Each worker owns its queue's
  socket, UMEM and rings — no shared per-packet state.
- **Workers pinned to NIC-local physical cores** (never an HT sibling) so the DMA and
  the response handling stay on the memory controller closest to the NIC. The worker pool
  is strictly NIC-local (§2).
- **Cycled source port + global reply matching.** Each worker *cycles* its UDP source
  port over a wide range (`10000 + (counter mod 2048)`, with a per-worker phase offset so
  workers do not emit the same port in lockstep). A fixed one-port-per-worker scheme
  emitted only `nworkers` distinct flows and collapsed the receiver's RSS onto a few
  queues, so it was dropped. Reply matching is by **global DNS transaction id** into a
  shared 65536-slot lock-free in-flight table: each worker **inserts from a disjoint id
  range** (`id_base = worker × 65536/N`, so ids are globally unique), while **matching is
  global** — a reply may return on *any* of the bound RX queues (wherever the generator's
  RSS scattered it) and any worker still matches it; a reply on "another worker's" queue is
  **not** lost.
- **Generator-side RSS steering — two regimes, because one RETA cannot serve both.** The
  NIC's default RSS spans **all** HW queues, so replies frequently hashed to an unbound
  queue and were dropped before the socket (a false ~100 % loss). The RETA is steered to
  span the bound queues (`ethtool -X`), and *how* depends on the mode:
  - **Closed-loop / latency** (`max_outstanding > 0`, bounded offered rate): funnel all
    replies to a single always-hot queue (`equal 1`) so it is drained continuously and the
    p50 SLO is not polluted by a ~10 ms "thinly-spread, rarely-polled" artefact.
  - **Firehose / throughput** (`max_outstanding == 0`): spread the RETA across **all** bound
    queues (`equal queue_count`) with per-queue counting. A single q0 worker (busy on the TX
    batch) drains only ~350 k resp/s while millions arrive, which produced the #15-P1 14×
    round-trip under-count; the spread + per-queue count makes round-trip track the server's
    real reply rate (matching the README).

  TX always spreads across all bound queues regardless. (RETA only, no channel reconfig,
  safe around a live zero-copy bind; best-effort, warns on failure.)
- **`XDP_USE_NEED_WAKEUP`** kick semantics so the driver is only signalled when it needs
  to be.
- **No real-time scheduling.** Workers run `SCHED_OTHER`; the kernel can always preempt
  them, so per-core softirqs (and the host) stay healthy under load.

Operational hardening (so a benchmark is repeatable without a setup ritual):

- **Stale-program auto-detach.** On startup the loader force-detaches any XDP program
  already bound to the interface — a previous run killed with `SIGKILL` never runs its
  `Drop`, and the leftover program otherwise wedges the next attach and silently breaks
  TX. Pure netlink, no dependency; the user never has to `ip link set <if> xdp off`.
- **Per-socket AF_XDP statistics.** `getsockopt(SOL_XDP, XDP_STATISTICS)` (kernel UAPI
  only — no bpftool/libbpf code) exposes `tx_invalid_descs`, fill/completion-ring state,
  etc., live per queue. These are valid in zero-copy, where `ethtool -S` *netdev*
  counters read a flat zero.
- **Wire-truth guard.** dnsmark reads the NIC PHY tx counter (`*_nic`) around the run and
  prints the PHY-confirmed egress next to the submitted-descriptor egress; if they
  diverge (PHY < 50 % of the reported egress) it **shouts a red WARNING** that the number
  is fictional — the figure is still printed, flagged as unreliable, not suppressed
  (`output/text.rs`). It never falls back to the
  netdev `tx_packets` counter, which counts *submissions*, not transmissions, under
  zero-copy — exactly the fiction the guard exists to catch. The sent counter itself is
  the **submitted**-descriptor count: the completion ring under-reports at
  multi-Mpps, so it is not used for throughput.
- **Auto warm-up.** The first seconds of a run (default 5 s, `DNSMARK_WARMUP`)
  are excluded from the measurement window, so XSK bind, ring fill and NIC ramp do not
  pollute the reported steady-state rate (`engine/mod.rs`).
- **CPU governor guard.** Every run — kernel-UDP and `--xdp` alike — pins every
  CPU to the `performance` governor for the run and restores it on exit
  (`governor.rs`) — DVFS is the #1 benchmark confounder on any transport, not just the
  XDP fast path, so the guard isn't scoped to `--xdp`. Best-effort: it no-ops silently
  without root/`cpufreq`.
- **Huge-page UMEM.** The UMEM is backed by 2 MiB huge pages when available,
  with a 4 KiB fallback (`transport/xdp/umem.rs`) — fewer dTLB misses at multi-Mpps.
- **802.1Q VLAN.** A target behind a VLAN sub-interface is handled automatically: the
  802.1Q id is read from the sub-interface (`DNSMARK_VLAN=<vid>` overrides it), one tag is
  baked into the frame template (the hot path stays copy+patch), and the AF_XDP socket binds
  the **physical parent** (AF_XDP zero-copy cannot bind a sub-interface) while the source
  IP/MAC come from the sub-interface. On RX both the XDP program and the parser accept a
  tagged or an untagged reply (rx-vlan-offload off or on). Measured at 100,000 q/s on an X710
  with the offload on and off (all but 6-7 of 300,000 queries completed), and at line rate
  against an AF_XDP target: 10.83 M q/s tagged on the wire (11.22 M untagged), 9.81 M q/s
  answered and completed either way.

On an Intel X520 (82599) this saturates a 10 GbE link; see
[benchmarking.md](benchmarking.md) for the throughput methodology (measured at NIC
counters, not at the application).

**Symmetric-transport rule.** `--xdp` is for benchmarking a server that is *itself*
AF_XDP, or for raw saturation. Comparing an XDP generator against a kernel server (or
vice-versa) compares two different datapaths and is not a fair latency measurement. The
default UDP path is the one to use for a fair kernel-vs-kernel comparison. See §7.

---

## 7. What a generator actually measures (and why the wire is the anchor)

A closed-loop generator's reported RTT is the **sum of three terms**:

```
reported RTT = server processing + network round-trip + generator client-side overhead
```

Only the first is a property of the server; the third belongs to the *tool* and differs
between any two generators, so two tools' **absolute** numbers differ even against the
same server — which is expected and is **not a defect in either**.

dnsmark therefore validates latency against the **wire** — a `tcpdump` capture on the
server, paired by DNS transaction id, which isolates the server's own term — rather than
against another tool. Across two rigs and both generator↔receiver directions the generator
always reports *more* than the wire (it never under-measures), dnsmark's light client path
sits close to the wire, and for a fixed generator the offset is stable across servers (so
server rankings are preserved). The full decomposition, numbers, and
reproduction commands are in **[benchmarking.md §7](benchmarking.md)**.

**Throughput has the same anchor: `server_rx_qps`.** The authoritative served rate is not
the generator's send counter but the egress NIC's hardware **rx** counter on the receiver
(`rx_packets` + ring-overflow drops) — `server_rx_qps`. That NIC-counter truth is the
reference for every throughput figure in this document; the generator's own RX drain (§5b)
is a lower bound, never the quoted number. This is why the two ramps report different
Capacity meanings (§5b): the kernel-UDP closed-loop knee is generator-recv
bound and is *not* `server_rx_qps`, so its label points to the open-loop
`dnsmark -s <ip> -Q 0 --max-outstanding 0` run — whose `Server throughput (NIC rx)` *is*
`server_rx_qps` — for the raw ceiling; the `--xdp` ramp, being a lossless open-loop firehose,
already reports the on-wire max directly.

### 7a. The generator effect — why one server yields four headline numbers (2026-07-03)

The point above is not academic. Run the **same server** under four different generators and
it reports four different "throughputs" — not because the server changed, but because each
generator imposes a different **load discipline** on it. The receiver's NIC tx counter
(`server_rx_qps`) is what makes those four numbers commensurable, and it is the only thing that
does.

The measurement below drives four servers — BIND9 9.x, Unbound 1.22, Runbound `xdp:no`, Runbound
`xdp:yes` — in **strict parity** (all four forward+cache to 1.1.1.1/8.8.8.8/9.9.9.9, DNSSEC off,
minimal-responses, a large cache pre-**warmed** with the 100k-domain corpus so every measured
query is a cache hit) across four generators of increasing load aggression, on a single-link Intel
X710 (i40e), 10 GbE DAC, generator = dual Xeon E5-2690 v2, receiver = Threadripper PRO 5995WX. Each
figure is the **receiver NIC tx_packets delta / 20 s** — the replies the server actually put on the
wire, the datapath- and tool-independent truth (dnsmark self-reports the same value as
`server_rx_qps`):

| Server              | dnsperf | dnsmark-udp | dnsmark-xdp | kxdpgun |
|---------------------|--------:|------------:|------------:|--------:|
| BIND9 9.x           |   711 k |     1.89 M  |      872 k  |  1.03 M |
| Unbound 1.22        |  1.55 M |     2.57 M  |     3.06 M  |  2.80 M |
| Runbound (xdp:no)   |  1.26 M |     3.40 M  |     6.81 M  |  5.50 M |
| Runbound (xdp:yes)  |  1.65 M |     5.27 M  |    12.5 M   | 10.1 M  |

Generators, in load-discipline order: **dnsperf** (`-c 500 -T 20 -q 100000`, closed-loop
kernel-UDP), **dnsmark-udp** (kernel firehose, `-Q 6M --max-outstanding 0`), **dnsmark-xdp**
(AF_XDP firehose, `--xdp -Q 13M --max-outstanding 0`), **kxdpgun 3.4.6**
(`-Q 13M`, AF_XDP). Read the table across a row and three things fall out:

- **The server ceiling ranking is unambiguous** (peak over generators): Runbound `xdp:yes`
  **12.5 M** > Runbound `xdp:no` **6.8 M** > Unbound **3.1 M** > BIND9 **1.9 M**. Runbound-xdp is
  ~6.6× BIND9, ~4.1× Unbound, and ~1.8× its own kernel mode — the AF_XDP fast path roughly
  **doubles** Runbound's own kernel-path throughput.
- **The open-loop AF_XDP generators drive a *robust* server hardest.** On the three servers that
  hold up under pressure (Unbound, both Runbounds), dnsmark-xdp is the strongest saturation
  generator and kxdpgun is close behind; both leave the closed-loop dnsperf and the gentler
  kernel-UDP firehose well below the server's real ceiling. dnsperf (closed-loop, latency-bounded)
  is *consistently the lowest* on every row — it is a latency tool, not a saturation tool, so it
  paces itself off the RTT and never offers enough load to find the wall.
- **BIND9 is the exception, and it is the whole point.** BIND9 does *not* peak under the 13 M XDP
  firehose — it **collapses**: 872 k (dnsmark-xdp) and 1.03 M (kxdpgun) versus **1.89 M** under the
  gentler kernel-UDP dnsmark. This is textbook **receiver livelock / overload**: at extreme
  ingress BIND9 burns all its CPU in softirq servicing the interrupt/receive storm and dropping
  frames, and ends up processing *less* than it does at a lower offered rate. Handed a firehose it
  cannot drink from, its served rate goes *down*. A benchmark that quoted BIND9's number under the
  hardest generator would report **872 k**; one that used the kernel-UDP firehose would report
  **1.89 M** — a ~2× swing on the identical server and cache, decided entirely by how hard the
  generator pushed.

That last row is exactly why **the generator's headline number is not the server's throughput** —
it is a joint property of the server *and* the generator's load discipline. The only figure that
survives the swap between all four tools is the one taken off the wire at the receiver:
`server_rx_qps` = receiver NIC tx / interval. It counts the replies that physically left the
server regardless of which datapath (kernel or XDP) or which tool produced them, so it is the sole
cross-generator/cross-tool comparable truth — and the reason every throughput figure in this
document is anchored to it rather than to any generator's send counter.

**Caveats, stated honestly.** These are **single 20 s runs**, not averaged — expect ±10–15 %
run-to-run. Line rate is **reply-size dependent** (§7): the single-link packet ceiling for a
given NIC scales with the average on-wire reply size, so a warm that produces a *smaller*
average reply raises the packet ceiling accordingly — the Runbound `xdp:yes` **12.5 M** is still
the honest receiver-NIC-tx count, just at a smaller average reply size than the ~100 B figure
§7's ceiling assumes. All four columns are the receiver-NIC-tx truth; nothing here is a generator
self-report.

**Line-rate awareness (`--json`) — is the run wire-bound or is there
headroom?** At multi-Mpps the honest next question is *what* is the wall. dnsmark answers
it from its **own** hardware observations, building directly on `server_rx_qps`: it divides
the authoritative served rate by the line-rate ceiling implied by the average on-wire reply
size (the egress NIC's `rx_bytes/rx_packets`) and the egress-NIC link speed, and reports the
result as a **% of line rate** with a verdict:

- **wire-bound** (`server_rx_qps` ≥ 90 % of line rate) — the Ethernet link is the limit;
- **link-headroom** (< 90 %) — the wall is the server or the generator, *not* the wire.

This needs no receiver-side reading beyond the NIC counter already at the heart of
`server_rx_qps`, and it works identically in AF_XDP and kernel-UDP mode.

> **The line-rate verdict is emitted for fixed/flood runs only, never in `--ramp`.**
> In a fixed or flood run `server_rx_qps` reflects one steady window, so the
> % of line rate is meaningful. In `--ramp` the same counter spans the whole ramp-up and
> its average sits far below the peak — a line-rate % there would contradict the DSD's own
> "Capacity" summary. In `--ramp` the DSD Capacity / Within SLO / Knee bracket (§5b) *is*
> the throughput answer; the line-rate line is suppressed.

The finding it surfaces is structural: on a 10 GbE link, DNS at multi-Mpps is **line-rate
bound**. For ~100 B replies the packet ceiling is reached well before the CPU or the PCIe
bus is — an x8 Gen3 slot carries several times the 10 G link's bandwidth, and a single
physical core building minimal DNS frames already emits fast enough to fill the wire. The
consequence for the datapath discussion above: a **single core can saturate a 10 G NIC in
both directions** (TX *and* RX-count), so a 1-core unified worker and a 2-core TX/RX split
reach the **same** wire-bound throughput. The wire is the wall, not the CPU and not PCIe.
This is also why the auto warm-up default is **5 s**: the reported rate is read
at steady state, after the link has settled at its ceiling.

**`--wire-latency` (built-in wire anchor).** Rather than only validating against
an external `tcpdump`, dnsmark can read the wire stamps itself: a serial-ping-pong mode that
takes kernel **SO_TIMESTAMPING** TX+RX timestamps and reports the round-trip with the
**generator's userspace/socket overhead excluded** — and, being serial, free of the open-loop
queuing that inflates
throughput-mode latency. It reports server + network (the generator cannot isolate the
server's own term — that still needs a capture *on the server*), but it removes the tool's
third term, so the reported round-trip sits below the userspace serial RTT by the amount of
that excluded socket/userspace overhead.

The practical rules that follow:

- never quote a generator's absolute latency as "the server's latency";
- compare servers with **one fixed generator on one rig**;
- cite the **wire** for the server's own contribution.

---

## 8. Output

Every run produces the same underlying measurements, exposed through four outputs — a live
**TUI**, **JSON** (`--json`, for CI/automation), **CSV** (`--csv`), and **plain text**. The
**JSON is the complete reference output**; the TUI and CSV are partial views (the TUI omits
min/avg/max, the NIC-rate lines and the line-rate verdict; the CSV omits the send / NIC-rx /
wire rates, the line-rate line and the in-flight depth). The plain-text report (header
`DNS Performance Testing Tool — dnsmark 1.0.2`) prints the parameters, then the
statistics (queries sent/completed/lost + response-code breakdown), then the throughput
block in this fixed order:

```
Send throughput (egress):  <N> qps        ← matches rx_packets on the receiver NIC
Wire egress (NIC PHY):     <N> qps  (confirmed transmitted)      [XDP only]
Round-trip completed:      <N> qps  (<P>% of egress, userspace)
Server throughput (NIC rx):  <N> qps  (authoritative — replies on the wire)
Line rate:                 <P>% of <G> Gb/s wire  (<B> B replies, ceiling <N> M/s)
  → WIRE-BOUND: …    or    → link has headroom: …               [fixed/flood only]
```

followed by latency min/avg/p50/p95/p99/p999/max and the run time. (In an XDP firehose,
`-Q 0 --max-outstanding 0`, latency is not sampled and those lines read `0.000 ms`; the
`Line rate` line and its verdict appear in fixed/flood runs only, never in `--ramp`.) The
JSON schema is stable and is the recommended interface for automated comparison.

The JSON also carries a **`host`** object — the generator's CPU model, physical/logical
core counts, NUMA nodes, memory, and the egress NIC (driver, link speed, NUMA node) — so a
result records the rig it was produced on, and a **`notes`** array. `notes` currently carries
the line-rate verdict's explanation (§7) and is the extensible slot for such flags. A one-line
host banner is printed at startup.

The report also carries the **line-rate verdict** (§7). The text report prints
a `Line rate: X% of Y Gb/s wire (Z B replies, ceiling N M/s)` line followed by a
`-> WIRE-BOUND: …` or `-> link has headroom: …` verdict, and `--json` adds a **`line_rate`**
object — `{rate_qps, avg_reply_bytes, link_mbps, line_rate_pps, percent_of_line, verdict}` —
plus an explanatory entry in `notes`. It is computed entirely from `server_rx_qps` and the
egress NIC counters, so it appears in both AF_XDP and kernel-UDP runs with no receiver-side
reading. It is emitted for **fixed/flood runs only** — in `--ramp` the
`server_rx_qps` average spans the whole ramp-up and would contradict the DSD Capacity
summary, so the line-rate line is suppressed and the JSON `line_rate` is `null`, with the DSD Capacity /
Within SLO / Knee bracket (§5b) is the throughput answer instead.

---

## 9. Reproducibility and limitations

- **Reproduce, don't quote.** Absolute latencies are rig-dependent. The commands in
  benchmarking.md let you re-derive every number on your own hardware.
- **One static binary.** dnsmark builds as a static musl binary with no runtime
  dependencies, so the *generator* is the same artefact across machines.
- **Synthetic workload.** A single static record with recursion off isolates a server's
  data plane; it is not a recursive-resolver or cache-miss workload.
- **txid pairing.** The wire-capture method pairs by the 16-bit DNS id, which recycles at
  high QPS; anchor the wire on **p50** (robust) — each tool's own tail is matched by
  internal per-query state and is reliable.
- **AF_XDP needs a physical NIC.** It cannot bind a bond/bridge/veth; it requires
  `CAP_NET_RAW`/`CAP_BPF` (or root) and flow control disabled on the sender to reach line
  rate (see benchmarking.md). A VLAN sub-interface is handled by binding its physical
  parent and injecting the tag (automatic; `DNSMARK_VLAN` overrides — see §6).

### Known caveats (write them down rather than hide them)

- **In-flight table sizing and id-reuse accounting.** Each UDP worker's in-flight table is
  a **65 536-slot array direct-indexed by the 16-bit DNS id** — the id *is* the slot index,
  so two *distinct* ids never collide (`Vec<u64>` in the closed-loop unified worker, a
  `Box<[AtomicU64]>` `SharedInFlight` in the flood TX/RX split). In **controlled-rate** mode
  the outstanding gate holds far fewer than 65 536 queries live at once, so an id is never
  reused while its query is still in flight — zero aliasing. In **flood/unlimited** mode
  (`--max-outstanding 0`) ids are issued sequentially and wrap every 65 536 sends, so at
  offered rate *R* an id is reused after ≈ `65536 / R`: a reply slower than that arrives
  after its slot has already been overwritten by the reused id's fresh send, so it can no
  longer be matched to its original query. Such unmatched queries are cleared by the 10 ms
  **timeout sweep** (by age) and counted as **timeouts** in `queries_lost`, never as latency
  samples. Quote latency from **controlled-rate** runs.
- **Flood mode bounds the latency window (read p99 with the loss rate).** A consequence of
  the above: at offered rate *R*, an id is reused after ≈ `65536 / R`, so a response slower
  than that returns to a slot already overwritten by the reused id and is counted as a
  *loss* (e.g. a 65 536-slot table at R = 10 M qps bounds the matchable window to ≈ 6.5 ms).
  In **flood** the latency histogram therefore holds only the responses that
  came back *within* that window — its p99 is the latency of the queries that **made it
  back**, and is optimistic if read without the loss rate. This is not hidden data (the
  slow ones are losses, reported in `queries_lost`), but it means **p99 in flood must be
  read together with loss%** — and for any latency figure you should use a controlled rate,
  where there is no reuse and loss ≈ 0.
- **`--compare` runs both sides at once.** Each side gets half of the usable cores, and
  with `--xdp` half of the NIC-local cores when both NICs sit on the same NUMA node. On the
  kernel path the two sides still share the softirq work of both NICs, so each side reads
  lower than the same target measured alone (X710 pair on one node: 1.2 to 1.6 M q/s per
  side against 2.1 M alone on the same 8 threads). For saturation figures, run each server
  separately on the same rig. `--compare --json` prints one document, `primary` and
  `secondary`.
- **`--ramp` steps are short windows.** The dichotomic phase (§5b) narrows the bracket
  to within 5 %, so the coarse-resolution caveat of a pure doubling ramp no longer
  applies — but each step's verdict is the p50-vs-SLO test over that step's own 4 s
  paced window, so an effect slower than a step (cache pollution, thermal throttling)
  can pass a step it would fail at steady state. Confirm a published figure with a
  fixed-rate run at the reported maximum.
- **IPv6 targets: kernel transports only, and without NIC placement.** Kernel UDP, TCP and
  DoT reach an IPv6 target; `--xdp` builds IPv4 frames and refuses one. The interface lookup
  reads the IPv4 route table, so for an IPv6 target the NUMA confinement, the interrupt
  placement and the NIC counters are skipped (a warning says so once).
- **The XDP capability probe is advisory.** A successful `AF_XDP` socket open means the
  kernel supports the family, not that attach will succeed (containers, missing BPF
  privileges, virtual interfaces). If the attach fails, an `--xdp` run stops with the error
  (there is no fallback to the kernel path); treat the capability flag as a hint.
- **Multi-NIC aggregate percentiles.** With several NICs (`-s` repeated), the aggregate
  latency percentiles are the **worst NIC's** value, not a true cross-NIC percentile —
  percentiles cannot be averaged. This is conservative and *surfaces* a slow NIC rather
  than hiding it behind a weighted average; use `--nic-stats` for per-NIC percentiles.
  (Aggregate throughput, mean, min and max are exact.)
- **`--wire-latency` uses the stamps the driver gives.** A round trip is computed between two
  stamps of the same clock: raw hardware when the NIC stamps both directions, software
  (driver-level) otherwise - i40e hardware-stamps PTP only, so on X710 it is software. The
  output says which. Each reply is paired with its own query by DNS id; late replies are
  discarded and counted.
- **AF_XDP receives replies from port 53 only** (the XDP program filters on it): `--xdp` with
  another `-p` is refused.
- **After an AF_XDP run dnsmark waits for the link.** Detaching restarts the NIC's queues
  and for 0.1 to 0.5 s the target cannot be reached over kernel UDP; dnsmark probes it and
  returns once it answers (up to 1.5 s), so that a command chained behind starts on a
  working link.
- **Test scope.** Unit tests cover wire assembly, flood-mode eviction, the ramp, multi-NIC
  aggregation, the stream (TCP/DoT) reply matching and the wire-latency pairing. The
  integration tests (`tests/integration.rs`) need a live DNS server and are `#[ignore]` by
  default: `DNSMARK_TEST_SERVER=<ip> cargo test --test integration -- --ignored
  --test-threads 1` (`DNSMARK_TEST_SERVER2` for the multi-NIC test, `DNSMARK_BIN` to run a
  binary built elsewhere). The XDP loader/UMEM/socket layer has no unit coverage - validate
  it on real hardware.

---

## 10. The hot-path copy — why it is plain `copy_from_slice`

`write_with_index()` (`query/wire.rs`) assembles each DNS query frame by copying a
pre-built wire template (30–60 bytes) into the send buffer and patching 2 bytes (the
transaction ID). A hand-written, runtime-dispatched SIMD copy (AVX2 32 B/iter → SSE2
16 B/iter) was evaluated against the standard library's `copy_from_slice`, both in an
isolated criterion microbench and in an end-to-end paired A/B against the same receiver.

### Why `copy_from_slice`

At these template sizes (< 64 bytes) the compiler-generated `copy_from_slice` under `-O3`
— which emits `vmovdqu` + `vmovq` automatically, without a function-call boundary — is as
fast as or **faster than** the hand-written AVX2 loop. The loop's overhead comes from the
call boundary, the branch on `len >= 32`, and the loop counter, all absent in the inlined
scalar path. And even that copy-level difference is sub-nanosecond per op — completely
masked end-to-end by the `send()` syscall (single-digit µs) and the network RTT, so the
choice of copy is invisible in qps and p50.

### Decision

Because `copy_from_slice` is **as fast as or faster than** the hand-written SIMD at these
sizes — and is simpler, `unsafe`-free, and one fewer thing to audit — the hot-path copy
uses `copy_from_slice`, and the hand-rolled AVX2/SSE2 memcpy has been **removed**.
CPU-tier detection is kept only for the startup banner. dnsmark claims **no**
SIMD-driven speedup anywhere — the copy is an implementation detail, not a feature. If
profiling on a 25/100 G NIC ever puts the copy on the critical path, the correct fix is to
eliminate the copy entirely (zero-copy UMEM frames reuse the template in-place), not to
re-introduce a hand-rolled loop.

---

*This document describes the implementation as of v1.0 (2026-07-03). Mechanisms are
referenced to their source files so the description can be checked against the code
rather than taken on trust.*
