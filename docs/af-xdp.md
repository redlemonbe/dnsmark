# AF_XDP: line-rate generation

The opt-in zero-copy datapath (`--xdp`). Back to the [README](../README.md).

With `--xdp`, dnsmark builds DNS query frames straight into the NIC's UMEM and transmits
them zero-copy (no kernel, no per-packet syscall). One independent worker runs per NIC-local
physical core; each owns its own queue, UMEM and rings — no shared per-packet state. On a
10 GbE NIC this **saturates the link** and scales per core, well beyond a kernel-socket
generator (see the [benchmarking guide](benchmarking.md)).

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

## Native multi-NIC — saturate 2×10G from one process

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

## Tagged VLAN

A target reached through a VLAN sub-interface (`eth0.100`) needs no setting: AF_XDP zero-copy
cannot bind a sub-interface, so dnsmark binds the **physical parent**, reads the 802.1Q id from
the sub-interface and puts the tag on every frame. `DNSMARK_VLAN=<vid>` overrides the id
(`0` = untagged). Replies are accepted tagged or untagged, i.e. with the NIC's
`rx-vlan-offload` on or off.

Measured on an X710 (VLAN 100, 100,000 q/s for 3 s, kernel-mode target): 300,499 of 300,506
queries completed with rx-vlan-offload on, 300,882 of 300,888 with it off. At line rate
against an AF_XDP target (Runbound behind VLAN 100): 10.83 M q/s on the wire (a tagged query
is 4 bytes longer; 11.22 M untagged), 9.81 M q/s answered and completed in both cases.

## Spreading load across the server's cores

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
> and gotchas: **[docs/benchmarking.md](benchmarking.md)**
