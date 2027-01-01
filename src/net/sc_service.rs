//! Register (or reuse) a `feth` interface as a real macOS `SCNetworkService` via
//! `_SCNetworkInterfaceCreateWithBSDName` + `SCPreferences`.
//!
//! - Uses non-blocking `SCPreferencesLock(prefs, 0)` with bounded retries so a contended
//!   SystemConfiguration lock can never stall the daemon indefinitely (H3).
//! - Searches the current macOS Network Location (`SCNetworkSetCopyServices`) first so
//!   multi-location Macs do not accidentally pull services from another location (M1).
//! - Checks all SystemConfiguration commit/apply/establish return values (M2).

use std::ffi::c_void;
use std::ptr;
use std::time::Duration;

use tracing::{info, warn};

use crate::error::{Error, Result};

type CFAllocatorRef = *const c_void;
type CFStringRef = *const c_void;
type CFArrayRef = *const c_void;
type CFDictionaryRef = *const c_void;
type CFMutableDictionaryRef = *mut c_void;
type CFNumberRef = *const c_void;
type SCPreferencesRef = *const c_void;
type SCNetworkInterfaceRef = *const c_void;
type SCNetworkServiceRef = *const c_void;
type SCNetworkSetRef = *const c_void;
type Boolean = u8;
type CFIndex = isize;

const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
const K_CF_NUMBER_SINT32_TYPE: CFIndex = 3;
const LOCK_MAX_ATTEMPTS: usize = 20;
const LOCK_RETRY_DELAY: Duration = Duration::from_millis(100);

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    static kCFTypeDictionaryKeyCallBacks: c_void;
    static kCFTypeDictionaryValueCallBacks: c_void;

    fn CFRelease(cf: *const c_void);
    fn CFStringCreateWithBytes(
        alloc: CFAllocatorRef,
        bytes: *const u8,
        num_bytes: CFIndex,
        encoding: u32,
        is_external_representation: Boolean,
    ) -> CFStringRef;
    fn CFStringGetCString(
        the_string: CFStringRef,
        buffer: *mut u8,
        buffer_size: CFIndex,
        encoding: u32,
    ) -> Boolean;
    fn CFArrayGetCount(the_array: CFArrayRef) -> CFIndex;
    fn CFArrayGetValueAtIndex(the_array: CFArrayRef, idx: CFIndex) -> *const c_void;
    fn CFDictionaryCreateMutable(
        allocator: CFAllocatorRef,
        capacity: CFIndex,
        key_callbacks: *const c_void,
        value_callbacks: *const c_void,
    ) -> CFMutableDictionaryRef;
    fn CFDictionaryCreateMutableCopy(
        allocator: CFAllocatorRef,
        capacity: CFIndex,
        the_dict: CFDictionaryRef,
    ) -> CFMutableDictionaryRef;
    fn CFDictionaryGetValue(the_dict: CFDictionaryRef, key: *const c_void) -> *const c_void;
    fn CFDictionarySetValue(
        the_dict: CFMutableDictionaryRef,
        key: *const c_void,
        value: *const c_void,
    );
    fn CFNumberCreate(
        allocator: CFAllocatorRef,
        the_type: CFIndex,
        value_ptr: *const c_void,
    ) -> CFNumberRef;
}

