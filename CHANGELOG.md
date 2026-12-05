# Changelog

## [1.0.5] - 2026-11-22

One new option, `--edns`, and nothing else changed: without it every query is byte for byte
what 1.0.4 sent, so every figure measured before stays comparable.

### EDNS(0) queries

Every query dnsmark put on the wire had `ARCOUNT = 0` and no OPT RR, on every transport. Real
resolver traffic is overwhelmingly EDNS (RFC 6891), and a server's answer path is not the same
code with and without it: a cache that stores one canonical answer has to add or remove that
OPT depending on what the client sent. That half of a server's hit path could not be reached by
the only line-rate generator on the bench at all, so a server-side choice that only shows up
under EDNS traffic could not be measured. `dnsperf -e` does send EDNS, but it is a kernel-socket
generator: against an AF_XDP server it offers ~2 M q/s instead of ~21 M, and the server's
workers then spend most of their instructions in an empty poll loop.

`--edns [BUFSIZE]` sets `ARCOUNT = 1` and appends a minimal OPT RR advertising BUFSIZE (default
1232, RFC 9715 section 4), DO bit clear, on the pre-built UDP / AF_XDP template and on the
TCP / DoT / DoQ / `--wire-latency` builder alike. A bufsize under 512 is refused instead of
being silently raised (RFC 6891 section 6.2.3). The `--random` in-place name rewrite is
unaffected: the OPT RR sits behind the question, so that offset does not move.

Witness, the first query of two otherwise identical runs, captured by a UDP listener:

```
without --edns   len=28  header=38 bc 01 00 00 01 00 00 00 00 00 00
with --edns      len=40  header=41 87 01 00 00 01 00 00 00 00 00 01
                 tail11=00 00 29 04 d0 00 00 00 00 00 00
```

And against a real server: an AF_XDP Runbound on the X710 pair answered the EDNS firehose with
a mean reply size of 98 bytes on the wire, against the 87.8 bytes recorded for the same corpus
without EDNS, over 61 670 855 packets.

### Fixed

- `cargo clippy --all-targets --all-features -- -D warnings`, the CI command, failed on a
  `needless_bool` in `is_virtual_interface` with clippy 1.100 (#35). Same behaviour, one
  expression.

## [1.0.4] - 2026-11-19

A cleanup pass: dead code, one memory-fence order that was wrong, and work the hot paths paid
without reading it. Three read-only audits (one per zone) plus clippy's `perf` and `nursery`
lints, which CI does not run. **No performance figure is claimed here**: nothing measured in a
shared container would mean anything, and the costs that need the X710 pair to judge are left
alone and listed in #31.

### The one that is a correctness fix: AF_XDP ring fences

`dequeue_all` and `consume_rx` took their acquire fence **before** loading the producer index,
which orders nothing about that load. On a weakly ordered CPU the descriptor loads can be
satisfied before the index arrives, so a worker can read a slot the kernel has not written yet.
The index is loaded first now, then the fence, then the slots; and the consumer index is
published behind a release fence, so a slot is not handed back while its load is still in
flight. x86 never reorders load-load, which is why this never showed on the bench — **aarch64
is a published target** (Graviton, Raspberry Pi, both musl and gnu) and does reorder. On x86
these are compiler fences: no instruction added. `needs_wakeup` had the same inverted fence,
and the composite volatile store of a descriptor now says what actually makes it safe: the
release fence that publishes the index.

### Dead code

- `ramp::advance` returned a third value, a "max sustainable qps", that all five callers
  dropped. The figure the report uses is the peak served, which the engine tracks itself, and
  the knee's bounds come from `bracket()`.
- `PartialEq` on `ramp::Phase`, never compared; `#[allow(unused_mut)]` in the engine, masking
  nothing; `OUTER_HDR` is `#[cfg(test)]` rather than `#[allow(dead_code)]`.
- `SharedInFlight::sweep` returned a count its only caller discarded on purpose — the
  signature says so now, and the reason stays in the comment.
- A whole `RampController` was built and thrown away to read `START_QPS`, and the `false` it
  was given was not the run's `use_xdp`, which read like a decision.

### Work that was paid and never used

- The AF_XDP loop read the clock on every pass for a branch only worker 0 of a closed loop
  enters: every other worker, and every firehose run, paid a `clock_gettime` per iteration for
  a value nothing read.
- `write_header` computed the IPv4 total length before the IPv6 early return.
- The kernel TX loop re-posted `msg_iov` and `msg_iovlen` for all 64 messages of every batch,
  although they are set once where the messages are built and nothing moves them.
- `SegmentedSend::send` zeroed a kilobyte of stack per batch for scratch that now lives in the
  struct.
- **TCP, DoT and DoQ built each query in a buffer of its own, then copied it behind its 2-byte
  length prefix.** `dns::build_query_into` appends into a buffer that already holds the prefix:
  one allocation and one copy per query gone, same bytes on the wire.
- The send interval was recomputed — a float division and a `Duration` build — on every pass of
  the stream and DoQ loops, although it only changes when the rate does.
- The UDP receive path re-read the DNS id although `parse_response` had just returned it,
  behind a `len >= 2` test that cannot be false.
- The dashboard painted under `--json`: its screen was thrown away before the document was
  printed, and it took a full snapshot — both mutexes, five quantiles — every second to do it.

### Release binaries, which 1.0.2 and 1.0.3 did not have

v1.0 and v1.0.1 shipped four binaries and SHA256SUMS, built by hand on the self-hosted runner;
the two releases after them shipped none, because nothing automated it. `.gitea/workflows/release.yml`
now builds the four targets from a `vX.Y.Z` tag, packages them under the names the README tells
people to download, writes SHA256SUMS and a CycloneDX SBOM, and uploads them to the Gitea
release through its own API. Signatures stay opt-in behind the `MINISIGN_SECRET` secret: without
it, SHA256SUMS ships unsigned and says so.

### Witnesses

All container-local, against a local Runbound, and they establish that the paths still work —
not that they are faster:

```
udp  -c 8 -l 4        6,604,551 sent / 6,604,551 completed / 0 lost
tcp  -c 4 -l 4          193,448 sent /   193,448 completed / 0 lost
dot  -c 4 -l 4          193,890 sent /   193,890 completed / 0 lost
doq  -c 4 -l 4          516,220 sent /   516,220 completed / 0 lost
-Q 20000 -c 8 -l 4       79,992 sent in 4 s = 19,998 q/s offered
--ramp                   bisection converged, bracket [1,600,000 ; 1,650,000] q/s (+/-1.6 %)
```

No counter skew in any of them. Tests: 125 unit, 8 integration (ignored without a live server);
clippy clean with and without `xdp`; `cargo machete`: no unused dependency.

## [1.0.3] - 2026-11-18

Everything here was established in a container or by unit test. No figure in this section
comes from the X710 bench, and what needs it is named as such.

### IPv6 (#28)

The kernel transport over IPv6 was already fixed before the issue was written: the
`Address family not supported by protocol` of the report comes from a pre-flight probe that
bound an IPv4 wildcard (`7657d48:src/engine/mod.rs:163`), replaced by `wildcard_for` on
2026-11-14. Witness on this release, against a local IPv6 DNS responder:

```
dnsmark -s ::1 -p 5355 -c 4 -l 3
  428,699 sent | 428,699 completed (100.00%) | 0 lost | NOERROR 100% | 142,819 qps
```

New here: **`--xdp` builds IPv6 frames.** Ethernet(+802.1Q)+IPv6+UDP, EtherType 0x86DD, next
header 17, hop limit 64, and the UDP checksum computed for every frame, because zero is
forbidden over IPv6 (RFC 8200 8.1) and AF_XDP has no checksum offload. The pseudo-header and
both ports are summed once into the template; the hot path adds the two length fields and the
payload, and the RSS source-port rewrite fixes the checksum incrementally (RFC 1624) instead
of summing the payload twice. A v6 frame therefore costs more to build than a v4 one: the run
says so, and the two should not be compared. The peer's MAC comes from `ip -6 neigh` (IPv6 has
no `/proc/net/arp`), with the kernel doing the discovery as it does ARP; the source address is
picked in the target's scope; the interface is the one holding an address in the target's
prefix, not the default route. **An IPv6 AF_XDP run on the wire is not measured**: AF_XDP does
not load in LXC, so that is HORS_LXC and waits for the X710 pair.

