# Performance & Benchmarks

## Test Environment

| Component | Details |
|---|---|
| **Host** | MacBook Pro (M4 Pro), macOS |
| **Device** | Xiaomi MIX Fold 3 (Android, USB RNDIS `2717:ff88`) |
| **USB Link** | `10 Gbps` |
| **Tool** | `iperf3` — 4 parallel TCP streams (`-P 4 -t 5`), 1500-byte MTU |

---

## `iperf3` Results

| Direction | Throughput | Retransmits | Daemon CPU | Daemon RSS |
|---|---|---|---|---|
| **TX (Mac → Android)** | **434 Mbps** sender / **416 Mbps** receiver | — | **30.9%** | ~25 MB |
| **RX (Android → Mac)** | **754 Mbps** sender / **724 Mbps** receiver | **0** | **57.3%** | ~25 MB |
| **Idle (3 s after test)** | — | — | **0.0%** | ~25 MB |

---

## Data-Path Optimizations

1. **TX RNDIS Packet Coalescing**: Multiple Ethernet frames read in a single `/dev/bpf*` batch are packed into one USB Bulk OUT transfer (up to the device's negotiated `MaxPacketsPerTransfer` and `MaxTransferSize`, respecting `PacketAlignmentFactor` and USB max-packet-size ZLP/short-packet framing).
2. **Pipelined USB Bulk Transfers**:
   - **16 in-flight Bulk IN** transfers with buffer recycling (32 KiB host RX buffers).
   - **8 in-flight Bulk OUT** transfers decoupled from blocking BPF reads via a bounded `mpsc` channel.
3. **512 KiB BPF Kernel Buffer**: Reduces kernel-to-userspace read syscalls during high-throughput TX bursts.
4. **Zero-Spin Idle Behavior**: Blocking `libc::poll` on `/dev/bpf*` with a 250 ms timeout keeps idle wakeups at 4/sec (**0.0% idle CPU**) while maintaining responsive shutdown.

---

## Bottleneck Analysis

The 10 Gbps USB wire bandwidth is **not** the bottleneck here; the remaining limits are architectural:

- **No TSO / LRO / Checksum Offload on `feth`**: Real NICs and Apple's in-kernel USB NCM driver coalesce TCP segments into 64 KB super-packets. With 1500-byte frames on `feth`, 754 Mbps RX equals **~65,000 Ethernet frames/sec**.
- **Per-frame BPF `write()` syscalls (RX)**: macOS `/dev/bpf*` supports batched `read()` on TX, but requires one `write()` syscall per frame on RX, plus a kernel-internal `feth` pair hop.
- **Android `f_rndis` gadget driver (TX)**: On TX, the macOS daemon uses only **30.9% CPU** at 434 Mbps; throughput is primarily bounded by Android's legacy single-threaded kernel `f_rndis` RX path and small negotiated `MaxTransferSize`.
