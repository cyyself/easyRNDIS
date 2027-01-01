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

| Direction / Test | Result | Retransmits / Loss | Daemon CPU | Daemon RSS |
|---|---|---|---|---|
| **TX (Mac → Android, `-P 1 -t 5`)** | **290 Mbps** sender / **283 Mbps** receiver | — | **14.9%** | **~10 MB** |
| **RX (Android → Mac, `-P 1 -t 5 -R`)** | **822 Mbps** sender / **813 Mbps** receiver | **0** | **58.7%** | **~10 MB** |
| **TX (Mac → Android, `-P 4 -t 5`)** | **411 Mbps** sender / **400 Mbps** receiver | — | **18.5%** | **~10 MB** |
| **RX (Android → Mac, `-P 4 -t 5 -R`)** | **872 Mbps** sender / **838 Mbps** receiver | **0** | **70.8%** | **~10 MB** |
| **Idle Ping (`50 pps`, 50 pkts)** | **0.890 ms** min / **1.782 ms** avg / 3.999 ms max | 0% loss | — | **~10 MB** |
| **Loaded Ping (during 801 Mbps RX)** | **1.291 ms** min / **3.282 ms** avg / 5.434 ms max | 0% loss | — | **~10 MB** |
| **Idle (3 s after test)** | — | — | **0.0%** | **~10 MB** |

---

## Data-Path Optimizations

1. **Batched BPF RX Injection (`BIOCSBATCHWRITE`) & Multi-URB Drain**: Probed at runtime on `/dev/bpf*` (falling back seamlessly to per-frame `write()` on kernels without it). Opportunistically drains ready USB Bulk IN completions, resubmits USB buffers *before* blocking in `write()`, and injects an entire `m_nextpkt` chain into `dlil_output()` in a single syscall.
2. **Capture Fast-Path Ioctls (`BIOCSNOTSTAMP` & `BIOCSDVRTIN`)**: Runtime-probed on `driver_if` to skip unused per-frame `microtime()` timestamps and suppress dead-end `dlil_input_thread` wakeups after BPF taps outbound frames.
3. **Zero-Hop Async TX (`kqueue` `AsyncFd`) & Partial-Batch Coalescing**: `/dev/bpf*` is opened `O_NONBLOCK` with `BIOCIMMEDIATE = 1` and registered with Tokio's `kqueue` reactor (`EVFILT_READ`) directly inside the USB Bulk OUT task. Idle sends go out immediately (0 µs ping overhead), while small partial batches (`< 4 KiB`, e.g. TCP ACKs during RX) gate new reads while in flight so subsequent ACKs coalesce into full multi-packet RNDIS transfers.
4. **Pipelined USB Bulk Transfers with Buffer Recycling**:
   - **16 in-flight Bulk IN** transfers recycling pre-allocated 32 KiB RX buffers in-place.
   - **8 in-flight Bulk OUT** transfers recycling completed TX `Vec<u8>` buffers via `completion.buffer.into_vec()` (zero per-packet heap allocation in steady state, keeping daemon RSS under **10 MB**).
5. **Decoupled EP0 Keepalive & Interactive LaunchDaemon**: RNDIS keepalives run on a dedicated task so EP0 control roundtrips never stall Bulk IN draining; the LaunchDaemon runs with `ProcessType = Interactive` while parking cleanly in `kqueue` when idle (**0.0% idle CPU**).

---

## Bottleneck Analysis

The 10 Gbps USB wire bandwidth is **not** the bottleneck here; the remaining limits are architectural:

- **No TSO / LRO / Checksum Offload on `feth`**: Real NICs and Apple's in-kernel USB NCM driver coalesce TCP segments into 64 KB super-packets. With 1500-byte frames on `feth`, ~872 Mbps RX equals **~73,000 Ethernet frames/sec** traversing `mbuf` allocation and the `feth` pair hop.
- **Android `f_rndis` / `f_gsi` gadget driver (TX)**: On TX, the macOS daemon uses only **18.5% CPU** at 411 Mbps; throughput is primarily bounded by Android's USB RNDIS RX path and small negotiated `MaxTransferSize` (`23,700` bytes / 15 packets).
