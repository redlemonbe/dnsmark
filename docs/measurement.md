# How dnsmark measures

What the figures mean, how they are checked, and how dnsmark compares with dnsperf. Back to the [README](../README.md).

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
see the **[whitepaper](WHITEPAPER.md)**.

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

See **[docs/benchmarking.md §7](benchmarking.md)** for the full three-term decomposition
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
> [docs/dnsmark-vs-kxdpgun.md](dnsmark-vs-kxdpgun.md). The table above is versus the
> mainstream closed-loop tool.

> **Latency honesty.** A closed-loop generator's absolute latency is never "the server's
> latency" — it includes the tool's own client-side overhead. Anchor on a wire capture; see
> [Measurement accuracy](measurement.md#measurement-accuracy--transport) and the
> [whitepaper](WHITEPAPER.md).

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
**[docs/benchmarking.md](benchmarking.md)**.