#[link(name = "SystemConfiguration", kind = "framework")]
unsafe extern "C" {
    fn SCPreferencesCreate(
        allocator: CFAllocatorRef,
        name: CFStringRef,
        prefs_id: CFStringRef,
    ) -> SCPreferencesRef;
    fn SCPreferencesLock(prefs: SCPreferencesRef, wait: Boolean) -> Boolean;
    fn SCPreferencesUnlock(prefs: SCPreferencesRef) -> Boolean;
    fn SCPreferencesCommitChanges(prefs: SCPreferencesRef) -> Boolean;
    fn SCPreferencesApplyChanges(prefs: SCPreferencesRef) -> Boolean;
    fn SCPreferencesPathGetValue(prefs: SCPreferencesRef, path: CFStringRef) -> CFDictionaryRef;
    fn SCPreferencesPathSetValue(
        prefs: SCPreferencesRef,
        path: CFStringRef,
        value: CFDictionaryRef,
    ) -> Boolean;

    // Private SPI in SystemConfiguration.framework since macOS 10.5 — constructs an
    // SCNetworkInterfaceRef for a BSD pseudo-interface (`feth*`) without needing IOKit.
    fn _SCNetworkInterfaceCreateWithBSDName(
        allocator: CFAllocatorRef,
        bsd_name: CFStringRef,
        flags: u32,
    ) -> SCNetworkInterfaceRef;

    fn SCNetworkServiceCreate(
        prefs: SCPreferencesRef,
        interface: SCNetworkInterfaceRef,
    ) -> SCNetworkServiceRef;
    fn SCNetworkServiceSetName(service: SCNetworkServiceRef, name: CFStringRef) -> Boolean;
    fn SCNetworkServiceGetName(service: SCNetworkServiceRef) -> CFStringRef;
    fn SCNetworkServiceGetServiceID(service: SCNetworkServiceRef) -> CFStringRef;
    fn SCNetworkServiceGetInterface(service: SCNetworkServiceRef) -> SCNetworkInterfaceRef;
    fn SCNetworkInterfaceGetBSDName(interface: SCNetworkInterfaceRef) -> CFStringRef;
    fn SCNetworkServiceEstablishDefaultConfiguration(service: SCNetworkServiceRef) -> Boolean;

    fn SCNetworkSetCopyCurrent(prefs: SCPreferencesRef) -> SCNetworkSetRef;
    fn SCNetworkSetGetSetID(set: SCNetworkSetRef) -> CFStringRef;
    fn SCNetworkSetCopyServices(set: SCNetworkSetRef) -> CFArrayRef;
    fn SCNetworkSetAddService(set: SCNetworkSetRef, service: SCNetworkServiceRef) -> Boolean;
}

struct ScopedCF(*const c_void);
impl Drop for ScopedCF {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { CFRelease(self.0) };
        }
    }
}

fn cf_string(s: &str) -> ScopedCF {
    let ptr = unsafe {
        CFStringCreateWithBytes(
            ptr::null(),
            s.as_ptr(),
            s.len() as CFIndex,
            K_CF_STRING_ENCODING_UTF8,
            0,
        )
    };
    ScopedCF(ptr)
}

fn cf_to_string(s: CFStringRef) -> Option<String> {
    if s.is_null() {
        return None;
    }
    let mut buf = [0u8; 512];
    let ok = unsafe {
        CFStringGetCString(
            s,
            buf.as_mut_ptr(),
            buf.len() as CFIndex,
            K_CF_STRING_ENCODING_UTF8,
        )
    };
    if ok == 0 {
        return None;
    }
    let len = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    Some(String::from_utf8_lossy(&buf[..len]).into_owned())
}

/// Acquire `SCPreferencesLock` without blocking indefinitely (H3).
fn try_lock_bounded(prefs: SCPreferencesRef) -> bool {
    for attempt in 0..LOCK_MAX_ATTEMPTS {
        if unsafe { SCPreferencesLock(prefs, 0) } != 0 {
            return true;
        }
        if attempt + 1 < LOCK_MAX_ATTEMPTS {
            std::thread::sleep(LOCK_RETRY_DELAY);
        }
    }
    false
}

