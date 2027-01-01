//! Persistent remembered RNDIS device store.
//!
//! Remembers each RNDIS device's stable `feth` unit number (e.g. `feth0`, `feth2`, ...)
//! and disambiguated display name (`" 2"`, `" 3"` suffixes) across unplug/replug so
//! macOS System Settings -> Network automatically reconnects to the exact same
//! `SCNetworkService` with all user-configured IP, DNS, Proxy, and privacy settings intact.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use tracing::warn;

const DEFAULT_STORE_PATH: &str = "/Library/Application Support/EasyRNDIS/services.json";
/// Dedicated even `feth` unit range (`1000..=32766`, paired with odd driver units `1001..=32767`)
/// so EasyRNDIS never collides with low `feth0`/`feth1` units created by other tools.
pub const FETH_UNIT_MIN: u32 = 1000;
pub const FETH_UNIT_MAX_EVEN: u32 = 32766;
const FETH_EVEN_SLOTS: u32 = (FETH_UNIT_MAX_EVEN - FETH_UNIT_MIN) / 2 + 1;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SavedService {
    /// Stable logical service ID (e.g. `2717:ff88:sn:e1a49c8f` or `2717:ff88:mac:0a:63:...`).
    pub service_key: String,
    /// Display name with automatic `" 2"`, `" 3"` disambiguation suffix.
    pub display_name: String,
    /// Base hardware name before suffixing (e.g. `"Xiaomi MIX Fold 3"`).
    pub base_name: String,
    pub vendor_id: String,
    pub product_id: String,
    pub serial: Option<String>,
    pub mac_address: Option<String>,
    /// Stable preferred `feth` unit number (0, 2, 4, ...) so macOS reuses the same SCNetworkService.
    #[serde(default)]
    pub feth_unit: Option<u32>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ServiceStore {
    pub services: Vec<SavedService>,
    /// Set to `true` if the existing store file could not be read/parsed AND could not be
    /// safely backed up — blocks all writes so we never destroy the original file on disk.
    #[serde(skip)]
    pub persist_blocked: bool,
}

impl ServiceStore {
    pub fn default_path() -> PathBuf {
        PathBuf::from(DEFAULT_STORE_PATH)
    }

    pub fn load(path: &Path) -> Self {
        match std::fs::read_to_string(path) {
            Ok(text) => match serde_json::from_str(&text) {
                Ok(mut store) => {
                    Self::ensure_feth_units(&mut store);
                    store
                }
                Err(err) => {
                    let backup = path.with_extension("json.corrupt.bak");
                    match std::fs::copy(path, &backup) {
                        Ok(_) => {
                            warn!(
                                path = %path.display(),
                                backup = %backup.display(),
                                %err,
                                "failed to parse services.json; backed up original file"
                            );
                            Self {
                                services: Vec::new(),
                                persist_blocked: false,
                            }
                        }
                        Err(copy_err) => {
                            warn!(
                                path = %path.display(),
                                %err,
                                %copy_err,
                                "failed to parse and back up services.json; blocking saves to prevent data loss"
                            );
                            Self {
                                services: Vec::new(),
                                persist_blocked: true,
                            }
                        }
                    }
                }
            },
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Self::default(),
            Err(err) => {
                warn!(
                    path = %path.display(),
                    %err,
                    "failed to read services.json; blocking saves to prevent overwriting original file"
                );
                Self {
                    services: Vec::new(),
                    persist_blocked: true,
                }
            }
        }
    }

    fn ensure_feth_units(store: &mut Self) {
        let len = store.services.len();
        for i in 0..len {
            if store.services[i].feth_unit.is_none() {
                let key = store.services[i].service_key.clone();
                let unit = store.allocate_feth_unit(&key);
                store.services[i].feth_unit = Some(unit);
            }
        }
    }

    pub fn save(&self, path: &Path) {
        if self.persist_blocked {
            warn!(path = %path.display(), "refusing to overwrite unreadable/unbacked-up services.json");
            return;
        }
        if let Some(parent) = path.parent() {
            if let Err(err) = std::fs::create_dir_all(parent) {
                warn!(dir = %parent.display(), %err, "failed to create store directory");
                return;
            }
        }
        match serde_json::to_string_pretty(self) {
            Ok(json) => {
                let tmp = path.with_extension("json.tmp");
                if let Err(err) = std::fs::write(&tmp, &json)
                    .and_then(|_| std::fs::rename(&tmp, path))
                {
                    warn!(path = %path.display(), %err, "failed to save services.json");
                }
            }
            Err(err) => warn!(%err, "failed to serialize services.json"),
        }
    }

    /// Build a stable key for a device. Prefers `(vid, pid, serial)`, falls back to `(vid, pid, mac)`,
    /// and finally `(vid, pid, bus:addr)`.
    pub fn make_service_key(
        vid: &str,
        pid: &str,
        serial: Option<&str>,
        mac: Option<&str>,
        fallback: &str,
    ) -> String {
        if let Some(s) = serial.map(str::trim).filter(|s| !s.is_empty()) {
            return format!("{vid}:{pid}:sn:{s}");
        }
        if let Some(m) = mac.map(str::trim).filter(|s| !s.is_empty()) {
            return format!("{vid}:{pid}:mac:{m}");
        }
        format!("{vid}:{pid}:loc:{fallback}")
    }

    /// Find an existing saved service by `service_key` (or by matching `(vid, pid, mac)`),
    /// or register a new one with automatic `" 2"`, `" 3"` suffixing and a stable `feth_unit`.
    pub fn find_or_insert(
        &mut self,
        service_key: &str,
        base_name: &str,
        vid: &str,
        pid: &str,
        serial: Option<String>,
        mac: Option<String>,
    ) -> &mut SavedService {
        if let Some(idx) = self.services.iter().position(|s| {
            s.service_key == service_key
                || (mac.is_some()
                    && s.vendor_id == vid
                    && s.product_id == pid
                    && s.mac_address == mac)
        }) {
            if let Some(m) = mac {
                self.services[idx].mac_address = Some(m);
            }
            if let Some(sn) = serial {
                self.services[idx].serial = Some(sn);
            }
            if self.services[idx].feth_unit.is_none() {
                let key = self.services[idx].service_key.clone();
                let unit = self.allocate_feth_unit(&key);
                self.services[idx].feth_unit = Some(unit);
            }
            return &mut self.services[idx];
        }

        let display_name = self.allocate_unique_name(base_name);
        let feth_unit = self.allocate_feth_unit(service_key);
        self.services.push(SavedService {
            service_key: service_key.to_string(),
            display_name,
            base_name: base_name.to_string(),
            vendor_id: vid.to_string(),
            product_id: pid.to_string(),
            serial,
            mac_address: mac,
            feth_unit: Some(feth_unit),
        });
        self.services.last_mut().unwrap()
    }

    fn allocate_unique_name(&self, base_name: &str) -> String {
        let name_taken = |candidate: &str| self.services.iter().any(|s| s.display_name == candidate);
        if !name_taken(base_name) {
            return base_name.to_string();
        }
        let mut n = 2u32;
        loop {
            let candidate = format!("{base_name} {n}");
            if !name_taken(&candidate) {
                return candidate;
            }
            n += 1;
        }
    }

    /// Deterministically hash `service_key` (FNV-1a 64-bit) into an even `feth` unit in
    /// `[1000, 32766]`, probing linearly by `+2` (wrapping within the range) on hash collision.
    /// Keeping EasyRNDIS in `1000..=32767` avoids colliding with `feth0`/`feth1` used by other tools
    /// and yields the exact same `fethN` even after a fresh install.
    pub fn allocate_feth_unit(&self, service_key: &str) -> u32 {
        let start_slot = (fnv1a_64(service_key.as_bytes()) % u64::from(FETH_EVEN_SLOTS)) as u32;
        for offset in 0..FETH_EVEN_SLOTS {
            let slot = (start_slot + offset) % FETH_EVEN_SLOTS;
            let unit = FETH_UNIT_MIN + slot * 2;
            if !self.services.iter().any(|s| s.feth_unit == Some(unit)) {
                return unit;
            }
        }
        FETH_UNIT_MIN
    }
}

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn assigns_numeric_suffix_and_hashed_feth_units_for_identical_vid_pid_devices() {
        let mut store = ServiceStore::default();

        let a = store.find_or_insert(
            "2717:ff88:mac:0a:00:00:00:00:01",
            "Xiaomi MIX Fold 3",
            "2717",
            "ff88",
            None,
            Some("0a:00:00:00:00:01".into()),
        );
        let a_unit = a.feth_unit.expect("unit assigned");
        assert_eq!(a.display_name, "Xiaomi MIX Fold 3");
        assert!((FETH_UNIT_MIN..=FETH_UNIT_MAX_EVEN).contains(&a_unit));
        assert_eq!(a_unit % 2, 0);

        let b = store.find_or_insert(
            "2717:ff88:mac:0a:00:00:00:00:02",
            "Xiaomi MIX Fold 3",
            "2717",
            "ff88",
            None,
            Some("0a:00:00:00:00:02".into()),
        );
        let b_unit = b.feth_unit.expect("unit assigned");
        assert_eq!(b.display_name, "Xiaomi MIX Fold 3 2");
        assert!((FETH_UNIT_MIN..=FETH_UNIT_MAX_EVEN).contains(&b_unit));
        assert_eq!(b_unit % 2, 0);
        assert_ne!(a_unit, b_unit);

        // Fresh store produces the exact same deterministic hashed unit for device A.
        let fresh = ServiceStore::default();
        assert_eq!(
            fresh.allocate_feth_unit("2717:ff88:mac:0a:00:00:00:00:01"),
            a_unit
        );

        // Hash collision probes linearly by +2 (wrapping within [1000, 32766]).
        let next_on_collision = store.allocate_feth_unit("2717:ff88:mac:0a:00:00:00:00:01");
        let expected_next = if a_unit + 2 <= FETH_UNIT_MAX_EVEN {
            a_unit + 2
        } else {
            FETH_UNIT_MIN
        };
        assert_eq!(next_on_collision, expected_next);

        // Replugging device B finds the exact same service, name, and feth_unit.
        let b_again = store.find_or_insert(
            "2717:ff88:mac:0a:00:00:00:00:02",
            "Xiaomi MIX Fold 3",
            "2717",
            "ff88",
            None,
            Some("0a:00:00:00:00:02".into()),
        );
        assert_eq!(b_again.display_name, "Xiaomi MIX Fold 3 2");
        assert_eq!(b_again.feth_unit, Some(b_unit));
    }
}
