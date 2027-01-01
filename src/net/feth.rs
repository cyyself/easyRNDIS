//! macOS `feth` (Fake Ethernet) paired virtual interface management.
//!
//! Coordinates both sides of every pair so driver interfaces never collide with
//! reserved even-numbered persistent system interfaces (`feth0`, `feth2`, `feth4`, ...):
//! - System interfaces use even units (`2k`).
//! - Driver interfaces use odd units (`2k + 1`, scanning upward by 2 if occupied).

use std::process::Command;

use tracing::{debug, info, warn};

use crate::error::{Error, Result};

const IFCONFIG: &str = "/sbin/ifconfig";
const MAX_SCAN_ATTEMPTS: u32 = 128;
const MAX_FETH_ODD_UNIT: u32 = 32767;
const MIN_FETH_ODD_UNIT: u32 = 1001;

#[derive(Debug)]
pub struct FethPair {
    system_if: String,
    driver_if: String,
}

impl FethPair {
    /// Create and bring up a peered `feth` interface pair.
    ///
    /// - `preferred_unit` (an even unit `2k`) is used for `system_if` so macOS's persistent
    ///   `SCNetworkService` seamlessly reconnects with all saved settings. If temporarily occupied
    ///   (e.g. rapid replug while prior teardown completes), retries briefly before falling back.
    /// - `reserved_units` lists persistent even units belonging to OTHER remembered devices and
    ///   is strictly excluded from fallback allocation so no device can ever steal another's
    ///   saved `SCNetworkService` (H1 / HIGH-2).
    /// - `driver_if` is always allocated from odd units (`2k + 1`, scanning upward by 2).
    pub fn create_preferred(
        preferred_unit: Option<u32>,
        reserved_units: &[u32],
        mtu: u32,
        system_mac: Option<[u8; 6]>,
    ) -> Result<Self> {
        if unsafe { libc::geteuid() } != 0 {
            return Err(Error::Permission(
                "creating feth interfaces requires root privileges (run with sudo)".into(),
            ));
        }

        let (sys_unit, system_if) = create_even_system_feth(preferred_unit, reserved_units)?;
        let driver_if = match create_odd_driver_feth(sys_unit + 1) {
            Ok(name) => name,
            Err(err) => {
                let _ = destroy_feth(&system_if);
                return Err(err);
            }
        };

        let pair = Self {
            system_if,
            driver_if,
        };

        run_ifconfig(&[&pair.driver_if, "peer", &pair.system_if])?;

        if let Some(mac) = system_mac {
            let mac_str = format_mac(&mac);
            if let Err(err) = run_ifconfig(&[&pair.system_if, "ether", &mac_str]) {
                warn!(iface = %pair.system_if, mac = %mac_str, %err, "failed to set MAC on feth");
            }
        }

        let mtu_str = mtu.to_string();
        run_ifconfig(&[&pair.system_if, "mtu", &mtu_str, "up"])?;
        run_ifconfig(&[&pair.driver_if, "mtu", &mtu_str, "up"])?;

        info!(
            system_if = %pair.system_if,
            driver_if = %pair.driver_if,
            mtu,
            "created feth pair"
        );
        Ok(pair)
    }

    pub fn system_if(&self) -> &str {
        &self.system_if
    }

    pub fn driver_if(&self) -> &str {
        &self.driver_if
    }

    /// Query the effective MAC address reported by macOS for `system_if`.
    pub fn query_system_mac(&self) -> Option<String> {
        let out = Command::new(IFCONFIG).arg(&self.system_if).output().ok()?;
        if !out.status.success() {
            return None;
        }
        let text = String::from_utf8_lossy(&out.stdout);
        for line in text.lines() {
            if let Some(rest) = line.trim().strip_prefix("ether ") {
                if let Some(mac) = rest.split_whitespace().next() {
                    if mac != "02:00:00:00:00:00" {
                        return Some(mac.to_string());
                    }
                }
            }
        }
        None
    }
}

impl Drop for FethPair {
    fn drop(&mut self) {
        debug!(
            system_if = %self.system_if,
            driver_if = %self.driver_if,
            "destroying feth pair"
        );
        let _ = destroy_feth(&self.driver_if);
        let _ = destroy_feth(&self.system_if);
    }
}

fn interface_exists(name: &str) -> bool {
    let Ok(cstr) = std::ffi::CString::new(name) else {
        return false;
    };
    unsafe { libc::if_nametoindex(cstr.as_ptr()) != 0 }
}