/// Register `iface` (`feth*`) as a persistent macOS `SCNetworkService` in the current
/// Network Location, or reuse an existing `SCNetworkService` already in the current
/// location bound to `iface`.
pub fn register_or_reuse_feth_service(iface: &str, display_name: &str) -> Option<String> {
    let app_name = cf_string("easy-rndis");
    let prefs = ScopedCF(unsafe { SCPreferencesCreate(ptr::null(), app_name.0, ptr::null()) });
    if prefs.0.is_null() {
        warn!(iface, "SCPreferencesCreate failed");
        return None;
    }
    if !try_lock_bounded(prefs.0) {
        warn!(iface, "SCPreferencesLock timed out after bounded retries");
        return None;
    }

    let result = (|| -> Option<String> {
        let set = ScopedCF(unsafe { SCNetworkSetCopyCurrent(prefs.0) });
        if set.0.is_null() {
            warn!(iface, "SCNetworkSetCopyCurrent failed");
            return None;
        }

        // 1. Search services in the CURRENT macOS network location first (M1).
        let current_services = ScopedCF(unsafe { SCNetworkSetCopyServices(set.0) });
        if !current_services.0.is_null() {
            let count = unsafe { CFArrayGetCount(current_services.0) };
            for i in 0..count {
                let svc = unsafe { CFArrayGetValueAtIndex(current_services.0, i) };
                let net_if = unsafe { SCNetworkServiceGetInterface(svc) };
                if net_if.is_null() {
                    continue;
                }
                let bsd = cf_to_string(unsafe { SCNetworkInterfaceGetBSDName(net_if) });
                if bsd.as_deref() == Some(iface) {
                    let mut modified = false;
                    // Upgrade legacy `"EasyRNDIS: ... (fethN)"` names to the clean device name
                    // while preserving any custom name the user set in System Settings.
                    if let Some(existing_name) =
                        cf_to_string(unsafe { SCNetworkServiceGetName(svc) })
                    {
                        if existing_name.starts_with("EasyRNDIS: ") {
                            let clean_name = cf_string(display_name);
                            if unsafe { SCNetworkServiceSetName(svc, clean_name.0) } != 0 {
                                modified = true;
                            }
                        }
                    }
                    if modified {
                        if unsafe { SCPreferencesCommitChanges(prefs.0) } == 0
                            || unsafe { SCPreferencesApplyChanges(prefs.0) } == 0
                        {
                            warn!(iface, "SCPreferencesCommit/ApplyChanges failed while renaming service");
                        }
                    }
                    let sid = cf_to_string(unsafe { SCNetworkServiceGetServiceID(svc) });
                    if let Some(ref id) = sid {
                        info!(iface, service_id = %id, "reusing existing macOS SCNetworkService");
                    }
                    return sid;
                }
            }
        }

        // 2. Otherwise create a new SCNetworkService in the current location with default DHCPv4 + IPv6.
        let bsd = cf_string(iface);
        let net_if = ScopedCF(unsafe { _SCNetworkInterfaceCreateWithBSDName(ptr::null(), bsd.0, 0) });
        if net_if.0.is_null() {
            warn!(iface, "_SCNetworkInterfaceCreateWithBSDName failed");
            return None;
        }

        let service = ScopedCF(unsafe { SCNetworkServiceCreate(prefs.0, net_if.0) });
        if service.0.is_null() {
            warn!(iface, "SCNetworkServiceCreate failed");
            return None;
        }

        let name = cf_string(display_name);
        if unsafe { SCNetworkServiceSetName(service.0, name.0) } == 0 {
            warn!(iface, "SCNetworkServiceSetName failed");
        }
        if unsafe { SCNetworkServiceEstablishDefaultConfiguration(service.0) } == 0 {
            warn!(iface, "SCNetworkServiceEstablishDefaultConfiguration failed");
            return None;
        }

        if unsafe { SCNetworkSetAddService(set.0, service.0) } == 0 {
            warn!(iface, "SCNetworkSetAddService failed");
            return None;
        }

        // Enable macOS Low Data Mode by default for new RNDIS devices (matching iPhone USB),
        // unless the user already configured an explicit preference for this interface.
        if let Some(set_id) = cf_to_string(unsafe { SCNetworkSetGetSetID(set.0) }) {
            let pref_path = cf_string(&format!("/Sets/{set_id}/Network/Interface/{iface}"));
            let existing = unsafe { SCPreferencesPathGetValue(prefs.0, pref_path.0) };
            let key = cf_string("EnableLowDataMode");
            let already_set = !existing.is_null()
                && !unsafe { CFDictionaryGetValue(existing, key.0) }.is_null();
            if !already_set {
                let mutable_dict = ScopedCF(if existing.is_null() {
                    unsafe {
                        CFDictionaryCreateMutable(
                            ptr::null(),
                            0,
                            &raw const kCFTypeDictionaryKeyCallBacks,
                            &raw const kCFTypeDictionaryValueCallBacks,
                        )
                    }
                } else {
                    unsafe { CFDictionaryCreateMutableCopy(ptr::null(), 0, existing) }
                });
                let one: i32 = 1;
                let num = ScopedCF(unsafe {
                    CFNumberCreate(
                        ptr::null(),
                        K_CF_NUMBER_SINT32_TYPE,
                        (&raw const one).cast::<c_void>(),
                    )
                });
                if !mutable_dict.0.is_null() && !num.0.is_null() {
                    unsafe {
                        CFDictionarySetValue(
                            mutable_dict.0 as CFMutableDictionaryRef,
                            key.0,
                            num.0,
                        );
                        let _ = SCPreferencesPathSetValue(prefs.0, pref_path.0, mutable_dict.0);
                    }
                }
            }
        }

        if unsafe { SCPreferencesCommitChanges(prefs.0) } == 0
            || unsafe { SCPreferencesApplyChanges(prefs.0) } == 0
        {
            warn!(iface, "SCPreferencesCommit/ApplyChanges failed");
            return None;
        }

        let sid = cf_to_string(unsafe { SCNetworkServiceGetServiceID(service.0) });
        if let Some(ref id) = sid {
            info!(iface, service_id = %id, name = %display_name, "registered persistent macOS SCNetworkService");
        }
        sid
    })();

    unsafe { SCPreferencesUnlock(prefs.0) };
    result
}

