# Design Choices & Architecture

```mermaid
flowchart TD
    USB["Android / USB RNDIS Devices"]
    Daemon["easy-rndis (Rust Daemon)\nnusb IOKit • RNDIS Coalescing\n/dev/bpf* + feth Pair • SCNetworkService"]
    GUI["EasyRNDIS.app (SwiftUI GUI)\nDaemon Installer • Live Status • Logs"]
    Net["macOS Network Stack (fethN)\nIPv4 DHCP • IPv6 SLAAC • DNS • VPNs"]

    USB <-->|"USB Bulk IN/OUT & Control EP0"| Daemon
    GUI <-->|"Unix Socket (/var/run/easy-rndis.sock)"| Daemon
    Daemon <-->|"Layer-2 Ethernet Frames (/dev/bpf*)"| Net
```

---

## 1. Why `feth + /dev/bpf*` instead of `utun` or DriverKit?

- **No kext / SIP stays enabled**: Kernel extensions are deprecated on macOS and require disabling SIP. DriverKit (`NetworkingDriverKit`) requires Apple-approved vendor entitlements (`com.apple.developer.driverkit.transport.usb`) per VID, which blocks arbitrary Android/RNDIS devices.
- **Full Layer-2 Ethernet (`feth` vs `utun`)**:
  - RNDIS carries raw Layer-2 Ethernet frames.
  - `utun` is Layer-3 (IP-only), forcing userspace daemons to emulate ARP, DHCPv4, NDP, and IPv6 SLAAC (which is why `utun`-based RNDIS drivers typically lack IPv6).
  - macOS `feth` (Fake Ethernet) creates a real Layer-2 Ethernet pair (`system_if` ↔ `driver_if`, like Linux `veth`), allowing macOS's native network stack to handle ARP, DHCPv4, NDP, IPv6 SLAAC, and RDNSS natively.
  - On TX, `/dev/bpf*` supports **batched `read()`** (multiple Ethernet frames per syscall), which feeds directly into multi-packet RNDIS coalescing.
  - On RX, `/dev/bpf*` also supports **batched `write()`** via Darwin's `BIOCSBATCHWRITE` ioctl (probed at runtime, falling back automatically to per-frame `write()` if unsupported), injecting an entire batch of Ethernet frames into `feth` in a single syscall.

## 2. Native `SCNetworkService` Integration

Using SystemConfiguration's `_SCNetworkInterfaceCreateWithBSDName` + `SCNetworkServiceCreate` + `SCNetworkSetAddService`:
- Each RNDIS device appears as a real Ethernet service in **System Settings → Network** (named cleanly after the USB product, with `" 2"`, `" 3"` suffixes for identical devices).
- macOS `configd` manages IPv4, IPv6, DNS, Search Domains, Proxies, WINS, Service Order, Make Inactive, **Limit IP Address Tracking**, and **VPN Network Extensions** (WireGuard, Tailscale, etc.) natively.
- Because the daemon delegates all network configuration to macOS System Settings, the daemon's Unix socket IPC (`/var/run/easy-rndis.sock`) only exposes device status, daemon logs, and per-device **Low Data Mode** toggling (restricted strictly to registered EasyRNDIS `feth` interfaces).

### Low Data Mode

macOS System Settings does not display a Low Data Mode toggle for generic Ethernet/`feth` interfaces, so EasyRNDIS **enables Low Data Mode by default** for newly registered RNDIS devices (matching macOS's behavior for iPhone USB tethering) and lets you toggle it anytime:
- **In `EasyRNDIS.app`**: Toggle **Low Data Mode** on any device (handled by the daemon — no password prompt required).
- **From the CLI**:
  ```bash
  sudo easy-rndis low-data-mode feth23820 on   # or off (persisted via SCPreferences)
  ```
- **Temporarily via `ifconfig`**: You can also toggle the kernel `constrained` flag directly on the live interface (non-persistent across reconnect/reboot):
  ```bash
  sudo ifconfig feth23820 constrained    # enable Low Data Mode
  sudo ifconfig feth23820 -constrained   # disable Low Data Mode
  ```
- **Persistence**: The daemon writes `EnableLowDataMode = 1/0` to `/Sets/<CurrentSet>/Network/Interface/<fethN>` in `/Library/Preferences/SystemConfiguration/preferences.plist` via `SCPreferences`. macOS immediately applies the kernel `constrained` flag (pausing background updates, iCloud sync, etc.) and preserves the setting across unplug/replug and reboots.

## 3. Deterministic Hashed `feth` Units (`1000..=32766`)

To preserve a device's macOS System Settings configuration across unplug/replug and full Mac reboots:
1. Each device is identified by `"{vid}:{pid}:sn:{serial}"` (falling back to `"{vid}:{pid}:mac:{mac}"` when no unique serial is present).
2. The key is hashed with **FNV-1a 64-bit** into an even `feth` unit in **`[1000, 32766]`** (`15,884` slots), probing linearly by `+2` on collision and persisted in `/Library/Application Support/EasyRNDIS/services.json`.
3. The paired driver-side interface is allocated strictly in the disjoint odd range **`[1001, 32767]`** (`unit + 1`), ensuring driver peers never collide with any device's reserved system unit or with low `feth0`/`feth1` interfaces created by other tools.
4. When a device reconnects, `easy-rndis` recreates its exact `fethN` and reuses the existing `SCNetworkService` in the current macOS Network Location.

## 4. Pure-Rust USB (`nusb`) & Linux-Style Matching

- Uses [`nusb`](https://crates.io/crates/nusb) (native macOS IOKit, zero `libusb` C dependency) with minimal Cargo dependencies (`8` direct crates, `~3.0 MB` release binary).
- Device discovery mirrors Linux `rndis_host.c` / `cdc_ether.c` matching (Wireless RNDIS `e0/01/03`, ActiveSync `ef/01/01`, Misc RNDIS `ef/04/01`, CDC ACM RNDIS `02/02/ff`, and vendor-specific Android/Qualcomm/MediaTek/Xiaomi/Samsung variants).
- Each device runs in a supervised async worker with generation-guarded bounded exponential-backoff retries on transient USB/registration errors.

## 5. Self-Contained `.app` Distribution

`EasyRNDIS.app` bundles `easy-rndis` inside `Contents/MacOS/easy-rndis` and manages `/usr/local/bin/easy-rndis` + `/Library/LaunchDaemons/com.easyrndis.daemon.plist` via macOS administrator authorization (`osascript` with `argv` passing), supporting:
- One-click **Install & Start**, **Start / Stop**, **Update Binary** (atomic `install` + `launchctl kickstart -k`, or full plist migration when `launchd` settings such as `ProcessType = Interactive` change), and **Uninstall**
- Configurable **Start daemon automatically at boot** (`RunAtLoad` + `KeepAlive`)
