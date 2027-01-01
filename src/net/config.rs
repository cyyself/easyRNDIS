//! Read-only live network status inspection for `feth` interfaces.
//!
//! All IPv4, IPv6, DNS, Proxies, WINS, Service Order, and Limit IP Address Tracking
//! settings are managed natively by macOS System Settings -> Network via `SCNetworkService`.

use std::process::Command;

use serde::{Deserialize, Serialize};

const IPCONFIG: &str = "/usr/sbin/ipconfig";
const IFCONFIG: &str = "/sbin/ifconfig";

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LiveNetworkState {
    pub ipv4_address: Option<String>,
    pub ipv4_netmask: Option<String>,
    pub ipv4_router: Option<String>,
    pub ipv6_addresses: Vec<String>,
    pub ipv6_prefix_length: Option<u8>,
    pub ipv6_router: Option<String>,
    pub dns_servers: Vec<String>,
    pub search_domains: Vec<String>,
    pub low_data_mode: bool,
}

/// Inspect live IPv4/IPv6/router/DNS state for `iface` from macOS (`ifconfig` + `ipconfig getsummary`).
pub fn query_live_state(iface: &str) -> LiveNetworkState {
    let mut state = LiveNetworkState::default();

    if let Ok(out) = Command::new(IFCONFIG).arg(iface).output() {
        if out.status.success() {
            let text = String::from_utf8_lossy(&out.stdout);
            for line in text.lines() {
                let trimmed = line.trim();
                if line.starts_with(iface) && trimmed.split_whitespace().any(|tok| tok == "constrained") {
                    state.low_data_mode = true;
                } else if let Some(rest) = trimmed.strip_prefix("inet ") {
                    let parts: Vec<&str> = rest.split_whitespace().collect();
                    if let Some(ip) = parts.first() {
                        state.ipv4_address = Some((*ip).to_string());
                    }
                    if let Some(mask_pos) = parts.iter().position(|&p| p == "netmask") {
                        if let Some(hex) = parts.get(mask_pos + 1) {
                            state.ipv4_netmask = parse_hex_netmask(hex);
                        }
                    }
                } else if let Some(rest) = trimmed.strip_prefix("inet6 ") {
                    let parts: Vec<&str> = rest.split_whitespace().collect();
                    if let Some(raw_addr) = parts.first() {
                        let addr = raw_addr.split('%').next().unwrap_or(raw_addr);
                        if !addr.starts_with("fe80:") {
                            state.ipv6_addresses.push(addr.to_string());
                            if let Some(plen_pos) = parts.iter().position(|&p| p == "prefixlen") {
                                if let Some(plen) = parts.get(plen_pos + 1).and_then(|s| s.parse::<u8>().ok()) {
                                    state.ipv6_prefix_length.get_or_insert(plen);
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    if let Ok(out) = Command::new(IPCONFIG).args(["getsummary", iface]).output() {
        if out.status.success() {
            let text = String::from_utf8_lossy(&out.stdout);
            for line in text.lines() {
                let trimmed = line.trim();
                if let Some(router) = trimmed.strip_prefix("Router : ") {
                    let r = router.trim();
                    if !r.is_empty() && state.ipv4_router.is_none() {
                        state.ipv4_router = Some(r.to_string());
                    }
                } else if let Some(rest) = trimmed.strip_prefix("domain_name_server (ip_mult): ") {
                    let inner = rest.trim().trim_start_matches('{').trim_end_matches('}');
                    for entry in inner.split(',') {
                        let dns = entry.trim();
                        if !dns.is_empty() && !state.dns_servers.iter().any(|d| d == dns) {
                            state.dns_servers.push(dns.to_string());
                        }
                    }
                } else if let Some(rest) = trimmed.strip_prefix("domain_name (string): ") {
                    let dom = rest.trim();
                    if !dom.is_empty() && !state.search_domains.iter().any(|d| d == dom) {
                        state.search_domains.push(dom.to_string());
                    }
                } else if let Some(rest) = trimmed.strip_prefix("RouterAdvertisement : from ") {
                    if let Some(addr) = rest.split(',').next() {
                        let addr = addr.trim();
                        if !addr.is_empty() {
                            state.ipv6_router = Some(addr.to_string());
                        }
                    }
                } else if trimmed.starts_with("rdnss option") {
                    if let Some((_, addr_part)) = trimmed.split_once("addr: ") {
                        for entry in addr_part.split([',', ' ']) {
                            let dns = entry.trim();
                            if !dns.is_empty() && !state.dns_servers.iter().any(|d| d == dns) {
                                state.dns_servers.push(dns.to_string());
                            }
                        }
                    }
                }
            }
        }
    }

    state
}

fn parse_hex_netmask(hex: &str) -> Option<String> {
    let trimmed = hex.strip_prefix("0x").unwrap_or(hex);
    let val = u32::from_str_radix(trimmed, 16).ok()?;
    let [a, b, c, d] = val.to_be_bytes();
    Some(format!("{a}.{b}.{c}.{d}"))
}