/// Enable or disable macOS Low Data Mode (`EnableLowDataMode` = 1/0) persistently for `iface`
/// in the current macOS Network Location, preserving all other interface keys (such as
/// `DisablePrivateRelay`). macOS immediately applies the kernel `constrained` flag to `iface`.
pub fn set_low_data_mode(iface: &str, enabled: bool) -> Result<()> {
    let valid_iface = iface
        .strip_prefix("feth")
        .is_some_and(|rest| !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit()));
    if !valid_iface {
        return Err(Error::Net(format!(
            "low-data-mode only supports EasyRNDIS feth interfaces, got '{iface}'"
        )));
    }

    let app_name = cf_string("easy-rndis");
    let prefs = ScopedCF(unsafe { SCPreferencesCreate(ptr::null(), app_name.0, ptr::null()) });
    if prefs.0.is_null() {
        return Err(Error::Net("SCPreferencesCreate failed".into()));
    }
    if !try_lock_bounded(prefs.0) {
        return Err(Error::Net(
            "SCPreferencesLock timed out after bounded retries".into(),
        ));
    }

    let result = (|| -> Result<()> {
        let set = ScopedCF(unsafe { SCNetworkSetCopyCurrent(prefs.0) });
        if set.0.is_null() {
            return Err(Error::Net("SCNetworkSetCopyCurrent failed".into()));
        }
        let set_id = cf_to_string(unsafe { SCNetworkSetGetSetID(set.0) })
            .ok_or_else(|| Error::Net("SCNetworkSetGetSetID failed".into()))?;

        let pref_path = cf_string(&format!("/Sets/{set_id}/Network/Interface/{iface}"));
        let existing = unsafe { SCPreferencesPathGetValue(prefs.0, pref_path.0) };
        let mutable_dict = ScopedCF(if existing.is_null() {
            unsafe {
                CFDictionaryCreateMutable(
                    ptr::null(),
                    0,
                    &raw const kCFTypeDictionaryKeyCallBacks,
                    &raw const kCFTypeDictionaryValueCallBacks,
                )
            }
        } else {
            unsafe { CFDictionaryCreateMutableCopy(ptr::null(), 0, existing) }
        });
        if mutable_dict.0.is_null() {
            return Err(Error::Net("failed to allocate interface dictionary".into()));
        }

        let key = cf_string("EnableLowDataMode");
        let val_i32: i32 = i32::from(enabled);
        let num = ScopedCF(unsafe {
            CFNumberCreate(
                ptr::null(),
                K_CF_NUMBER_SINT32_TYPE,
                (&raw const val_i32).cast::<c_void>(),
            )
        });
        if num.0.is_null() {
            return Err(Error::Net("CFNumberCreate failed".into()));
        }

        unsafe {
            CFDictionarySetValue(mutable_dict.0 as CFMutableDictionaryRef, key.0, num.0);
        }

        if unsafe { SCPreferencesPathSetValue(prefs.0, pref_path.0, mutable_dict.0) } == 0 {
            return Err(Error::Net("SCPreferencesPathSetValue failed".into()));
        }
        if unsafe { SCPreferencesCommitChanges(prefs.0) } == 0
            || unsafe { SCPreferencesApplyChanges(prefs.0) } == 0
        {
            return Err(Error::Net("SCPreferencesCommit/ApplyChanges failed".into()));
        }

        info!(iface, enabled, "updated macOS Low Data Mode");
        Ok(())
    })();

    unsafe { SCPreferencesUnlock(prefs.0) };
    result
}
