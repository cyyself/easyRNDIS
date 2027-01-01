//! Multi-device RNDIS manager, supervised per-device worker with bounded retry,
//! persistent `feth` unit mapping, native macOS `SCNetworkService` registration,
//! and status/logs Unix socket IPC handler.

use std::collections::{HashMap, HashSet};
use std::future::poll_fn;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};

use futures_core::Stream;
use nusb::hotplug::HotplugEvent;
use nusb::transfer::{Buffer, Bulk, In, Out};
use nusb::{DeviceId, DeviceInfo};
use tokio::io::{Interest, unix::AsyncFd};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinHandle;
use tracing::{debug, error, info, warn};

use crate::error::{Error, Result};
use crate::ipc::{
    DEFAULT_SOCKET_PATH, DeviceStatusDto, ManagerCommand, bind_unix_socket, run_ipc_server,
};
use crate::net::bpf::{BpfFrameIter, BpfLink, append_bpf_write_record};
use crate::net::config::{LiveNetworkState, query_live_state};
use crate::net::feth::{FethPair, format_mac, reclaim_orphaned_pair};
use crate::net::sc_service::{register_or_reuse_feth_service, set_low_data_mode};
use crate::rndis::packet::{RxPacketIter, append_tx_packet, encode_tx_packet, finalize_tx_batch};
use crate::rndis::session::RndisControl;
use crate::store::ServiceStore;
use crate::usb::discovery::{
    RndisDeviceInfo, find_new_rndis_devices, find_rndis_devices, probe_device_info,
};

/// Reply from manager after MAC identity reconciliation:
/// `(resolved_display_name, preferred_feth_unit, other_devices_reserved_units)`.
type IdentityReply = Option<(String, Option<u32>, Vec<u32>)>;
type MacReport = (DeviceId, Option<String>, oneshot::Sender<IdentityReply>);
/// Worker completion notification: `(usb_id, generation, was_error, ran_healthy)`.
type WorkerExitEvent = (DeviceId, u64, bool, bool);

const RX_INFLIGHT_TRANSFERS: usize = 16;
const RX_BATCH_MAX_COMPLETIONS: usize = 4;
const RX_BATCH_MAX_PACKETS: usize = 64;
const RX_BATCH_MAX_BYTES: usize = 96 * 1024;
const TX_INFLIGHT_TRANSFERS: usize = 8;
const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(5);
const LIVE_STATE_REFRESH_INTERVAL: Duration = Duration::from_secs(2);
const HEALTHY_LINK_STABILITY: Duration = Duration::from_secs(15);
const MAX_WORKER_RETRIES: u32 = 5;

#[derive(Debug, Clone)]
pub struct ManagerConfig {
    pub adopt_device_mac: bool,
    pub socket_path: PathBuf,
    pub store_path: PathBuf,
}

impl Default for ManagerConfig {
    fn default() -> Self {
        Self {
            adopt_device_mac: true,
            socket_path: PathBuf::from(DEFAULT_SOCKET_PATH),
            store_path: ServiceStore::default_path(),
        }
    }
}

#[derive(Default)]
struct TrafficCounters {
    rx_bytes: AtomicU64,
    tx_bytes: AtomicU64,
    rx_packets: AtomicU64,
    tx_packets: AtomicU64,
}

#[derive(Default, Clone)]
struct LiveRuntimeInfo {
    interface: Option<String>,
    mac_address: Option<String>,
    mtu: u32,
    net_state: LiveNetworkState,
}

/// Scope guard ensuring `live.interface` and `net_state` are cleared on every worker exit.
struct LiveStateGuard {
    live: Arc<Mutex<LiveRuntimeInfo>>,
}

impl Drop for LiveStateGuard {
    fn drop(&mut self) {
        if let Ok(mut l) = self.live.lock() {
            l.interface = None;
            l.net_state = LiveNetworkState::default();
        }
    }
}

struct ConnectedAttachment {
    usb_id: DeviceId,
    generation: u64,
    identity_resolved: bool,
    retry_count: u32,
    dev_info: DeviceInfo,
    rndis_info: RndisDeviceInfo,
    live: Arc<Mutex<LiveRuntimeInfo>>,
    counters: Arc<TrafficCounters>,
    stop_tx: Option<watch::Sender<bool>>,
    handle: Option<JoinHandle<()>>,
}

struct ManagedService {
    service_key: String,
    attachment: Option<ConnectedAttachment>,
}

impl ManagedService {
    fn start_worker(
        &mut self,
        display_name: String,
        config: &ManagerConfig,
        store_notify_tx: mpsc::UnboundedSender<MacReport>,
        worker_exited_tx: mpsc::UnboundedSender<WorkerExitEvent>,
    ) {
        let Some(att) = self.attachment.as_mut() else {
            return;
        };
        if att.handle.as_ref().is_some_and(|h| !h.is_finished()) {
            return;
        }

        let (stop_tx, stop_rx) = watch::channel(false);
        let dev_info = att.dev_info.clone();
        let rndis_info = att.rndis_info.clone();
        let adopt_device_mac = config.adopt_device_mac;
        let live = Arc::clone(&att.live);
        let counters = Arc::clone(&att.counters);
        let usb_id = att.usb_id;
        let generation = att.generation;

        let handle = tokio::spawn(async move {
            let (res, ran_healthy) = run_device_worker(
                display_name,
                dev_info,
                rndis_info,
                adopt_device_mac,
                live,
                counters,
                store_notify_tx,
                stop_rx,
            )
            .await;
            let was_error = match res {
                Ok(()) => false,
                Err(err) => {
                    error!(%err, "device worker exited with error");
                    true
                }
            };
            let _ = worker_exited_tx.send((usb_id, generation, was_error, ran_healthy));
        });

        att.stop_tx = Some(stop_tx);
        att.handle = Some(handle);
    }

    /// Signal stop and detach the worker join into a background task so disconnecting one
    /// device can never stall the manager's event loop (H3).
    fn stop_worker_detached(&mut self) {
        if let Some(att) = self.attachment.as_mut() {
            if let Some(tx) = att.stop_tx.take() {
                let _ = tx.send(true);
            }
            if let Some(handle) = att.handle.take() {
                tokio::spawn(async move {
                    let _ = handle.await;
                });
            }
        }
    }

    async fn stop_worker_bounded(&mut self, timeout: Duration) {
        if let Some(att) = self.attachment.as_mut() {
            if let Some(tx) = att.stop_tx.take() {
                let _ = tx.send(true);
            }
            if let Some(handle) = att.handle.take() {
                if tokio::time::timeout(timeout, handle).await.is_err() {
                    warn!(service_key = %self.service_key, "worker shutdown timed out");
                }
            }
        }
    }

    fn is_worker_running(&self) -> bool {
        self.attachment
            .as_ref()
            .and_then(|a| a.handle.as_ref())
            .is_some_and(|h| !h.is_finished())
    }
}

