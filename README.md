<p align="center">
  <img src="assets/logo.svg" width="128" height="128" alt="EasyRNDIS Logo" />
</p>

<h1 align="center">EasyRNDIS</h1>

<p align="center">
  No kext, no SIP disable — an easy-to-use <strong>USB RNDIS</strong> driver for macOS with native network management support.
</p>

<p align="center">
  <a href="https://github.com/cyyself/easyRNDIS/releases/latest">
    <img src="https://img.shields.io/github/v/release/cyyself/easyRNDIS?label=Download%20for%20macOS&style=for-the-badge&color=0A84FF" alt="Download for macOS" />
  </a>
</p>

<p align="center">
  <img src="assets/screenshot-network.jpg" width="48%" alt="EasyRNDIS in macOS System Settings -> Network" />
  <img src="assets/screenshot-app.png" width="48%" alt="EasyRNDIS macOS App" />
</p>

---

## Highlights

- **No kext, SIP enabled** — pure userspace USB (`nusb` + `feth` + `/dev/bpf*`)
- **Native System Settings integration** — IPv4, IPv6, DNS, Proxies, VPNs, and Service Order managed directly by macOS
- **Low Data Mode support** — enabled by default for cellular tethering and persisted natively by macOS
- **Multi-device hotplug** with persistent per-device interfaces
- **Plug & play** — runs as a background daemon and connects automatically when you plug in a device
- **Universal macOS app** — supports both **Apple Silicon** and **Intel (x86_64)** Macs

---

## Why EasyRNDIS?

| Project | No kext / SIP Enabled | Any USB VID | Light-weight | Plug & Play | Native macOS Network Settings | IPv6 | Low Data Mode |
|---|:---:|:---:|:---:|:---:|:---:|:---:|:---:|
| **EasyRNDIS** | ✅ | ✅ | ✅ | ✅ | ✅ | ✅ | ✅ |
| [HoRNDIS](https://github.com/jwise/HoRNDIS) | ❌ *(legacy kext, no macOS 27)* | ✅ | ✅ | ✅ | ✅ | ✅ | ❌ |
| [ThruRNDIS](https://github.com/Afcoo/ThruRNDIS) | ✅ | ✅ | ❌ *(Linux VM)* | ❌ | ❌ | ❌ | ❌ |
| [RNDISaurus](https://github.com/alessionossa/RNDISaurus) | ✅ *(DriverKit)* | ❌ *(Apple approval)* | ✅ | ✅ | ✅ | ✅ | ❌ |
| [TetherKit](https://github.com/XiaoMiku01/TetherKit) | ✅ | ✅ | ✅ | ❌ | ❌ | ❌ | ❌ |

---

## Install

Download the latest Universal `EasyRNDIS-macos-universal.zip` from [GitHub Releases](https://github.com/cyyself/easyRNDIS/releases), unzip, and open **`EasyRNDIS.app`**.

### Build from Source

Requires **macOS 14+** (Apple Silicon or Intel), **Rust**, and **Xcode Command Line Tools**.

```bash
./scripts/build-app.sh
open ./EasyRNDIS.app
```

Or build and install the daemon directly with Cargo:

```bash
cargo build --release
sudo ./target/release/easy-rndis install
```

---

## Documentation

- [Architecture & Design Choices](docs/architecture.md)
- [Performance & Android `iperf3` Benchmarks](docs/performance.md)

---

## License

[MIT](LICENSE)