### The third pass of the audit (#26), and what the VLAN path hid (#29)

- **A NIC gets its own RSS table back.** `--xdp` rewrote the indirection table and restored
  `ethtool -X <if> default` on exit, which is wrong on any host whose table was set
  deliberately. The table is now read before the first rewrite and written back
  (ETHTOOL_SRSSH); the driver default stays the fallback, with a warning.
- **RSS is steered after the workers are up, across the queues that have one.** It was set
  from the queue count before a loop that stops when the NUMA node's cores are spent, so
  replies landed on queues no worker drained - dropped by the NIC, read as server loss.
- **A VLAN sub-interface used without its physical parent says so** (#29). Without both the
  VLAN id and the parent, the datapath stays on the sub-interface: one rx queue, one worker,
  zero-copy refused, generic XDP. That is the shape of the 1.46 M q/s in the issue, and it
  used to happen in silence. The fallback from native to generic XDP is reported too.
- **`force_detach` says what it removes** from the interface's XDP hook, ours or not.
- **A socket error is consumed and counted once** (U14): `poll` reports POLLERR whether or not
  it was asked for, and the receive loop skipped the fd without reading it. The 100 % CPU the
  finding describes is NOT reproduced - the send path shares the fd and takes the error first
  (4 % CPU over 3 s against a dead port, before and after).
- **auto-NUMA reports what it actually set**: the results of `sched_setaffinity` and
  `set_mempolicy` were dropped and the line said "confined" either way.
- **A driver's own interrupt vector is no longer taken for a receive queue** (U17).
- **`--wire-latency` honours `-t`** instead of capping each sample's wait at 250 ms, and drops
  a backlog over 100 ms rather than firing samples back to back.
- **The host banner separates the host from the run**: `(64 cores, 8 NUMA node(s)) | this run:
  4 logical CPU(s) on 4 core(s)` under `taskset -c 0-3`.
- **A run that completed nothing exits 2.** Every connection refused used to exit 0, so a
  wrapper script read it as a successful bench.
- A NUMA node past the cursor table is named instead of silently sharing another node's cores.

### What is still open, and where

The audit items that need the X710 pair, the hot-path costs that cannot be judged without it,
`// SAFETY:` on the AF_XDP blocks, the ramp curve in `--json`, the secondary side of
`--compare`, and the multi-NIC merge are carried in a successor issue rather than closed
quietly here.

Tests: 125 unit, 8 integration (ignored without a live server); `cargo clippy --all-targets
-- -D warnings` clean with and without the `xdp` feature.

## [1.0.2] - 2026-11-18

Everything below was measured on a Threadripper PRO 5995WX. The kernel-UDP and AF_XDP figures
come from two X710 ports back to back with Runbound as target; the DoQ figures come from a
container where the generator and the target share 16 cores, which is said again where they
appear.

### DNS over QUIC (#30)

`--protocol doq`: DNS over QUIC (RFC 9250), one query per bidirectional stream, ALPN `doq`,
port 853 by default. `-c` is the number of QUIC connections, `--max-outstanding` the streams a
connection carries at a time; the report, `--json` and the percentiles are those of every
other transport. `--tls-insecure` covers it too.

One difference from the other transports, and it is in the latency: the clock starts before
the stream is opened, so when the target grants fewer concurrent streams than the window, the
wait for stream credit sits inside the figure. A query that never got a stream before `-t` ran
out counts as an error and not as a timeout, because the target never saw it, and the run says
how many.

The stack is `quinn` 0.11 over the `rustls` 0.23 already linked for DoT - the stack Runbound
serves DoQ with. A new dependency, and deliberately that one: a measurement then shows the
server's datapath rather than the difference between two QUIC implementations.

Witnesses, with the generator and the target (Runbound 0.9.6 built with `--features doq`)
sharing one container's 16 cores, so these are the cost of the path and not a server capacity:

20 s runs, default window, DoT on the same target in the same conditions - so the two can be
compared with each other, and with nothing else:

| run | q/s | p50 | p99 |
|---|---|---|---|
| DoQ, 8 connections | 308,139 | 1.926 ms | 7.575 ms |
| DoT, 8 connections | 638,763 | 0.802 ms | 10.895 ms |
| DoQ, 16 connections | 284,776 | 4.019 ms | 15.879 ms |
| DoT, 16 connections | 1,116,460 | 1.239 ms | 4.711 ms |
| DoQ, 4 connections, 1024 streams each | 174,208 | 16.415 ms | 102.591 ms |
| DoQ, 1 connection, 1 stream at a time | 7,036 | 0.125 ms | - |
| DoQ, `-Q 5000`, 8 connections | 5,006 offered | 0.195 ms | - |

A DoQ query costs about twice a DoT query at 8 connections here, and 16 connections make it
slower where DoT gets faster. How much of that is RFC 9250, how much the target's QUIC crypto
competing with the generator for the same 16 cores, and how much quinn, this bench cannot
say - which is what the two-machine step is for. The earlier figures in this section's first
draft (398,417 DoQ at 16 connections against 531,937 DoT at 4) compared two different
concurrencies and are withdrawn.

Loss in these runs is one query per connection (8 at `-c 8`, 16 at `-c 16`, measured;
mechanism deduced): the query still in flight when the counters are read. It is reported as
loss, never as a timeout. Interrupted with SIGINT after 9 s: 1,541,584 sent, 1,541,568
completed, 16 lost, 0 timed out.

Without `--tls-insecure` against a self-signed target nothing is sent, and one error is
counted per handshake attempt - so that figure grows with `-l` and is not a property of the
target; the message names the certificate. The run ends with what the QUIC layer did:
connections established, connections the target or the network ended, queries that never got
a stream, queries the end of the run cut short, and whether 0-RTT was used (it is not:
dnsmark does not resume a session).

Not yet measured, and it is the point of the exercise: DoQ over the wire. That needs the
generator and the target on two machines, which is a separate step.

What this generator does not do yet: no EDNS0/OPT in its queries, so no DoQ padding either;
and the QUIC counters are process-wide, so a `--compare` run adds both targets up in one line.

### What a counter-review of the DoQ branch found, and what it changed (#30)

A fresh agent that had not seen the work read the commit against `main`. Eight of its findings
were real and are fixed here; two of them were in code this release had claimed as fixed.

- **The drain of a DoQ connection could restart for ever.** The end of the one-second grace
  was measured from the current loop iteration, so every arriving reply began it again.
- **Queries still inside `-t` when the run ended were called timeouts** - the very defect the
  stream fix (S16 below) claimed to have removed, left in place for DoQ. They are loss now,
  and the report says how many.
- **Replies that had already come back were thrown away and counted as errors.** A finished
  task still counts in `JoinSet::len` and `abort_all` does not cancel it, so when a connection
  ended, answers that were in hand were discarded - which lost their latency samples too, the
  slowest ones first.
- **Waiting for the target's stream credit was blamed on the target**: a query that never got
  a stream was counted as sent and then as a timeout. It is now an error, named in the report,
  with a warning that points at `--max-outstanding`.
- **A target that accepted connections and closed them without answering was handshaked again
  at the speed of the RTT**, in silence. There is a back-off now, as on a failed handshake.
- **`endpoint.wait_idle()` had no bound** and the signal handlers are gone by then: a
  CONNECTION_CLOSE that was never acknowledged could hold the run open with only SIGKILL left.
- **Frames RFC 9250 forbids were accepted or misfiled**: a second answer on one stream was
  ignored silently, a frame longer than a DNS message counted as a connection error, and the
  answer's id was not checked against the query's 0. Four tests cover the rules.
- **An empty core pool spawned no AF_XDP worker at all**, with no message (#27 fallout): the
  run ended with zero queries. It runs unpinned and says so.

What it found and this release does not fix: `in_flight` is read when the window opens while
`sent` and `completed` are folded every 10 ms, so the three disagree by up to one fold. The
residue is no longer hidden - when `completed` lands above `sent` the report prints the skew
instead of saturating loss to 0 - but it is not gone.

### Audit, second pass (#26)

- **The measurement window now carries what a stream transport has in flight.** TCP, DoT and
  DoQ counted `completed` against a `sent` that had been zeroed under their in-flight queries:
  every run reported 100.0 to 100.2 % completion and hid that much real loss. They count their
  in-flight queries themselves, because a connection that dies counts its queries as errors
  and the derivation the UDP loop uses would miss them.
- **A stream run no longer calls a slow reply a timeout** (#26, S16). What is still in flight
  when the one-second grace period ends is lost, but only a query past its own `-t` deadline
  is counted as timed out: with `-t 3000` a target slower than a second looked as though it
  had stopped answering. TCP and DoT here; DoQ needed the second pass above.
- **An open loop no longer counts its latency samples as timeouts** (#26, U7): a reply that
  came back after 200 ms was both a timeout and a completion. Loss in an open loop is
  `sent - completed`, nothing else - and with that, `timeouts` is 0 by construction in an
  open-loop UDP run that tracks latency, where 1.0.1 printed a number.
- **`--xdp` keeps its workers inside the affinity mask** (#27). The AF_XDP path chose its
  cores from the whole machine: `taskset -c 48-63 dnsmark --xdp` pinned workers to the NIC's
  node whatever the mask said. When the mask holds no core of the NIC's node, the run says so
  instead of leaving the mask.
- **A clamped socket buffer is reported**: the kernel grants `net.core.rmem_max`, not the
  8 MiB asked for, and the replies it then drops were reported as loss with no cause.


### Receive placement, queue count, AF_XDP latency samples (#25, #26)

Same bench, 16 queues, median of 3, M q/s (`164d2ed` is the audit below):

| clients | `e32c923` | `164d2ed` | now | dnsperf 2.14 |
|---|---|---|---|---|
| 8 | 2.40 | 2.44 | 3.38 | 1.92 |
| 16 | 4.00 | 4.89 | 6.73 | 2.07 |
| 32 | 4.48 | 7.12 | 8.27 | 1.99 |
| 64 | 4.29 | 6.93 | 8.36 | 2.03 |
| 128 | 4.26 | 7.03 | 8.03 | 1.98 |
| 256 | 4.10 | 6.64 | 7.55 | 1.91 |
| `-c` not given | 3.71 | 6.79 | 8.40 | |

Lost queries: 0 in the 21 runs of the "now" column (up to 4,565 per run at `164d2ed`).

- **Each client is bound to a source port whose replies arrive on the NIC queue of its own
  worker core** (RSS hash read from the NIC, nothing written). Part of the placement that
  `--no-irq-steering` turns off.
- **`--nic-queues N|auto`**: set the NIC's queue count for the run and put it back, with the
  RSS table when that had to be replaced. From a NIC left at 8 queues: 4.0 M q/s without,
  8.2-8.3 M with. The run does not return before the link answers again (a kernel run
  chained behind the first version of it completed 0 of 3,200 queries).
- **A start-up note when the RSS table feeds only some of the queues** (a table set by hand
  survives a change of the queue count: 16 queues behaving as 8, 4.4 M q/s). This is what
  the unexplained 4.3 M q/s series of the audit was.
- **AF_XDP `--ramp`: a latency sample is keyed on (DNS id, source port)**, not on the id
  alone. A worker reuses an id every `65536 / workers` queries, so a reply slower than that
  period was timed against a later query. A sample now waits for its own reply, up to
  200 ms - the longest round trip a ramp records, as on the kernel open-loop path. Steps
  offered above what a 10 G link carries (11.2 / 10.4 / 10.0 M q/s, 9.82 M served) reported
  p50 1.74 / 0.83 / 1.30 ms; they report 13.46 / 13.44 / 13.44 ms, and "Within SLO" is now
  9.60 M q/s where it repeated the Capacity. The samples are no longer reported as
  timeouts either (292 "timed out" on a ramp -> none).
- **AF_XDP `-Q`: tokens are spent by what was submitted**, not by what was allowed (a pass
  that could send nothing lost them).
- **AF_XDP: a start-up note when `--max-outstanding` exceeds `65536 / workers`** (the ids of
  one worker; the window is shared, so a worker holding more than that reuses pending ids,
  each counted as a timeout). An `--xdp` start-up error no longer returns before the link
  answers again (a kernel run chained behind it completed 0 of 3,200 queries).

### Audit of 2026-11-14 (#26, #25)

Same bench as below (5995WX, two X710 back to back, Runbound AF_XDP as target, generator on
16 cores, 16 NIC queues, 5 s, median of 3, M q/s; `e32c923` is the tree before this pass):

| clients | `e32c923` | now | dnsperf 2.14 |
|---|---|---|---|
| 8 | 2.40 | 2.44 | 1.85 |
| 16 | 4.00 | 4.89 | 2.07 |
| 32 | 4.48 | 7.12 | 2.04 |
| 64 | 4.29 | 6.93 | 2.04 |
| 128 | 4.26 | 7.03 | 2.00 |
| 256 | 4.10 | 6.64 | 1.89 |
| `-c` not given | 3.71 | 6.79 | |

With 8 queues for the 16 cores: 2.82 -> 3.77 at 16 clients, 3.76 -> 3.93 at 64, 3.78 -> 3.75
at 256 (the receive side is the limit there). `--ramp`, kernel UDP, default options:
Capacity 2.06 M -> 4.24 M q/s with 16 clients, 6.76 M with 64.

#### Changed
- **Kernel UDP sends runs of equal-length queries as one segmented send** (UDP GSO;
  `--no-gso` to opt out). Same datagrams on the wire. The corpus is grouped by length inside
  blocks of 4096 queries, so queries leave within 4096 positions of their place in the file,
  not strictly in order.
- **Each worker core is mapped to the transmit queue on its own core** (XPS) when the queue
  interrupts are moved; `--no-irq-steering` leaves both alone. Put back at the end.
- **Default `-c` on kernel UDP is 4 per usable physical core** (was 1). TCP / DoT: unchanged.
- **`--ramp` on kernel UDP uses the same in-flight window as a fixed run** (was 32 per
  client), and paced sends are batched (they were one `send` per query): `-Q 5000000 -c 64`
  4.46 M q/s -> 4.90 M.
- **`--protocol dot` defaults to port 853.**
- JSON of a ramp: `qps_cap` and `duration_secs` are `null` (they held `-Q` and a 30 s default
  that a ramp does not use). The ramp window change also applies to TCP / DoT ramps.
- **Refused instead of ignored or misread:** `--xdp` with TCP/DoT, `--tls-insecure` without
  DoT, an unknown `--random-type`, `--random` with `-d`, `-l 0`, `-t 0`, `--max-outstanding`
  above 65,535, `--ramp` with `-Q`, `--compare` with several `-s` or with the `-s` target
  itself, `--compare --xdp` on one interface, `--wire-latency` with the modes it ignored; in a
  query file, an unknown record type (it was sent as A), a name over 255 octets; a client
  socket that cannot be opened (the run went on with fewer clients than `-c`).
- Query files accept `;` comments, `HTTPS`, `SVCB`, `DNAME`, `SPF`, `URI`, `OPENPGPKEY`,
  `TYPE<n>` and numeric types. A whitespace-only line is no longer `example.com A`.
- No dashboard over a ramp (it painted over the step table). `--json` keeps stdout for the
  document. The SIMD banner respects `-q` and no longer precedes `--help`.

#### Fixed
- **`-Q` was divided into an integer rate per client**: `-Q 1000 -c 64` offered 965,
  `-Q 50 -c 64` offered 70, `-Q 5 -c 8` offered 8 (now 1000 / 49 / 5.3). `--ramp --xdp`
  divided each step by `-c` while running one worker per queue.
- **Loss was understated by up to one window** (clients x max-outstanding): opening the
  measurement window zeroed `sent` under the queries in flight, whose replies were then
  counted with no query. `completed` could exceed `sent`.
- **Minimum and maximum latency included the warm-up** (and, in a ramp, earlier steps): the
  histogram was cleared with a call that keeps its extremes.
- **The final latency block of a ramp was the last step's drain**, not the run.
- **A ramp without a NIC counter measured the send rate as "served"**; over TCP / DoT it
  measured TCP segments.
- **IPv6 targets were unreachable over kernel UDP** (`server ... is unreachable`).
- **The interface of a target was the first matching route, not the most specific**: the
  wrong NIC could be pinned to, steered and counted.
- **A panic left the CPU governor, the terminal and the RSS table changed** (the release
  build aborts: only the interrupts were put back).
- **AF_XDP:** the ring mappings were never unmapped (the socket outlived `close()`);
  `--max-outstanding` was not atomic across workers (548 in flight for a window of 100; now
  100); a closed loop stopped without collecting what was in flight, and its window showed
  thousands of lost queries that were a counter flushed late (`--max-outstanding 100`, 5 s:
  4,102 lost / 0 timed out -> 84 / 84); a TX ring left full by a refused wake-up was never
  woken again; a status line went to stderr every 2 s whatever `-q` said.
- **`--compare`: quitting from the dashboard stopped one side only.**
- **Open-loop kernel runs** print what the NIC transmitted next to what the kernel accepted
  (17 M q/s handed over for 5.8 M on the wire).
- The memory guard stopped a run at t = 0, exit code 0, on a host whose memory was already
  mostly "unavailable" before the run (ZFS ARC).
- Closed loop: a 4-byte datagram with a matching id counted as a reply; a paced send refused
  by the kernel skipped a query name. Response codes other than the four listed were counted
  and not printed.
- Dependencies: `cargo update` (rustls, rustls-webpki, webpki-roots, tokio, anyhow):
  `cargo audit` 6 vulnerabilities -> 0.

#### Known limits
- Segmented sends change how loss looks: a run of queries dropped before the NIC is dropped
  whole, and that client waits out the timeout. Lost per run of about 34 M queries, three
  runs, before -> now: 0 / 161 / 256 -> 1,430 / 1,047 / 1,030 at 64 clients; 2,769 / 38 /
  1,076 -> 2,784 / 4,565 / 2,927 at 32. `--no-gso` gives the former profile.
- TCP / DoT: loss over the measurement window is still understated by the queries in flight
  when it opens (the correction applies to UDP closed loops only).
- With `--xdp`, `--max-outstanding` is one global window.
- `--nic-queues`: the driver hands out interrupt affinities and transmit-queue maps again
  when the count changes; what had been set by hand there is not put back. Not with
  `--compare`.
- Receive placement needs a driver that exposes its RSS key and hashes UDP on ports
  (i40e does; ixgbe needs `ethtool -N <nic> rx-flow-hash udp4 sdfn`); it is skipped
  otherwise, as for IPv6 targets. Flow-steering rules (ntuple, aRFS) override RSS and are
  not looked at.
- What `--no-irq-steering` governs is undone by `irqbalance` or a second dnsmark on the same
  NIC during the run, and is not put back after SIGKILL.
- The audit's remaining items are listed in #26.


Measured on a Threadripper PRO 5995WX, two X710 back to back, Runbound (AF_XDP) as target,
generator on 16 cores, 5 s runs, median of 3 (`dnsperf -T 16 -q 20000` for reference):

| clients | 1.0.1 | this version | dnsperf 2.14 |
|---|---|---|---|
| 8 | 2.08 M q/s | 2.25 M | 1.84 M |
| 16 | 3.01 M | 3.05 M | 2.09 M |
| 32 | 0.74 M | 3.34 M | 2.08 M |
| 64 | 0.65 M | 3.42 M | 2.14 M |
| 128 | 0.60 M | 3.21 M | 2.13 M |

### Fixed
- **Throughput collapsed when `-c` exceeded the cores** (#20). `-c` created one busy-polling
  thread per client and every reply took a process-wide histogram lock: past ~16 clients the
  lock convoyed (4.0 M futex calls per 3 s at 32 clients). `-c` now counts sockets, dealt over
  at most one worker thread per usable physical core (`-T` caps it), and statistics are
  batched per thread.
- **The CPU affinity mask was ignored.** Workers were pinned from a list of every core of the
  machine, so `taskset -c 48-63` still ran threads on cores 0-31. Pinning now stays inside the
  inherited mask.
- **`--random` replayed 4,096 names** (#21): 99,794 queries carried 4,096 distinct names. It
  now emits a never-repeated name per query, rewritten in place (no allocation).
- **`lost` counted the queries still in flight when the run ended** (≈ clients ×
  max-outstanding on every run). Workers now drain for up to min(timeout, 1 s); only what
  never came back is lost.
- **Flood mode ignored `-Q`** outside `--ramp`, and counted a late reply both as a completion
  and as a timeout.
- **"Line rate" reply size was wrong when the generator NIC overflowed** (#23): bytes were
  divided by received + dropped frames (37 B instead of 92.7 B on a two-target flood).
- A `/proc/net/route` line shorter than 8 columns, or a CPU id ≥ 1024, could abort the run.

- **A closed-loop `--xdp` run left the NIC's RSS table pointing at one queue** (`ethtool -X
  equal 1`, never undone): the next kernel-UDP run on that NIC did 0.60 M q/s instead of
  3.43 M. The table is reset to the driver default when the run ends.
- **AF_XDP closed loop leaked its in-flight window** on every lost query (7.25 M q/s decaying
  to 5.48 M in 12 s; now a steady 9.6 M), and the **AF_XDP flood summary** mixed three windows
  (12.84 M "sent per second" for 11.22 M on the wire; now 11.23 M).
- **SIGTERM killed the run without restoring anything** (CPU governor, XDP program); the OOM
  guard could leave a ramp waiting forever. Both now end the run through the normal path.
- Ramp: a step with no reply at all counted as within the SLO; `--ramp --json` printed ramp
  progress on stdout. Multi-NIC: `-Q` was applied per NIC instead of in total.
- `--xdp` with an IPv6 target printed "active" and sent nothing; it is refused.
- TCP / DoT: a reply that does not parse or carries another id is an error, not silence.

- **TCP / DoT opened one connection per query** and ignored `--max-outstanding`: the figure
  was the target's accept path. Connections are now persistent and pipelined (RFC 7766),
  replies matched by DNS id. Runbound, 16 connections: 5,599 q/s with 2.9 % errors before,
  119,302 q/s and no loss after (dnsperf: 115,046). **DoT panicked at start** (no rustls
  crypto provider selected); it runs, at 61,216 q/s on 8 connections (dnsperf: 61,216).
- **TUI**: the "1s window" figure was a 100 ms delta (502 shown at 5,000 q/s); Ctrl-C did
  nothing (raw mode) and the run went on to its end; the terminal was not restored on an
  error. The pause key, which paused nothing, is gone.
- **`--wire-latency` paired a late reply with the next query** (7 samples, p50 50 ms, for a
  target answering in 300 ms) and could subtract stamps of two different clocks.
- **A signal during the warm-up printed the summary of an empty window** (5 queries in
  0.000 s). It reports what ran.
- **`--xdp` silently fell back to the kernel path** when the target's MAC could not be
  resolved, and reported an AF_XDP run. It is an error. The old split sender/receiver
  datapath (about 700 lines, `DNSMARK_XDP_TX=0`) is removed.
- **A kernel run right after an AF_XDP run lost its first window** (the NIC restarts its
  queues for 0.1 to 0.5 s after the detach): 10 runs of 3 s out of 11 completed nothing.
  dnsmark now returns once the link answers again.
- **`--compare --xdp` and two ports of one card in multi-NIC**: the second target got no
  worker and reported 0 q/s. The stacks of a run now share the NIC-local cores.
  `--compare` on the kernel path pinned both sides to the same cores.
- **`--json` was not valid JSON** with `--compare` (a text table followed) or with multi-NIC
  `--nic-stats` (a text breakdown preceded).
- **VLAN with rx-vlan-offload off completed nothing** (the XDP program did not accept a
  tagged reply).
- **TUI progress** counted the warm-up: the bar was full five seconds before the end.
- **A TCP run on loopback was told its replies had been dropped on the generator side**: the
  NIC-based lines are now printed for UDP on a real interface only.
- The NIC-drop line of the summary could claim more dropped replies than queries were lost.
- `--xdp -p <not 53>` completed nothing; it is refused.

- **Throughput fell and loss grew with `-c` past 32 clients** (#25): the default window of
  100 per client made the total in flight grow with `-c`, and throughput follows the total
  (3.6 M q/s at 3,200 in flight, 3.4 M at 12,800, 3.2 M at 25,600, whatever the client
  count). The default now keeps the total at 3,200. Medians of 3: 3.57 -> 3.65 M q/s at 64
  clients, 3.45 -> 3.59 M at 128, 3.34 -> 3.53 M at 256; replies lost 5,911 -> 1,263,
  13,212 -> 96, 31,874 -> 0.
- **A fixed-rate run that did not reach `-Q` said nothing**: an AF_XDP closed loop asked
  for 1,000,000 q/s with a window of 100 sent 453,000. The summary and the JSON notes now
  say so.

- **Kernel-transport throughput depended on where the kernel had put the NIC's
  interrupts** (#25). The receive softirq ran on a few CPUs, some of them worker CPUs,
  saturated at 100 %. A closed-loop kernel-UDP run now moves the queue interrupts to the
  SMT siblings of its worker cores (root; mask and CPU restored at the end, also on SIGINT,
  SIGTERM, SIGHUP, SIGQUIT and on a panic; `--no-irq-steering`). Median of 3, off -> on:
  16 queues 3.25 -> 4.13 M q/s at 16 clients, 3.44 -> 4.38 M at 64, 3.16 -> 4.09 M at 256;
  8 queues 2.99 -> 3.36 M, 3.54 -> 3.80 M, 3.39 -> 3.80 M.
- SIGHUP and SIGQUIT now end a run through the normal path (they killed it, leaving the
  CPU governor and the NIC as they were during the run).

### Added
- The summary separates **generator-side loss**: replies dropped by this host's own NIC (RX
  ring overflow) are counted apart from loss, with what to change.
- `timeouts` and `errors` in the text, JSON and CSV outputs.
- `--verify-unique`: counts the distinct query names actually sent (kernel UDP).
- `-S N`: interval statistics on stderr, as `dnsperf -S` (was parsed and ignored).
- `--no-xdp` now overrides `--xdp` (was parsed and ignored).
- `-T` caps the UDP worker threads; a warning is printed when it exceeds the usable cores.
- `--tls-insecure` (DoT against a self-signed target).
- A note before a kernel-UDP run whose in-flight window can overflow this host's RX rings
  (#25), with the ring size and queue count it read.
- VLAN: the 802.1Q id is taken from the sub-interface; `DNSMARK_VLAN` only overrides it.
- Integration tests take their target from `DNSMARK_TEST_SERVER` and check what was
  measured; they were run against a live target for the first time (9 pass).

### Changed
- `--max-outstanding` is per client (per socket); the total in flight is unchanged for a
  given `-c`.
- At `-Q 0` the closed loop refills its window with `sendmmsg`; a batch shares one send
  timestamp (p99 slightly higher at saturation; rate-limited runs are unaffected).
- Builds warning-free with and without the `xdp` feature; `hickory-proto`, `socket2` and
  `aya-ebpf-bindings` were unused and are gone.

### Known limits
- Throughput still loses 2 to 3 % per doubling of the client count past its peak (#25).
  Measured cause: the kernel's cost per packet grows with the number of sockets a thread
  serves (256 clients against 64: +11 % instructions, +15 % cache misses, twice the
  syscalls per packet). The user-space share of a run is 1 to 4 %; removing the syscalls
  would take io_uring.
- The interrupts go to hardware threads that can be outside the affinity mask dnsmark was
  started with (the siblings of its cores); `irqbalance`, or a second dnsmark on the same
  NIC, can move them again during the run.
- After a SIGKILL the NIC interrupts stay where dnsmark moved them (as the CPU governor
  stays on `performance`): write the previous list back to
  `/proc/irq/<n>/smp_affinity_list`, or bring the interface down and up.
- A TCP connection the target closes with queries in flight costs those queries once per
  client (counted as errors) before the client adapts.
- `--wire-latency` uses a hardware stamp pair when the NIC gives one; never exercised (X710
  and X520 hardware-stamp PTP frames only).
- Binding worker memory to the NIC's NUMA node when the affinity mask spans two nodes was
  measured twice (5 and 10 runs) and changes nothing within noise (left as is).

### Licence

- dnsmark is relicensed from AGPL-3.0-only to the MIT License. The in-kernel XDP program
  (`ebpf/dns_xdp_client.c`) stays GPL-2.0, as the kernel requires. `ACCEPTABLE_USE.md` and
  `deny.toml` are removed.

## [1.0.1] - 2026-07-18

Correctness/verification pass — no behavior change to the reported numbers on a healthy
run; fixes target the closed-loop kernel-UDP path (`--ramp`'s default transport) and two
crash paths.

### Fixed
- **Query-id reuse silently corrupted in-flight tracking** in the closed-loop kernel-UDP
  path (`closed_loop_unified`, the transport `--ramp` and any `-Q`/`-l` closed-loop kernel
  run uses by default). The 16-bit id space can wrap faster than the timeout at
  ramp-relevant per-worker rates; a wrapped id used to silently clobber a still-outstanding
  query's slot instead of accounting for it, permanently leaking the `outstanding` counter
  (throttling offered throughput over a long run) and letting a late straggler reply alias
  onto the new occupant's send time, injecting a fabricated RTT into the latency histogram
  `--ramp`'s DSD watches. Evictions are now counted as timeouts, matching the legacy
  reference implementation's documented (but since-lost) eviction handling.
- **CPU governor pinning was XDP-only.** The `performance`-governor guard — documented as
  "the #1 benchmark confounder" — was only engaged with `--xdp`, leaving kernel-UDP runs
  (including `--ramp`, exactly where reports of an unstable served-throughput ceiling came
  from) exposed to DVFS-driven QPS swings. Now unconditional on every run; still a safe
  no-op without root/`cpufreq`.
- **Oversized query names could crash a run.** `build_wire_template()`'s only guard against
  a name wire-encoding past the 512-byte UDP query limit was a `debug_assert!`, compiled
  out in `--release` — the profile this tool actually ships. A malformed `-d` corpus line
  used to build an oversized template silently, then panic (abort, `panic = "abort"`) the
  first time it was copied into a fixed-size send buffer. Also now rejects any single label
  over 63 bytes (RFC 1035 §3.1) before it can be misread by a receiver as a compression
  pointer. Both are load-time errors now, not runtime panics.
- **Multi-NIC worker distribution could integer-underflow.** `-c` fewer than the number of
  `-s` targets used to underflow the last NIC's worker-count remainder (`usize`, no
  overflow-checks in release), wrapping to a huge value that aborted the process via an
  oversized allocation. Now a clear upfront error.

### Changed
- `--compare` (which runs both sides concurrently by design) now warns if the two targets
  route through the same NIC — that contends for one link's bandwidth/cores and corrupts
  both sides' numbers with no prior indication why. Loopback targets are exempt.
- The `--ramp` per-step log line now shows the DSD's phase and step progress
  (`[bisecting 4/14, bracket [...]]`) — bisection legitimately probes both above and below
  the bracket midpoint each step, and without visible progress that reads as a stall to a
  human watching rather than the normal, mathematically-bounded-to-terminate search it is.

## [1.0.0] - 2026-07-05

Initial public release. A DNS benchmark tool built for honest measurement and
line-rate generation — a single static binary with no dependencies.

### Transports
- UDP over a kernel socket (default), TCP, and DNS-over-TLS (`--protocol dot`).
- Optional zero-copy **AF_XDP** datapath (`--xdp`): DNS query frames are built
  straight into the NIC's UMEM and transmitted with no per-packet syscall. One
  independent worker per NIC-local physical core, each owning its own queue, UMEM
  and rings. Saturates a 10 GbE link and scales per core.
- Native multi-NIC: repeat `-s`, one AF_XDP stack per card, each pinned to its own
  NIC's NUMA node, so two cards on separate PCIe buses scale independently.

### Load modes
- Auto-ramp by default (no `-Q`/`-l`): **Dichotomic Saturation Discovery (DSD)** —
  logarithmic bracketing followed by bisection to the real saturation knee.
- The `--ramp` p50 SLO is auto-calculated from the measured latency floor
  (`max(3 × floor, floor + 1 ms)`), never hardcoded.
- Fixed load (`-Q`, `-l`) and open-loop firehose (`--max-outstanding 0`).
- `--compare` runs two servers side by side.

### Measurement
- Throughput read at the receiver NIC hardware counters and reported as
  **`Server throughput (NIC rx)`** — the replies the server actually put on the
  wire, recovering ring-overflow drops the host never drained.
- Line-rate awareness: reports `% of line rate` and a **wire-bound** vs
  **link-headroom** verdict (fixed/flood runs only, not in `--ramp`).
- Honest latency: timeouts and end-of-run in-flight queries are counted as losses
  (`sent == completed + lost`, dnsperf-compatible), never as latency samples.
  Built-in HDR histogram: p50 / p95 / p99 / p999.
- Deterministic placement: workers pin to NIC-local physical cores (HT excluded).

### Output & operation
- Live TUI dashboard; `--json` output for CI/CD.
- Built-in 2000-domain corpus, or `-d <file>` for a custom query set.
- Auto warm-up before the measurement window (default 5 s, `DNSMARK_WARMUP`),
  skipped in `--ramp` and for very short runs.
- With `--xdp`, pins every CPU to the `performance` governor for the run and
  restores the previous governor on exit (including Ctrl-C).
- Tagged VLAN generation (experimental, `DNSMARK_VLAN`).
- Static musl binary for x86_64 and aarch64; glibc builds also provided.