/// Run the multi-device RNDIS daemon + Unix socket IPC server until `shutdown` signals `true`.
pub async fn run_manager(
    config: ManagerConfig,
    mut shutdown: watch::Receiver<bool>,
) -> Result<()> {
    if unsafe { libc::geteuid() } != 0 {
        return Err(Error::Permission(
            "easy-rndis must be run as root (sudo) to create feth interfaces and open /dev/bpf*"
                .into(),
        ));
    }

    let (ipc_listener, _socket_cleanup) = bind_unix_socket(&config.socket_path)?;
    let (cmd_tx, mut cmd_rx) = mpsc::channel::<ManagerCommand>(64);
    let ipc_task = tokio::spawn(run_ipc_server(ipc_listener, cmd_tx, shutdown.clone()));

    let mut store = ServiceStore::load(&config.store_path);
    let mut services: HashMap<String, ManagedService> = HashMap::new();
    let mut usb_to_service_key: HashMap<DeviceId, String> = HashMap::new();
    let mut next_generation: u64 = 1;

    // Reclaim any orphaned EasyRNDIS `feth` pairs left behind by an abrupt prior crash (HIGH-2)
    // before spawning workers, while leaving macOS SCNetworkService entries intact.
    let saved_units: Vec<u32> = store.services.iter().filter_map(|s| s.feth_unit).collect();
    if !saved_units.is_empty() {
        let _ = tokio::task::spawn_blocking(move || {
            for unit in saved_units {
                reclaim_orphaned_pair(unit);
            }
        })
        .await;
    }

    for saved in &store.services {
        services.insert(
            saved.service_key.clone(),
            ManagedService {
                service_key: saved.service_key.clone(),
                attachment: None,
            },
        );
    }

    let (mac_tx, mut mac_rx) = mpsc::unbounded_channel::<MacReport>();
    let (worker_exited_tx, mut worker_exited_rx) = mpsc::unbounded_channel::<WorkerExitEvent>();
    let (retry_tx, mut retry_rx) = mpsc::unbounded_channel::<(DeviceId, u64)>();
    let (rescan_tx, mut rescan_rx) = mpsc::unbounded_channel::<()>();
    let mut periodic_scan = tokio::time::interval(Duration::from_secs(5));
    periodic_scan.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    periodic_scan.tick().await;

    let mut hotplug =
        nusb::watch_devices().map_err(|e| Error::Usb(format!("watch_devices failed: {e}")))?;

    let initial = find_rndis_devices().await?;
    if initial.is_empty() {
        info!("no RNDIS devices currently connected; waiting for USB hotplug...");
    } else {
        info!(count = initial.len(), "found connected RNDIS device(s)");
    }
    for (dev_info, rndis_info) in initial {
        let generation = next_generation;
        next_generation += 1;
        attach_usb_device(
            dev_info,
            rndis_info,
            generation,
            &mut store,
            &mut services,
            &mut usb_to_service_key,
            &config,
            &mac_tx,
            &worker_exited_tx,
        );
    }
    store.save(&config.store_path);

    loop {
        tokio::select! {
            _ = shutdown.changed() => {
                if *shutdown.borrow() {
                    info!("shutdown requested; stopping all device workers...");
                    break;
                }
            }
            Some((usb_id, generation, was_error, ran_healthy)) = worker_exited_rx.recv() => {
                // Supervise unexpected worker exits with bounded exponential backoff (H4).
                // Only reset retry_count if the worker stayed healthy for >= HEALTHY_LINK_STABILITY.
                if !was_error {
                    continue;
                }
                let Some(service_key) = usb_to_service_key.get(&usb_id).cloned() else {
                    continue;
                };
                if let Some(managed) = services.get_mut(&service_key) {
                    if let Some(att) = managed.attachment.as_mut() {
                        if att.usb_id == usb_id && att.generation == generation {
                            att.handle = None;
                            att.stop_tx = None;
                            att.identity_resolved = false;
                            if ran_healthy {
                                att.retry_count = 0;
                            }
                            if att.retry_count < MAX_WORKER_RETRIES {
                                let delay_secs = 1u64 << att.retry_count;
                                att.retry_count += 1;
                                let attempt = att.retry_count;
                                warn!(
                                    service_key = %service_key,
                                    attempt,
                                    max = MAX_WORKER_RETRIES,
                                    delay_secs,
                                    "device worker failed while USB device still attached; scheduling retry"
                                );
                                let tx = retry_tx.clone();
                                tokio::spawn(async move {
                                    tokio::time::sleep(Duration::from_secs(delay_secs)).await;
                                    let _ = tx.send((usb_id, generation));
                                });
                            } else {
                                error!(
                                    service_key = %service_key,
                                    "device worker exceeded max retries; waiting for USB replug"
                                );
                            }
                        }
                    }
                }
            }
            Some((usb_id, generation)) = retry_rx.recv() => {
                let Some(service_key) = usb_to_service_key.get(&usb_id).cloned() else {
                    continue;
                };
                let display_name = store
                    .services
                    .iter()
                    .find(|s| s.service_key == service_key)
                    .map(|s| s.display_name.clone())
                    .unwrap_or_else(|| service_key.clone());
                if let Some(managed) = services.get_mut(&service_key) {
                    let should_restart = managed.attachment.as_ref().is_some_and(|att| {
                        att.usb_id == usb_id
                            && att.generation == generation
                            && !att.handle.as_ref().is_some_and(|h| !h.is_finished())
                    });
                    if should_restart {
                        info!(service_key = %service_key, "retrying RNDIS device worker");
                        managed.start_worker(
                            display_name,
                            &config,
                            mac_tx.clone(),
                            worker_exited_tx.clone(),
                        );
                    }
                }
            }
            Some((usb_id, maybe_mac, proceed_reply)) = mac_rx.recv() => {
                let Some(service_key) = usb_to_service_key.get(&usb_id).cloned() else {
                    let _ = proceed_reply.send(None);
                    continue;
                };
                let mut active_key = service_key.clone();

                if let Some(ref mac) = maybe_mac {
                    if let Some(saved_idx) = store.services.iter().position(|s| s.service_key == service_key) {
                        let vid = store.services[saved_idx].vendor_id.clone();
                        let pid = store.services[saved_idx].product_id.clone();
                        let mac_key = format!("{vid}:{pid}:mac:{mac}");

                        if service_key.contains(":loc:") {
                            let existing_match = store
                                .services
                                .iter()
                                .position(|s| {
                                    s.service_key == mac_key
                                        || (s.vendor_id == vid
                                            && s.product_id == pid
                                            && s.mac_address.as_deref() == Some(mac.as_str()))
                                })
                                .filter(|&i| i != saved_idx);

                            if let Some(existing_idx) = existing_match {
                                let target_key = store.services[existing_idx].service_key.clone();
                                let target_att_state = services
                                    .get(&target_key)
                                    .and_then(|m| m.attachment.as_ref())
                                    .map(|a| (a.usb_id, a.identity_resolved));

                                match target_att_state {
                                    None => {
                                        // Target remembered service is offline: merge `:loc:` into it.
                                        store.services.remove(saved_idx);
                                        if let Some(mut managed) = services.remove(&service_key) {
                                            managed.service_key = target_key.clone();
                                            if let Some(att) = managed.attachment.as_ref() {
                                                usb_to_service_key.insert(att.usb_id, target_key.clone());
                                            }
                                            services.insert(target_key.clone(), managed);
                                        }
                                        active_key = target_key;
                                        store.save(&config.store_path);
                                    }
                                    Some((occ_id, false)) if occ_id != usb_id => {
                                        // Only swap if the occupant has NOT yet resolved its own
                                        // identity / created feth (H2).
                                        if let (Some(mut loc_m), Some(mut target_m)) =
                                            (services.remove(&service_key), services.remove(&target_key))
                                        {
                                            std::mem::swap(&mut loc_m.attachment, &mut target_m.attachment);
                                            if let Some(att) = target_m.attachment.as_ref() {
                                                usb_to_service_key.insert(att.usb_id, target_key.clone());
                                            }
                                            if let Some(att) = loc_m.attachment.as_ref() {
                                                usb_to_service_key.insert(att.usb_id, service_key.clone());
                                            }
                                            services.insert(service_key.clone(), loc_m);
                                            services.insert(target_key.clone(), target_m);
                                            active_key = target_key;
                                        }
                                    }
                                    Some((occ_id, true)) if occ_id != usb_id => {
                                        // Target already has a running, resolved device with the same MAC:
                                        // keep this second device on its own distinct `:loc:` key so we
                                        // never disrupt the running worker (H2).
                                        warn!(
                                            target_key = %target_key,
                                            service_key = %service_key,
                                            mac = %mac,
                                            "duplicate MAC collision with already-active device; keeping separate service"
                                        );
                                    }
                                    _ => {}
                                }
                            } else if !store.services.iter().any(|s| s.service_key == mac_key) {
                                store.services[saved_idx].service_key = mac_key.clone();
                                // Recompute deterministic hashed feth_unit from the permanent `:mac:` key.
                                store.services[saved_idx].feth_unit = None;
                                let hashed_unit = store.allocate_feth_unit(&mac_key);
                                store.services[saved_idx].feth_unit = Some(hashed_unit);
                                if let Some(mut managed) = services.remove(&service_key) {
                                    managed.service_key = mac_key.clone();
                                    if let Some(att) = managed.attachment.as_ref() {
                                        usb_to_service_key.insert(att.usb_id, mac_key.clone());
                                    }
                                    services.insert(mac_key.clone(), managed);
                                }
                                active_key = mac_key;
                                store.save(&config.store_path);
                            }
                        } else {
                            // Serial-keyed entry: preserve stable serial identity even when Android
                            // rotates its randomized RNDIS MAC across tether toggles/reboots (HIGH-3).
                            // Only migrate to an existing offline MAC-matched record if that exact
                            // MAC was already saved under another service (established serial collision).
                            let existing_mac_match = store
                                .services
                                .iter()
                                .position(|s| {
                                    s.service_key == mac_key
                                        || (s.vendor_id == vid
                                            && s.product_id == pid
                                            && s.mac_address.as_deref() == Some(mac.as_str()))
                                })
                                .filter(|&i| i != saved_idx);

                            if let Some(existing_idx) = existing_mac_match {
                                let dest_key = store.services[existing_idx].service_key.clone();
                                let dest_offline = services
                                    .get(&dest_key)
                                    .and_then(|m| m.attachment.as_ref())
                                    .is_none();

                                if dest_offline {
                                    let serial = store.services[saved_idx].serial.clone();
                                    let moved = services
                                        .get_mut(&service_key)
                                        .and_then(|orig| orig.attachment.take());

                                    if let Some(att) = moved {
                                        let base_name = att.rndis_info.display_name();
                                        let actual_key = store
                                            .find_or_insert(
                                                &dest_key,
                                                &base_name,
                                                &vid,
                                                &pid,
                                                serial,
                                                Some(mac.clone()),
                                            )
                                            .service_key
                                            .clone();
                                        usb_to_service_key.insert(att.usb_id, actual_key.clone());
                                        services.insert(
                                            actual_key.clone(),
                                            ManagedService {
                                                service_key: actual_key.clone(),
                                                attachment: Some(att),
                                            },
                                        );
                                        active_key = actual_key;
                                        store.save(&config.store_path);
                                    }
                                }
                            }
                        }
                    }
                }

                // Mark attachment identity as resolved (retry_count is only reset after sustained link health).
                if let Some(att) = services
                    .get_mut(&active_key)
                    .and_then(|m| m.attachment.as_mut())
                {
                    att.identity_resolved = true;
                }

                let reserved_other_units: Vec<u32> = store
                    .services
                    .iter()
                    .filter(|s| s.service_key != active_key)
                    .filter_map(|s| s.feth_unit)
                    .collect();

                let mut needs_save = false;
                let reply = if let Some(saved) = store.services.iter_mut().find(|s| s.service_key == active_key) {
                    if let Some(mac) = maybe_mac {
                        if saved.mac_address.as_deref() != Some(mac.as_str()) {
                            saved.mac_address = Some(mac);
                            needs_save = true;
                        }
                    }
                    Some((saved.display_name.clone(), saved.feth_unit, reserved_other_units))
                } else {
                    None
                };
                if needs_save {
                    store.save(&config.store_path);
                }

                let _ = proceed_reply.send(reply);
            }
            Some(cmd) = cmd_rx.recv() => {
                match cmd {
                    ManagerCommand::GetStatus { reply } => {
                        let list = build_device_dtos(&store, &services);
                        let _ = reply.send(list);
                    }
                    ManagerCommand::SetLowDataMode { id, enabled, reply } => {
                        let target_iface = services
                            .get(&id)
                            .and_then(|m| m.attachment.as_ref())
                            .and_then(|a| a.live.lock().ok())
                            .and_then(|l| l.interface.clone())
                            .or_else(|| {
                                store
                                    .services
                                    .iter()
                                    .find(|s| s.service_key == id)
                                    .and_then(|s| s.feth_unit.map(|u| format!("feth{u}")))
                            });
                        let live_arc = services
                            .get(&id)
                            .and_then(|m| m.attachment.as_ref())
                            .map(|a| Arc::clone(&a.live));

                        match target_iface {
                            Some(iface) => {
                                tokio::spawn(async move {
                                    let res = tokio::task::spawn_blocking(move || {
                                        set_low_data_mode(&iface, enabled)
                                    })
                                    .await
                                    .unwrap_or_else(|e| {
                                        Err(Error::Net(format!("low-data-mode join error: {e}")))
                                    });
                                    if res.is_ok() {
                                        if let Some(live) = live_arc {
                                            if let Ok(mut g) = live.lock() {
                                                g.net_state.low_data_mode = enabled;
                                            }
                                        }
                                    }
                                    let _ = reply.send(res);
                                });
                            }
                            None => {
                                let _ = reply.send(Err(Error::Net(format!(
                                    "unknown RNDIS device: {id}"
                                ))));
                            }
                        }
                    }
                }
            }
            event = poll_fn(|cx| Pin::new(&mut hotplug).poll_next(cx)) => {
                let Some(event) = event else {
                    warn!("USB hotplug stream ended");
                    break;
                };
                match event {
                    HotplugEvent::Connected(dev_info) => {
                        let id = dev_info.id();
                        if usb_to_service_key.contains_key(&id) {
                            continue;
                        }
                        if let Some(rndis_info) = probe_device_info(&dev_info).await {
                            info!(
                                device = %rndis_info.display_name(),
                                bus = %rndis_info.bus_id,
                                addr = rndis_info.device_address,
                                "RNDIS device connected"
                            );
                            let generation = next_generation;
                            next_generation += 1;
                            attach_usb_device(
                                dev_info,
                                rndis_info,
                                generation,
                                &mut store,
                                &mut services,
                                &mut usb_to_service_key,
                                &config,
                                &mac_tx,
                                &worker_exited_tx,
                            );
                            store.save(&config.store_path);
                        } else {
                            // On macOS IOKit, kIOFirstMatchNotification often fires before child
                            // IOUSBHostInterface nodes appear in IORegistry (so interfaces() is
                            // momentarily empty). Re-scan after short delays to catch it immediately.
                            let tx = rescan_tx.clone();
                            tokio::spawn(async move {
                                tokio::time::sleep(Duration::from_millis(300)).await;
                                let _ = tx.send(());
                                tokio::time::sleep(Duration::from_millis(800)).await;
                                let _ = tx.send(());
                            });
                        }
                    }
                    HotplugEvent::Disconnected(id) => {
                        if let Some(service_key) = usb_to_service_key.remove(&id) {
                            if let Some(managed) = services.get_mut(&service_key) {
                                info!(service_key, "RNDIS device disconnected; stopping worker");
                                managed.stop_worker_detached();
                                managed.attachment = None;
                            }
                        }
                    }
                }
            }
            Some(()) = rescan_rx.recv() => {
                // Drain any coalesced rescan triggers before scanning.
                while rescan_rx.try_recv().is_ok() {}
                let known: HashSet<DeviceId> = usb_to_service_key.keys().copied().collect();
                if let Ok(found) = find_new_rndis_devices(&known).await {
                    let mut attached_any = false;
                    for (dev_info, rndis_info) in found {
                        if usb_to_service_key.contains_key(&dev_info.id()) {
                            continue;
                        }
                        info!(
                            device = %rndis_info.display_name(),
                            bus = %rndis_info.bus_id,
                            addr = rndis_info.device_address,
                            "RNDIS device discovered on hotplug rescan"
                        );
                        let generation = next_generation;
                        next_generation += 1;
                        attach_usb_device(
                            dev_info,
                            rndis_info,
                            generation,
                            &mut store,
                            &mut services,
                            &mut usb_to_service_key,
                            &config,
                            &mac_tx,
                            &worker_exited_tx,
                        );
                        attached_any = true;
                    }
                    if attached_any {
                        store.save(&config.store_path);
                    }
                }
            }
            _ = periodic_scan.tick() => {
                let known: HashSet<DeviceId> = usb_to_service_key.keys().copied().collect();
                if let Ok(found) = find_new_rndis_devices(&known).await {
                    let mut attached_any = false;
                    for (dev_info, rndis_info) in found {
                        if usb_to_service_key.contains_key(&dev_info.id()) {
                            continue;
                        }
                        info!(
                            device = %rndis_info.display_name(),
                            bus = %rndis_info.bus_id,
                            addr = rndis_info.device_address,
                            "RNDIS device discovered on periodic rescan"
                        );
                        let generation = next_generation;
                        next_generation += 1;
                        attach_usb_device(
                            dev_info,
                            rndis_info,
                            generation,
                            &mut store,
                            &mut services,
                            &mut usb_to_service_key,
                            &config,
                            &mac_tx,
                            &worker_exited_tx,
                        );
                        attached_any = true;
                    }
                    if attached_any {
                        store.save(&config.store_path);
                    }
                }
            }
        }
    }

    for (_, managed) in &mut services {
        managed.stop_worker_bounded(Duration::from_secs(3)).await;
    }
    ipc_task.abort();
    let _ = ipc_task.await;

    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn attach_usb_device(
    dev_info: DeviceInfo,
    rndis_info: RndisDeviceInfo,
    generation: u64,
    store: &mut ServiceStore,
    services: &mut HashMap<String, ManagedService>,
    usb_to_service_key: &mut HashMap<DeviceId, String>,
    config: &ManagerConfig,
    mac_tx: &mpsc::UnboundedSender<MacReport>,
    worker_exited_tx: &mpsc::UnboundedSender<WorkerExitEvent>,
) {
    let vid = format!("{:04x}", rndis_info.vendor_id);
    let pid = format!("{:04x}", rndis_info.product_id);
    let fallback = format!("{}:{}", rndis_info.bus_id, rndis_info.device_address);
    let mut key = ServiceStore::make_service_key(
        &vid,
        &pid,
        rndis_info.serial_number.as_deref(),
        None,
        &fallback,
    );
    if services
        .get(&key)
        .and_then(|m| m.attachment.as_ref())
        .is_some_and(|a| a.usb_id != rndis_info.id)
    {
        key = format!("{vid}:{pid}:loc:{fallback}");
    }

    let saved = store.find_or_insert(
        &key,
        &rndis_info.display_name(),
        &vid,
        &pid,
        rndis_info.serial_number.clone(),
        None,
    );
    let service_key = saved.service_key.clone();
    let display_name = saved.display_name.clone();

    let usb_id = rndis_info.id;
    let attachment = ConnectedAttachment {
        usb_id,
        generation,
        identity_resolved: false,
        retry_count: 0,
        dev_info,
        rndis_info,
        live: Arc::new(Mutex::new(LiveRuntimeInfo {
            mtu: 1500,
            ..Default::default()
        })),
        counters: Arc::new(TrafficCounters::default()),
        stop_tx: None,
        handle: None,
    };

    let managed = services
        .entry(service_key.clone())
        .or_insert_with(|| ManagedService {
            service_key: service_key.clone(),
            attachment: None,
        });
    managed.attachment = Some(attachment);
    usb_to_service_key.insert(usb_id, service_key);

    managed.start_worker(display_name, config, mac_tx.clone(), worker_exited_tx.clone());
}

fn build_device_dtos(
    store: &ServiceStore,
    services: &HashMap<String, ManagedService>,
) -> Vec<DeviceStatusDto> {
    let mut list = Vec::with_capacity(store.services.len());
    for saved in &store.services {
        let managed = services.get(&saved.service_key);
        let connected = managed.and_then(|m| m.attachment.as_ref()).is_some();
        let active = managed.is_some_and(ManagedService::is_worker_running);

        let (bus_id, device_address, usb_speed, live, rx_b, tx_b, rx_p, tx_p) =
            if let Some(att) = managed.and_then(|m| m.attachment.as_ref()) {
                let live_info = att.live.lock().map(|l| l.clone()).unwrap_or_default();
                (
                    att.rndis_info.bus_id.clone(),
                    att.rndis_info.device_address,
                    att.rndis_info.usb_speed.clone(),
                    live_info,
                    att.counters.rx_bytes.load(Ordering::Relaxed),
                    att.counters.tx_bytes.load(Ordering::Relaxed),
                    att.counters.rx_packets.load(Ordering::Relaxed),
                    att.counters.tx_packets.load(Ordering::Relaxed),
                )
            } else {
                (
                    String::new(),
                    0,
                    None,
                    LiveRuntimeInfo {
                        mtu: 1500,
                        ..Default::default()
                    },
                    0,
                    0,
                    0,
                    0,
                )
            };

        let net = &live.net_state;
        let expected_iface = saved.feth_unit.map(|u| format!("feth{u}"));

        list.push(DeviceStatusDto {
            id: saved.service_key.clone(),
            name: saved.display_name.clone(),
            vendor_id: saved.vendor_id.clone(),
            product_id: saved.product_id.clone(),
            bus_id,
            device_address,
            serial: saved.serial.clone(),
            usb_speed,
            interface: if active { live.interface } else { expected_iface },
            connected,
            active,
            mac_address: live.mac_address.or_else(|| saved.mac_address.clone()),
            mtu: if live.mtu > 0 { live.mtu } else { 1500 },
            ipv4_address: if active { net.ipv4_address.clone() } else { None },
            ipv4_netmask: if active { net.ipv4_netmask.clone() } else { None },
            ipv4_router: if active { net.ipv4_router.clone() } else { None },
            ipv6_addresses: if active { net.ipv6_addresses.clone() } else { Vec::new() },
            ipv6_prefix_length: if active { net.ipv6_prefix_length } else { None },
            ipv6_router: if active { net.ipv6_router.clone() } else { None },
            dns_servers: if active { net.dns_servers.clone() } else { Vec::new() },
            search_domains: if active { net.search_domains.clone() } else { Vec::new() },
            low_data_mode: if active { net.low_data_mode } else { false },
            rx_bytes: rx_b,
            tx_bytes: tx_b,
            rx_packets: rx_p,
            tx_packets: tx_p,
        });
    }

    list.sort_by(|a, b| b.connected.cmp(&a.connected).then_with(|| a.name.cmp(&b.name)));
    list
}

#[allow(clippy::too_many_arguments)]
async fn run_device_worker(
    display_name: String,
    dev_info: DeviceInfo,
    info: RndisDeviceInfo,
    adopt_device_mac: bool,
    live: Arc<Mutex<LiveRuntimeInfo>>,
    counters: Arc<TrafficCounters>,
    mac_tx: mpsc::UnboundedSender<MacReport>,
    external_stop: watch::Receiver<bool>,
) -> (Result<()>, bool) {
    let mut ran_healthy = false;
    let res = run_device_worker_inner(
        display_name,
        dev_info,
        info,
        adopt_device_mac,
        live,
        counters,
        mac_tx,
        external_stop,
        &mut ran_healthy,
    )
    .await;
    (res, ran_healthy)
}

#[allow(clippy::too_many_arguments)]
async fn run_device_worker_inner(
    mut display_name: String,
    dev_info: DeviceInfo,
    info: RndisDeviceInfo,
    adopt_device_mac: bool,
    live: Arc<Mutex<LiveRuntimeInfo>>,
    counters: Arc<TrafficCounters>,
    mac_tx: mpsc::UnboundedSender<MacReport>,
    mut external_stop: watch::Receiver<bool>,
    ran_healthy: &mut bool,
) -> Result<()> {
    let _live_guard = LiveStateGuard {
        live: Arc::clone(&live),
    };

    let label = format!(
        "{display_name} (bus {}, addr {})",
        info.bus_id, info.device_address
    );

    // 1. Open USB device and claim Control + Data interfaces.
    let device = dev_info
        .open()
        .await
        .map_err(|e| Error::Usb(format!("{label}: open failed: {e}")))?;

    let control_if = device
        .claim_interface(info.control_if)
        .await
        .map_err(|e| {
            Error::Usb(format!(
                "{label}: claim control if {} failed: {e}",
                info.control_if
            ))
        })?;
    if info.control_alt_setting != 0 {
        let _ = control_if.set_alt_setting(info.control_alt_setting).await;
    }

    let data_if = device.claim_interface(info.data_if).await.map_err(|e| {
        Error::Usb(format!(
            "{label}: claim data if {} failed: {e}",
            info.data_if
        ))
    })?;
    if info.data_alt_setting != 0 {
        data_if
            .set_alt_setting(info.data_alt_setting)
            .await
            .map_err(|e| {
                Error::Usb(format!(
                    "{label}: set data alt setting {} failed: {e}",
                    info.data_alt_setting
                ))
            })?;
    }

    // 2. RNDIS control handshake & MAC identity reconciliation.
    let mut rndis_ctl = RndisControl::new(control_if, info.control_if);
    let negotiated = rndis_ctl.initialize().await?;

    let negotiated_mac_str = negotiated.mac_address.map(|m| format_mac(&m));
    if let Some(ref mac) = negotiated_mac_str {
        info!(device = %label, mac = %mac, mtu = negotiated.mtu, "negotiated RNDIS parameters");
    }

    let (proceed_tx, proceed_rx) = oneshot::channel();
    let resolved = if mac_tx
        .send((info.id, negotiated_mac_str.clone(), proceed_tx))
        .is_ok()
    {
        tokio::select! {
            _ = external_stop.changed() => None,
            res = proceed_rx => res.ok().flatten(),
        }
    } else {
        None
    };

    let (preferred_feth_unit, reserved_units) = match resolved {
        Some((name, unit, reserved)) if !*external_stop.borrow() => {
            display_name = name;
            (unit, reserved)
        }
        _ => {
            rndis_ctl.halt().await;
            return Ok(());
        }
    };

    // 3. Open USB Bulk IN and Bulk OUT endpoints.
    let mut bulk_in = data_if
        .endpoint::<Bulk, In>(info.bulk_in_ep)
        .map_err(|e| Error::Usb(format!("{label}: open bulk IN failed: {e}")))?;
    let mut bulk_out = data_if
        .endpoint::<Bulk, Out>(info.bulk_out_ep)
        .map_err(|e| Error::Usb(format!("{label}: open bulk OUT failed: {e}")))?;

    // 4. Create persistent-unit feth pair + open BPF on driver_if.
    let mac_to_set = if adopt_device_mac {
        negotiated.mac_address
    } else {
        None
    };
    let feth = tokio::task::spawn_blocking(move || {
        FethPair::create_preferred(preferred_feth_unit, &reserved_units, negotiated.mtu, mac_to_set)
    })
    .await
    .map_err(|e| Error::Net(format!("feth task join error: {e}")))??;
    let effective_mac = feth.query_system_mac().or(negotiated_mac_str);
    let bpf = Arc::new(BpfLink::open(feth.driver_if())?);

    if let Ok(mut guard) = live.lock() {
        guard.interface = Some(feth.system_if().to_string());
        guard.mac_address = effective_mac;
        guard.mtu = negotiated.mtu;
    }

    // Register BPF with kqueue BEFORE pre-queuing Bulk IN transfers so any registration failure
    // cleanly issues RNDIS HALT without leaving pending transfers behind.
    // SAFETY: `Arc<BpfLink>` owns the `/dev/bpf*` `OwnedFd` with a stable descriptor identity and
    // keeps it open until after `AsyncFd` drops and deregisters from kqueue.
    let async_bpf = match unsafe {
        AsyncFd::register_with_interest(Arc::clone(&bpf), Interest::READABLE)
    } {
        Ok(fd) => fd,
        Err(e) => {
            rndis_ctl.halt().await;
            drop(bpf);
            drop(feth);
            return Err(Error::Net(format!(
                "{label}: failed to register BPF with kqueue: {e}"
            )));
        }
    };

    // Pre-queue Bulk IN transfers BEFORE registering SCNetworkService.
    let rx_buf_size = negotiated.host_rx_max_transfer_size as usize;
    for _ in 0..RX_INFLIGHT_TRANSFERS {
        bulk_in.submit(bulk_in.allocate(rx_buf_size));
    }

    let (worker_stop_tx, worker_stop_rx) = watch::channel(false);

    // Single-task async BPF reader (kqueue EVFILT_READ) + pipelined USB Bulk OUT with TX coalescing
    // and recycled TX Vec buffers (zero channel hop, zero per-packet allocation in steady state).
    let max_pkt = info.bulk_out_max_packet;
    let dev_tx_max = negotiated.device_tx_max_transfer_size as usize;
    let max_pkts_per_xfer = negotiated.max_packets_per_transfer.clamp(1, 16) as usize;
    let tx_alignment = negotiated.packet_alignment;
    let tx_batch_cap = dev_tx_max.min(24 * 1024).max(4096);
    let max_retained_cap = dev_tx_max.max(tx_batch_cap).saturating_mul(2);
    let tx_label = label.clone();
    let mut tx_stop = worker_stop_rx.clone();
    let tx_counters = Arc::clone(&counters);
    let mut tx_task = tokio::spawn(async move {
        let mut bpf_buf = vec![0u8; async_bpf.get_ref().buffer_len()];
        let mut bpf_len: usize = 0;
        let mut bpf_offset: usize = 0;
        // Each in-flight entry tracks `(eth_bytes, pkts, is_small_partial)`.
        let mut inflight: std::collections::VecDeque<(usize, u64, bool)> =
            std::collections::VecDeque::with_capacity(TX_INFLIGHT_TRANSFERS);
        let mut partial_inflight: usize = 0;
        let mut free_buffers: Vec<Vec<u8>> = Vec::with_capacity(TX_INFLIGHT_TRANSFERS);

        loop {
            if *tx_stop.borrow() {
                break;
            }

            if bpf_offset < bpf_len && inflight.len() < TX_INFLIGHT_TRANSFERS {
                let mut batch = free_buffers.pop().unwrap_or_else(|| {
                    Vec::with_capacity(if max_pkts_per_xfer > 1 {
                        tx_batch_cap
                    } else {
                        2048
                    })
                });
                batch.clear();
                let mut batch_eth_bytes: usize = 0;
                let mut batch_pkts: u64 = 0;

                let mut iter = BpfFrameIter::new(&bpf_buf[bpf_offset..bpf_len]);
                let consumed = loop {
                    let prev = iter.offset();
                    let Some(eth_frame) = iter.next() else {
                        break bpf_len - bpf_offset;
                    };

                    if max_pkts_per_xfer > 1 {
                        if batch_pkts >= max_pkts_per_xfer as u64
                            || !append_tx_packet(eth_frame, tx_alignment, dev_tx_max, &mut batch)
                        {
                            if !batch.is_empty() {
                                break prev;
                            }
                            debug!(
                                device = %tx_label,
                                frame_len = eth_frame.len(),
                                "dropping oversized TX frame"
                            );
                            continue;
                        }
                        batch_eth_bytes += eth_frame.len();
                        batch_pkts += 1;
                        if batch_pkts >= max_pkts_per_xfer as u64 {
                            break iter.offset();
                        }
                    } else {
                        if !encode_tx_packet(eth_frame, max_pkt, dev_tx_max, &mut batch) {
                            debug!(
                                device = %tx_label,
                                frame_len = eth_frame.len(),
                                "dropping oversized TX frame"
                            );
                            continue;
                        }
                        batch_eth_bytes = eth_frame.len();
                        batch_pkts = 1;
                        break iter.offset();
                    }
                };
                bpf_offset += consumed;

                if !batch.is_empty() {
                    if max_pkts_per_xfer > 1 {
                        finalize_tx_batch(max_pkt, &mut batch);
                    }
                    let is_partial = max_pkts_per_xfer > 1
                        && batch_pkts < max_pkts_per_xfer as u64
                        && batch_eth_bytes < 4096;
                    if is_partial {
                        partial_inflight += 1;
                    }
                    bulk_out.submit(Buffer::from(batch));
                    inflight.push_back((batch_eth_bytes, batch_pkts, is_partial));
                } else if free_buffers.len() < TX_INFLIGHT_TRANSFERS
                    && batch.capacity() <= max_retained_cap
                {
                    free_buffers.push(batch);
                }
                continue;
            }

            tokio::select! {
                _ = tx_stop.changed() => break,
                c = bulk_out.next_complete(), if !inflight.is_empty() => {
                    let (bytes, pkts, is_partial) = inflight.pop_front().unwrap_or((0, 0, false));
                    if is_partial {
                        partial_inflight = partial_inflight.saturating_sub(1);
                    }
                    if let Err(err) = c.status {
                        debug!(device = %tx_label, %err, "USB bulk OUT error");
                        return Err(Error::Usb(format!("bulk OUT error: {err}")));
                    }
                    tx_counters.tx_bytes.fetch_add(bytes as u64, Ordering::Relaxed);
                    tx_counters.tx_packets.fetch_add(pkts, Ordering::Relaxed);
                    let mut recycled = c.buffer.into_vec();
                    recycled.clear();
                    if free_buffers.len() < TX_INFLIGHT_TRANSFERS
                        && recycled.capacity() <= max_retained_cap
                    {
                        free_buffers.push(recycled);
                    }
                }
                // "Nagle for USB Bulk OUT": always submit immediately when idle (0 us ping impact),
                // but when a small partial batch (< 4 KiB, e.g. 1-2 TCP ACKs) is already in flight,
                // let subsequent ACKs/frames coalesce inside XNU's 512 KiB BPF buffer until it completes.
                ready = async_bpf.readable(), if bpf_offset >= bpf_len && (inflight.is_empty() || (partial_inflight == 0 && inflight.len() < TX_INFLIGHT_TRANSFERS)) => {
                    let mut guard = ready.map_err(|e| Error::Net(format!("BPF readable error: {e}")))?;
                    match guard.try_io(|inner| inner.get_ref().read_batch(&mut bpf_buf)) {
                        Ok(Ok(0)) => {
                            return Err(Error::Net("unexpected zero-byte BPF read".into()));
                        }
                        Ok(Ok(n)) => {
                            bpf_len = n;
                            bpf_offset = 0;
                        }
                        Ok(Err(e)) if e.kind() == std::io::ErrorKind::Interrupted => {}
                        Ok(Err(e)) => {
                            debug!(device = %tx_label, %e, "BPF read error");
                            return Err(Error::Net(format!("BPF read error: {e}")));
                        }
                        Err(_would_block) => {}
                    }
                }
            }
        }
        Ok::<(), Error>(())
    });

    // 5. Register or reuse persistent macOS SCNetworkService (cancellable on stop, H3, M2).
    let sys_if_name = feth.system_if().to_string();
    let sc_disp = display_name.clone();
    let sc_reg_task =
        tokio::task::spawn_blocking(move || register_or_reuse_feth_service(&sys_if_name, &sc_disp));
    let sc_service_id = tokio::select! {
        _ = external_stop.changed() => {
            let _ = worker_stop_tx.send(true);
            tx_task.abort();
            let _ = tx_task.await;
            rndis_ctl.halt().await;
            drop(bpf);
            drop(feth);
            return Ok(());
        }
        res = sc_reg_task => res.ok().flatten(),
    };

    if sc_service_id.is_none() {
        warn!(device = %label, iface = %feth.system_if(), "SCNetworkService registration failed; aborting worker for retry");
        let _ = worker_stop_tx.send(true);
        tx_task.abort();
        let _ = tx_task.await;
        rndis_ctl.halt().await;
        drop(bpf);
        drop(feth);
        return Err(Error::Net(format!(
            "{label}: failed to register macOS SCNetworkService"
        )));
    }

    // Background live-state refresher (read-only).
    let refresh_iface = feth.system_if().to_string();
    let refresh_live = Arc::clone(&live);
    let mut refresh_stop = worker_stop_rx.clone();
    let refresh_task = tokio::spawn(async move {
        let mut tick = tokio::time::interval(LIVE_STATE_REFRESH_INTERVAL);
        loop {
            tokio::select! {
                _ = refresh_stop.changed() => break,
                _ = tick.tick() => {
                    let iface = refresh_iface.clone();
                    if let Ok(state) = tokio::task::spawn_blocking(move || query_live_state(&iface)).await {
                        if let Ok(mut guard) = refresh_live.lock() {
                            guard.net_state = state;
                        }
                    }
                }
            }
        }
    });

    let link_up_at = Instant::now();

    info!(
        device = %label,
        iface = %feth.system_if(),
        "RNDIS link active (managed natively by macOS Network Settings)"
    );

    // Decouple RNDIS EP0 keepalive + interface health checks from the RX data loop so
    // EP0 control roundtrips never stall Bulk IN draining. Returns `rndis_ctl` so the
    // parent can deterministically issue RNDIS HALT only after both RX and TX have stopped.
    let ka_driver_if = feth.driver_if().to_string();
    let ka_label = label.clone();
    let mut ka_stop = worker_stop_rx.clone();
    let mut keepalive_task = tokio::spawn(async move {
        let mut keepalive_tick = tokio::time::interval(KEEPALIVE_INTERVAL);
        keepalive_tick.tick().await;
        let driver_cstr = std::ffi::CString::new(ka_driver_if.as_str()).ok();
        let mut ka_err: Option<Error> = None;

        loop {
            tokio::select! {
                changed = ka_stop.changed() => {
                    if changed.is_err() || *ka_stop.borrow() {
                        break;
                    }
                }
                _ = keepalive_tick.tick() => {
                    let iface_alive = driver_cstr
                        .as_ref()
                        .is_some_and(|c| unsafe { libc::if_nametoindex(c.as_ptr()) } != 0);
                    if !iface_alive {
                        warn!(
                            device = %ka_label,
                            iface = %ka_driver_if,
                            "feth driver interface disappeared; stopping device worker for recovery"
                        );
                        ka_err = Some(Error::Net(format!("interface {ka_driver_if} disappeared")));
                        break;
                    }
                    let ka_res = tokio::select! {
                        changed = ka_stop.changed() => {
                            if changed.is_err() || *ka_stop.borrow() {
                                break;
                            }
                            continue;
                        }
                        res = rndis_ctl.keepalive() => res,
                    };
                    if let Err(err) = ka_res {
                        warn!(device = %ka_label, %err, "RNDIS keepalive failed; stopping device worker");
                        ka_err = Some(err);
                        break;
                    }
                }
            }
        }
        let result = match ka_err {
            Some(err) => Err(err),
            None => Ok(()),
        };
        (rndis_ctl, result)
    });

    let rx_batch_write = bpf.batch_write_enabled();
    // XNU `bpf_movein_batch()` rejects the entire batch with EMSGSIZE if any frame exceeds
    // `if_mtu + BPF_WRITE_LEEWAY` (18 bytes: 14B Ethernet header + 4B VLAN tag).
    let max_rx_frame_len = (negotiated.mtu as usize).saturating_add(18);
    let mut rx_batch_buf: Vec<u8> = if rx_batch_write {
        Vec::with_capacity(RX_BATCH_MAX_BYTES)
    } else {
        Vec::new()
    };

    let mut tx_done = false;
    let mut keepalive_done = false;
    let mut keepalive_ctl: Option<RndisControl> = None;
    let mut exit_err: Option<Error> = None;

    loop {
        tokio::select! {
            _ = external_stop.changed() => {
                if *external_stop.borrow() {
                    break;
                }
            }
            tx_res = &mut tx_task => {
                tx_done = true;
                warn!(device = %label, ?tx_res, "TX task exited; stopping worker");
                exit_err = match tx_res {
                    Ok(Err(err)) => Some(err),
                    Ok(Ok(())) => Some(Error::Usb("TX task exited unexpectedly".into())),
                    Err(err) => Some(Error::Usb(format!("TX task join error: {err}"))),
                };
                break;
            }
            ka_res = &mut keepalive_task => {
                keepalive_done = true;
                match ka_res {
                    Ok((ctl, res)) => {
                        keepalive_ctl = Some(ctl);
                        exit_err = match res {
                            Err(err) => Some(err),
                            Ok(()) => Some(Error::Usb("keepalive task exited unexpectedly".into())),
                        };
                    }
                    Err(err) => {
                        exit_err = Some(Error::Usb(format!("keepalive task join error: {err}")));
                    }
                }
                break;
            }
            completion = bulk_in.next_complete() => {
                if rx_batch_write {
                    rx_batch_buf.clear();
                    let mut batch_bytes: u64 = 0;
                    let mut batch_pkts: u64 = 0;
                    let mut completions_drained: usize = 0;
                    let mut first = Some(completion);
                    let mut rx_usb_err: Option<Error> = None;
                    {
                        // Safe because nusb's `poll_next_complete` registers the waker before
                        // checking its persistent completion queue, and the next outer `select!`
                        // immediately re-registers Tokio's real waker via `next_complete()`.
                        let mut noop_cx = Context::from_waker(Waker::noop());

                        loop {
                            let comp = match first.take() {
                                Some(c) => c,
                                None => {
                                    if completions_drained >= RX_BATCH_MAX_COMPLETIONS
                                        || batch_pkts >= RX_BATCH_MAX_PACKETS as u64
                                        || rx_batch_buf.len() >= RX_BATCH_MAX_BYTES
                                    {
                                        break;
                                    }
                                    match bulk_in.poll_next_complete(&mut noop_cx) {
                                        Poll::Ready(c) => c,
                                        Poll::Pending => break,
                                    }
                                }
                            };
                            completions_drained += 1;

                            match comp.status {
                                Ok(()) => {
                                    for eth_frame in RxPacketIter::new(&comp.buffer) {
                                        if eth_frame.len() <= max_rx_frame_len {
                                            append_bpf_write_record(&mut rx_batch_buf, eth_frame);
                                            batch_bytes += eth_frame.len() as u64;
                                            batch_pkts += 1;
                                        } else {
                                            debug!(
                                                device = %label,
                                                frame_len = eth_frame.len(),
                                                max = max_rx_frame_len,
                                                "dropping oversized RX frame before BPF batch write"
                                            );
                                        }
                                    }
                                    // Resubmit USB Bulk IN buffer BEFORE blocking in `bpf.write_batch()`.
                                    let mut recycled = comp.buffer;
                                    recycled.clear();
                                    bulk_in.submit(recycled);
                                }
                                Err(err) => {
                                    warn!(device = %label, %err, "USB bulk IN error; stopping device worker");
                                    rx_usb_err = Some(Error::Usb(format!("bulk IN error: {err}")));
                                    break;
                                }
                            }
                        }
                    }

                    if !rx_batch_buf.is_empty() {
                        match bpf.write_batch(&rx_batch_buf) {
                            Ok(n) if n == rx_batch_buf.len() => {
                                counters.rx_bytes.fetch_add(batch_bytes, Ordering::Relaxed);
                                counters.rx_packets.fetch_add(batch_pkts, Ordering::Relaxed);
                            }
                            Ok(n) => {
                                debug!(
                                    device = %label,
                                    written = n,
                                    expected = rx_batch_buf.len(),
                                    "short BPF batch write"
                                );
                            }
                            Err(Error::Io(ref io_err))
                                if io_err.raw_os_error() == Some(libc::ENXIO) =>
                            {
                                warn!(
                                    device = %label,
                                    iface = %feth.driver_if(),
                                    "BPF interface detached (ENXIO); stopping device worker"
                                );
                                exit_err = Some(Error::Net(format!(
                                    "BPF interface detached (ENXIO): {io_err}"
                                )));
                                break;
                            }
                            Err(Error::Io(ref io_err))
                                if io_err.raw_os_error() == Some(libc::EMSGSIZE) =>
                            {
                                // XNU `bpf_movein_batch()` frees the entire mbuf list on EMSGSIZE
                                // (e.g. if driver_if MTU was lowered at runtime) without delivering
                                // any frame. Safely retry each record individually in BPF-batch format.
                                let mut single_rec = Vec::with_capacity(2048);
                                let mut ok_bytes: u64 = 0;
                                let mut ok_pkts: u64 = 0;
                                let mut detached_err: Option<Error> = None;
                                for eth_frame in BpfFrameIter::new(&rx_batch_buf) {
                                    single_rec.clear();
                                    append_bpf_write_record(&mut single_rec, eth_frame);
                                    match bpf.write_batch(&single_rec) {
                                        Ok(n) if n == single_rec.len() => {
                                            ok_bytes += eth_frame.len() as u64;
                                            ok_pkts += 1;
                                        }
                                        Err(Error::Io(ref e))
                                            if e.raw_os_error() == Some(libc::ENXIO) =>
                                        {
                                            detached_err = Some(Error::Net(format!(
                                                "BPF interface detached (ENXIO): {e}"
                                            )));
                                            break;
                                        }
                                        _ => {
                                            debug!(
                                                device = %label,
                                                frame_len = eth_frame.len(),
                                                "dropping RX frame rejected by BPF (EMSGSIZE fallback)"
                                            );
                                        }
                                    }
                                }
                                if ok_pkts > 0 {
                                    counters.rx_bytes.fetch_add(ok_bytes, Ordering::Relaxed);
                                    counters.rx_packets.fetch_add(ok_pkts, Ordering::Relaxed);
                                }
                                if let Some(err) = detached_err {
                                    exit_err = Some(err);
                                    break;
                                }
                            }
                            Err(err) => {
                                debug!(device = %label, %err, "BPF batch write error");
                            }
                        }
                    }

                    if let Some(err) = rx_usb_err {
                        exit_err = Some(err);
                        break;
                    }
                    // `nusb::Endpoint::next_complete` does not participate in Tokio's cooperative
                    // budget; explicitly consume budget so sustained RX cannot starve TX/keepalive/IPC.
                    tokio::task::consume_budget().await;
                } else {
                    match completion.status {
                        Ok(()) => {
                            let data: &[u8] = &completion.buffer;
                            let mut detached_err: Option<Error> = None;
                            let mut batch_bytes: u64 = 0;
                            let mut batch_pkts: u64 = 0;
                            for eth_frame in RxPacketIter::new(data) {
                                match bpf.write_frame(eth_frame) {
                                    Ok(n) if n == eth_frame.len() => {
                                        batch_bytes += eth_frame.len() as u64;
                                        batch_pkts += 1;
                                    }
                                    Ok(n) => {
                                        debug!(
                                            device = %label,
                                            written = n,
                                            expected = eth_frame.len(),
                                            "short BPF write"
                                        );
                                    }
                                    Err(Error::Io(ref io_err))
                                        if io_err.raw_os_error() == Some(libc::ENXIO) =>
                                    {
                                        warn!(
                                            device = %label,
                                            iface = %feth.driver_if(),
                                            "BPF interface detached (ENXIO); stopping device worker"
                                        );
                                        detached_err = Some(Error::Net(format!(
                                            "BPF interface detached (ENXIO): {io_err}"
                                        )));
                                        break;
                                    }
                                    Err(err) => {
                                        debug!(device = %label, %err, "BPF write error");
                                    }
                                }
                            }
                            if batch_pkts > 0 {
                                counters.rx_bytes.fetch_add(batch_bytes, Ordering::Relaxed);
                                counters.rx_packets.fetch_add(batch_pkts, Ordering::Relaxed);
                            }
                            if let Some(err) = detached_err {
                                exit_err = Some(err);
                                break;
                            }
                            let mut recycled = completion.buffer;
                            recycled.clear();
                            bulk_in.submit(recycled);
                            tokio::task::consume_budget().await;
                        }
                        Err(err) => {
                            warn!(device = %label, %err, "USB bulk IN error; stopping device worker");
                            exit_err = Some(Error::Usb(format!("bulk IN error: {err}")));
                            break;
                        }
                    }
                }
            }
        }
    }

    // Capture link health duration immediately on leaving the active loop (before teardown).
    *ran_healthy = link_up_at.elapsed() >= HEALTHY_LINK_STABILITY;

    let _ = worker_stop_tx.send(true);
    refresh_task.abort();
    let _ = refresh_task.await;
    if !tx_done {
        tx_task.abort();
        let _ = tx_task.await;
    }
    if !keepalive_done
        && let Ok((ctl, _)) = keepalive_task.await
    {
        keepalive_ctl = Some(ctl);
    }
    if let Some(mut rndis_ctl) = keepalive_ctl {
        rndis_ctl.halt().await;
    }

    drop(bpf);
    drop(feth);

    info!(device = %label, "RNDIS device worker stopped cleanly");
    match exit_err {
        Some(err) => Err(err),
        None => Ok(()),
    }
}
