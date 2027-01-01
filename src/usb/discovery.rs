//! Linux-style USB RNDIS device enumeration and descriptor matching.

use nusb::descriptors::{ConfigurationDescriptor, TransferType};
use nusb::transfer::Direction;
use nusb::{Device, DeviceId, DeviceInfo, Speed};
use tracing::debug;

use crate::error::{Error, Result};

const CS_INTERFACE: u8 = 0x24;
const CDC_SUBTYPE_ACM: u8 = 0x02;
const CDC_SUBTYPE_UNION: u8 = 0x06;

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct RndisDeviceInfo {
    pub id: DeviceId,
    pub vendor_id: u16,
    pub product_id: u16,
    pub bus_id: String,
    pub device_address: u8,
    pub manufacturer: Option<String>,
    pub product: Option<String>,
    pub serial_number: Option<String>,
    pub usb_speed: Option<String>,
    pub config_value: u8,
    pub control_if: u8,
    pub control_alt_setting: u8,
    pub data_if: u8,
    pub data_alt_setting: u8,
    pub int_in_ep: Option<u8>,
    pub bulk_in_ep: u8,
    pub bulk_out_ep: u8,
    pub bulk_out_max_packet: usize,
    pub used_android_quirk: bool,
}

impl RndisDeviceInfo {
    pub fn display_name(&self) -> String {
        match (&self.manufacturer, &self.product) {
            (Some(m), Some(p)) if !p.starts_with(m) => format!("{m} {p}"),
            (_, Some(p)) => p.clone(),
            (Some(m), None) => format!("{m} {:04x}:{:04x}", self.vendor_id, self.product_id),
            (None, None) => format!("{:04x}:{:04x}", self.vendor_id, self.product_id),
        }
    }
}

pub fn is_rndis_control_signature(class: u8, subclass: u8, protocol: u8) -> bool {
    matches!(
        (class, subclass, protocol),
        (0x02, 0x02, 0xFF) | (0xE0, 0x01, 0x03) | (0xEF, 0x04, 0x01)
    )
}

pub fn is_cdc_data_signature(class: u8, subclass: u8, protocol: u8) -> bool {
    (class, subclass, protocol) == (0x0A, 0x00, 0x00)
}

pub async fn find_rndis_devices() -> Result<Vec<(DeviceInfo, RndisDeviceInfo)>> {
    find_new_rndis_devices(&std::collections::HashSet::new()).await
}

/// Enumerate connected RNDIS devices, skipping any `DeviceId` already in `known_ids`
/// so active devices are never re-opened during hotplug re-probing.
pub async fn find_new_rndis_devices(
    known_ids: &std::collections::HashSet<DeviceId>,
) -> Result<Vec<(DeviceInfo, RndisDeviceInfo)>> {
    let devices = nusb::list_devices()
        .await
        .map_err(|e| Error::Usb(format!("list_devices failed: {e}")))?;

    let mut found = Vec::new();
    for dev_info in devices {
        if known_ids.contains(&dev_info.id()) {
            continue;
        }
        if let Some(rndis) = probe_device_info(&dev_info).await {
            found.push((dev_info, rndis));
        }
    }
    Ok(found)
}

pub async fn probe_device_info(dev_info: &DeviceInfo) -> Option<RndisDeviceInfo> {
    let maybe_rndis = dev_info.interfaces().any(|iface| {
        is_rndis_control_signature(iface.class(), iface.subclass(), iface.protocol())
    });
    if !maybe_rndis {
        return None;
    }

    let device = match dev_info.open().await {
        Ok(d) => d,
        Err(err) => {
            debug!(
                vid = format_args!("{:04x}", dev_info.vendor_id()),
                pid = format_args!("{:04x}", dev_info.product_id()),
                %err,
                "failed to open candidate USB device during probe"
            );
            return None;
        }
    };

    inspect_opened_device(dev_info, &device)
}

/// Prefer the active configuration so we don't accidentally match an inactive configuration
/// on a composite device.
pub fn inspect_opened_device(dev_info: &DeviceInfo, device: &Device) -> Option<RndisDeviceInfo> {
    if let Ok(active_cfg) = device.active_configuration() {
        if let Some(info) = inspect_configuration(dev_info, &active_cfg) {
            return Some(info);
        }
    }
    for config in device.configurations() {
        if let Some(info) = inspect_configuration(dev_info, &config) {
            return Some(info);
        }
    }
    None
}

