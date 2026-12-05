# dnsmark

**DNS load testing at line rate, with numbers you can prove.**

[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)
[![Release](https://img.shields.io/github/v/release/redlemonbe/dnsmark)](https://github.com/redlemonbe/dnsmark/releases/latest)
[![GitHub Sponsors](https://img.shields.io/github/sponsors/redlemonbe?style=flat&logo=github&label=Sponsor)](https://github.com/sponsors/redlemonbe)

dnsmark pushes a DNS server from a few thousand to millions of queries per second, reads the
result straight off the NIC hardware counters, and tells you whether you hit the server's limit
or the wire's. One static binary, no setup ritual.

> **Authorized testing only.** Use dnsmark only against DNS servers you own or have explicit
> written authorization to test.

## Why dnsmark

- **4× dnsperf on the same machine.** 8.4 M queries/s over plain kernel UDP, against 2.0 M for
  dnsperf 2.14: same 16 cores, two Intel X710, same target. [How](docs/kernel-udp.md)
- **10 GbE line rate.** The optional zero-copy AF_XDP path fills a 10 G link (9.85 M replies/s
  for ~100-byte replies, about 19 M/s over two links from one process). [How](docs/af-xdp.md)
- **Truth read at the wire.** Throughput comes from the NIC's own counters, with a verdict:
  *wire-bound* or *link headroom*, so you know which side is the wall.
- **Honest latency.** p50 to p999 from real replies only. A query that never came back is
  counted as lost, never as a latency sample.
- **Finds the real maximum.** `--ramp` brackets the capacity, then bisects to within 5 %: the
  actual saturation point, not the nearest power of two.
- **Every transport.** UDP, TCP, DNS over TLS, DNS over QUIC, EDNS(0), IPv4 and IPv6.
- **Ready for CI.** Live dashboard, `--json`, `--csv`, side-by-side `--compare`.

## Measured

Four resolvers on the same rig (one 10 GbE Intel X710, 100k-domain corpus, all cache hits),
peak over four generators, counted as replies leaving the server's NIC:

| Server | Peak | vs BIND9 |
|---|---:|---:|
| Runbound, AF_XDP | **12.5 M q/s** | ~6.6× |
| Runbound, kernel path | 6.8 M q/s | ~3.6× |
| Unbound 1.22 | 3.1 M q/s | ~1.6× |
| BIND9 | 1.9 M q/s | 1× |

Single 20 s runs, ±10-15 % run to run. Method, per-generator figures and caveats:
[benchmarking guide](docs/benchmarking.md).

## Install

```bash
curl -Lo dnsmark https://github.com/redlemonbe/dnsmark/releases/latest/download/dnsmark-x86_64-unknown-linux-musl
chmod +x dnsmark && sudo mv dnsmark /usr/local/bin/
```

Static (musl) and glibc builds for x86_64 and aarch64 are on the
[releases page](https://github.com/redlemonbe/dnsmark/releases/latest), with `SHA256SUMS.txt`
and a CycloneDX SBOM. Run dnsmark on a **different machine** from the server under test.

## Quick start

```bash
dnsmark -s 192.0.2.1                                   # find the max QPS (auto-ramp)
dnsmark -s 192.0.2.1 -Q 5000 -l 60                     # 5,000 q/s for 60 s
dnsmark -s 192.0.2.1 -d queries.txt -l 30              # your own query file
dnsmark -s 192.0.2.1 --compare 192.0.2.2 -l 30         # two servers side by side
dnsmark -s 192.0.2.1 --protocol dot --tls-insecure     # DNS over TLS (lab certificate)
dnsmark -s 192.0.2.1 -l 10 -q --json                   # machine-readable result
```

Without `-d`, dnsmark uses its built-in 2,000-domain corpus.

## Documentation

- **[Usage](docs/usage.md)**: every option, TCP / DoT / DoQ, the ramp, reading the output
- **[Kernel UDP](docs/kernel-udp.md)**: the default path, its figures, and what it changes on the host during a run
- **[AF_XDP](docs/af-xdp.md)**: line-rate mode, requirements, multi-NIC, VLAN, spreading load
- **[How dnsmark measures](docs/measurement.md)**: NIC counters, latency, datapath rules, dnsmark vs dnsperf
- **[Benchmarking guide](docs/benchmarking.md)**: full method and the four-server reference result
- **[Whitepaper](docs/WHITEPAPER.md)**: architecture and every mechanism, referenced to the source
- Validation: [vs dnsperf](docs/cross-validation-dnsperf.md) · [vs kxdpgun](docs/dnsmark-vs-kxdpgun.md) · [empirical](docs/empirical-validation.md) · [server comparison method](docs/server-comparison-methodology.md) · [engineering notes](docs/FINDINGS.md)
- **[Changelog](CHANGELOG.md)**: what changed, release by release

## Support the project

[![GitHub Sponsors](https://img.shields.io/github/sponsors/redlemonbe?style=flat&logo=github&label=Sponsor%20on%20GitHub)](https://github.com/sponsors/redlemonbe)

**Bitcoin** `3FP8hkkiu4kwCD1PDFgAv2oq1ZTyXwy3yy` · **Ethereum** `0xB5eEAf89edA4204Aa9305B068b37A93439cBb680`

## License

MIT, see [LICENSE](LICENSE). The in-kernel XDP program (`ebpf/dns_xdp_client.c`) is GPL-2.0,
as the kernel requires. dnsmark is part of **[RunASM](https://www.runasm.com)**: high-performance
infrastructure in Rust, measured at the NIC, not asserted.