/// Create `feth{preferred}` if free (retrying briefly for rapid replug teardown).
/// When `preferred_unit` is `Some(u)`, returns an error if it remains occupied so the
/// manager's supervised backoff retries cleanly without ever stealing another device's
/// future `feth` unit or creating duplicate `SCNetworkService` entries.
fn create_even_system_feth(
    preferred_unit: Option<u32>,
    reserved_units: &[u32],
) -> Result<(u32, String)> {
    if let Some(unit) = preferred_unit {
        let even_unit = if unit % 2 == 0 { unit } else { unit + 1 };
        let name = format!("feth{even_unit}");
        for attempt in 0..10 {
            if !interface_exists(&name) {
                run_ifconfig(&[&name, "create"])?;
                return Ok((even_unit, name));
            }
            if attempt + 1 < 10 {
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
        }
        return Err(Error::Net(format!(
            "preferred persistent interface {name} is still occupied; will retry"
        )));
    }

    for i in 0..MAX_SCAN_ATTEMPTS {
        let unit = i * 2;
        if reserved_units.contains(&unit) {
            continue;
        }
        let name = format!("feth{unit}");
        if interface_exists(&name) {
            continue;
        }
        if run_ifconfig(&[&name, "create"]).is_ok() {
            return Ok((unit, name));
        }
    }

    Err(Error::Net(
        "failed to allocate a free unreserved even feth system interface".into(),
    ))
}

/// Create a driver-side `feth` strictly in the odd namespace (`1001..=32767`, wrapping safely)
/// starting at `start_odd` so it never collides with any device's reserved even system interface.
fn create_odd_driver_feth(start_odd: u32) -> Result<String> {
    let base = if start_odd % 2 == 1 {
        start_odd
    } else {
        start_odd + 1
    }
    .clamp(MIN_FETH_ODD_UNIT, MAX_FETH_ODD_UNIT);
    let odd_slots = (MAX_FETH_ODD_UNIT - MIN_FETH_ODD_UNIT) / 2 + 1;
    let start_slot = (base - MIN_FETH_ODD_UNIT) / 2;

    for i in 0..MAX_SCAN_ATTEMPTS {
        let slot = (start_slot + i) % odd_slots;
        let unit = MIN_FETH_ODD_UNIT + slot * 2;
        let name = format!("feth{unit}");
        if interface_exists(&name) {
            continue;
        }
        if run_ifconfig(&[&name, "create"]).is_ok() {
            return Ok(name);
        }
    }

    Err(Error::Net(
        "failed to allocate a free odd feth driver interface".into(),
    ))
}

fn destroy_feth(name: &str) -> Result<()> {
    run_ifconfig(&[name, "destroy"])
}

fn run_ifconfig(args: &[&str]) -> Result<()> {
    let out = Command::new(IFCONFIG)
        .args(args)
        .output()
        .map_err(|e| Error::Net(format!("failed to run ifconfig {args:?}: {e}")))?;

    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(Error::Net(format!(
            "ifconfig {} failed ({}): {}",
            args.join(" "),
            out.status,
            stderr.trim()
        )));
    }
    Ok(())
}

pub fn format_mac(mac: &[u8; 6]) -> String {
    format!(
        "{:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
        mac[0], mac[1], mac[2], mac[3], mac[4], mac[5]
    )
}

/// Reclaim an orphaned EasyRNDIS `feth` pair left behind by an abrupt daemon crash (HIGH-2).
/// Only destroys `feth{unit}` if it exists AND is peered with an odd `feth*` driver interface,
/// leaving unrelated interfaces and macOS `SCNetworkService` entries untouched.
pub fn reclaim_orphaned_pair(unit: u32) {
    let sys_if = format!("feth{unit}");
    if !interface_exists(&sys_if) {
        return;
    }
    let Ok(out) = Command::new(IFCONFIG).arg(&sys_if).output() else {
        return;
    };
    if !out.status.success() {
        return;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let peer = text.lines().find_map(|line| {
        let rest = line.trim().strip_prefix("peer: ")?;
        let name = rest.split_whitespace().next()?;
        let num: u32 = name.strip_prefix("feth")?.parse().ok()?;
        (num % 2 == 1).then(|| name.to_string())
    });

    if let Some(driver_if) = peer {
        warn!(
            system_if = %sys_if,
            driver_if = %driver_if,
            "reclaiming orphaned EasyRNDIS feth pair from prior crash"
        );
        let _ = destroy_feth(&driver_if);
        let _ = destroy_feth(&sys_if);
    }
}