fn inspect_configuration(
    dev_info: &DeviceInfo,
    config: &ConfigurationDescriptor<'_>,
) -> Option<RndisDeviceInfo> {
    for iface_group in config.interfaces() {
        for alt in iface_group.alt_settings() {
            let class = alt.class();
            let subclass = alt.subclass();
            let protocol = alt.protocol();

            if !is_rndis_control_signature(class, subclass, protocol) {
                continue;
            }
            if class == 0x02 && looks_like_real_acm_modem(&alt) {
                continue;
            }

            let control_if = alt.interface_number();
            let control_alt_setting = alt.alternate_setting();

            let mut data_match = None;
            let mut used_android_quirk = false;
            if let Some(slave) = union_slave_interface(&alt) {
                if let Some(found) = find_data_endpoints(config, slave) {
                    data_match = Some((slave, found));
                }
            }
            if data_match.is_none() {
                let candidate_data = control_if.saturating_add(1);
                if let Some(found) = find_data_endpoints(config, candidate_data) {
                    data_match = Some((candidate_data, found));
                    used_android_quirk = true;
                }
            }

            let Some((data_if, (data_alt_setting, bulk_in_ep, bulk_out_ep, bulk_out_max_packet))) =
                data_match
            else {
                continue;
            };

            let int_in_ep = alt.endpoints().find_map(|ep| {
                if ep.transfer_type() == TransferType::Interrupt && ep.direction() == Direction::In
                {
                    Some(ep.address())
                } else {
                    None
                }
            });

            return Some(RndisDeviceInfo {
                id: dev_info.id(),
                vendor_id: dev_info.vendor_id(),
                product_id: dev_info.product_id(),
                bus_id: dev_info.bus_id().to_string(),
                device_address: dev_info.device_address(),
                manufacturer: dev_info.manufacturer_string().map(str::to_string),
                product: dev_info.product_string().map(str::to_string),
                serial_number: dev_info.serial_number().map(str::to_string),
                usb_speed: dev_info.speed().map(format_usb_speed),
                config_value: config.configuration_value(),
                control_if,
                control_alt_setting,
                data_if,
                data_alt_setting,
                int_in_ep,
                bulk_in_ep,
                bulk_out_ep,
                bulk_out_max_packet,
                used_android_quirk,
            });
        }
    }
    None
}

fn format_usb_speed(speed: Speed) -> String {
    match speed {
        Speed::Low => "1.5 Mbps".to_string(),
        Speed::Full => "12 Mbps".to_string(),
        Speed::High => "480 Mbps".to_string(),
        Speed::Super => "5 Gbps".to_string(),
        Speed::SuperPlus => "10 Gbps".to_string(),
        _ => format!("{speed:?}"),
    }
}

fn looks_like_real_acm_modem(alt: &nusb::descriptors::InterfaceDescriptor<'_>) -> bool {
    for desc in alt.descriptors() {
        let bytes: &[u8] = &desc;
        if bytes.len() >= 4 && bytes[1] == CS_INTERFACE && bytes[2] == CDC_SUBTYPE_ACM {
            return bytes[3] != 0;
        }
    }
    false
}

fn union_slave_interface(alt: &nusb::descriptors::InterfaceDescriptor<'_>) -> Option<u8> {
    for desc in alt.descriptors() {
        let bytes: &[u8] = &desc;
        if bytes.len() >= 5 && bytes[1] == CS_INTERFACE && bytes[2] == CDC_SUBTYPE_UNION {
            return Some(bytes[4]);
        }
    }
    None
}

fn find_data_endpoints(
    config: &ConfigurationDescriptor<'_>,
    data_if: u8,
) -> Option<(u8, u8, u8, usize)> {
    for iface_group in config.interfaces() {
        for alt in iface_group.alt_settings() {
            if alt.interface_number() != data_if {
                continue;
            }
            if !is_cdc_data_signature(alt.class(), alt.subclass(), alt.protocol()) {
                continue;
            }

            let mut bulk_in = None;
            let mut bulk_out = None;
            let mut bulk_out_max_packet = 512;

            for ep in alt.endpoints() {
                if ep.transfer_type() != TransferType::Bulk {
                    continue;
                }
                match ep.direction() {
                    Direction::In => bulk_in = Some(ep.address()),
                    Direction::Out => {
                        bulk_out = Some(ep.address());
                        bulk_out_max_packet = ep.max_packet_size();
                    }
                }
            }

            if let (Some(bi), Some(bo)) = (bulk_in, bulk_out) {
                return Some((alt.alternate_setting(), bi, bo, bulk_out_max_packet));
            }
        }
    }
    None
}
