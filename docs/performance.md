# Performance & Benchmarks

## Test Environment

| Component | Details |
|---|---|
| **Host** | MacBook Pro (M4 Pro), macOS |
| **Device** | Xiaomi MIX Fold 3 (Android, USB RNDIS `2717:ff88`) |
| **USB Link** | `10 Gbps` |
| **Tool** | `iperf3` — 1 and 4 parallel TCP streams (`-P 1` / `-P 4`, `-t 5`), 1500-byte MTU |

---

## `iperf3` & Latency Results

| Direction / Test | Result | Retransmits | Daemon CPU | Daemon RSS |
|---|---|---|---|---|
| **TX (Mac → Android, `-P 1 -t 5`)** | **393 Mbps** sender / **390 Mbps** receiver | — | **24.9%** | **~10 MB** |
| **RX (Android → Mac, `-P 1 -t 5 -R`)** | **714 Mbps** sender / **706 Mbps** receiver | **0** | **89.1%** | **~10 MB** |
| **TX (Mac → Android, `-P 4 -t 5`)** | **419 Mbps** sender / **401 Mbps** receiver | — | **22.5%** | **~10 MB** |
| **RX (Android → Mac, `-P 4 -t 5 -R`)** | **690 Mbps** sender / **662 Mbps** receiver | **0** | **113.9%** | **~10 MB** |
| **Gateway Ping (`50 pps`, 50 pkts)** | **0.807 ms** min / **1.581 ms** avg / 2.915 ms max | 0% loss | — | **~10 MB** |
| **Idle (3 s after test)** | — | — | **0.0%** | **~10 MB** |

---

## Data-Path Optimizations

1. **Zero-Hop Async TX (`kqueue` `AsyncFd` on `/dev/bpf*`)**: `/dev/bpf*` is opened `O_NONBLOCK` with `BIOCIMMEDIATE = 1` and registered with Tokio's `kqueue` reactor (`EVFILT_READ`) directly inside the USB Bulk OUT task — eliminating any dedicated reader thread or cross-thread channel hop on TX.
2. **TX RNDIS Packet Coalescing**: Multiple Ethernet frames read in a single `/dev/bpf*` batch are packed into one USB Bulk OUT transfer (up to the device's negotiated `MaxPacketsPerTransfer` and `MaxTransferSize`, respecting `PacketAlignmentFactor` and USB max-packet-size ZLP/short-packet framing).
3. **Pipelined USB Bulk Transfers with Buffer Recycling**:
   - **16 in-flight Bulk IN** transfers recycling pre-allocated 32 KiB RX buffers in-place.
   - **8 in-flight Bulk OUT** transfers recycling completed TX `Vec<u8>` buffers via `completion.buffer.into_vec()` (zero per-packet heap allocation in steady state, keeping daemon RSS around **~10 MB**).
4. **512 KiB BPF Kernel Buffer**: Reduces kernel-to-userspace read syscalls during high-throughput TX bursts.
5. **Interactive LaunchDaemon Scheduling & Zero-Spin Idle**: The LaunchDaemon runs with `ProcessType = Interactive` to avoid background CPU/I/O throttling while parking cleanly in `kqueue` when idle (**0.0% idle CPU**).

---

## Bottleneck Analysis

The 10 Gbps USB wire bandwidth is **not** the bottleneck here; the remaining limits are architectural:

- **No TSO / LRO / Checksum Offload on `feth`**: Real NICs and Apple's in-kernel USB NCM driver coalesce TCP segments into 64 KB super-packets. With 1500-byte frames on `feth`, ~714 Mbps RX equals **~60,000 Ethernet frames/sec**.
- **Per-frame BPF `write()` syscalls (RX)**: macOS `/dev/bpf*` supports batched `read()` on TX, but requires one `write()` syscall per frame on RX, plus a kernel-internal `feth` pair hop.
- **Android `f_rndis` gadget driver (TX)**: On TX, the macOS daemon uses only **22.5% CPU** at 419 Mbps; throughput is primarily bounded by Android's legacy single-threaded kernel `f_rndis` RX path and small negotiated `MaxTransferSize`.
