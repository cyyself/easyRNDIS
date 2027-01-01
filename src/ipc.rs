//! Read-only Unix domain socket JSON-lines IPC server for the SwiftUI GUI client.
//!
//! All network configuration (IPv4, IPv6, DNS, Proxies, WINS, Service Order, Limit IP
//! Address Tracking) is managed natively by macOS System Settings -> Network, so this
//! socket exposes only read-only device status and daemon logs.

use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{mpsc, oneshot, watch};
use tracing::{debug, info, warn};

use crate::error::{Error, Result};

pub const DEFAULT_SOCKET_PATH: &str = "/var/run/easy-rndis.sock";
const MAX_IPC_LINE_BYTES: u64 = 4096;
const IPC_IO_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeviceStatusDto {
    pub id: String,
    pub name: String,
    pub vendor_id: String,
    pub product_id: String,
    pub bus_id: String,
    pub device_address: u8,
    pub serial: Option<String>,
    pub usb_speed: Option<String>,
    pub interface: Option<String>,
    pub connected: bool,
    pub active: bool,
    pub mac_address: Option<String>,
    pub mtu: u32,
    pub ipv4_address: Option<String>,
    pub ipv4_netmask: Option<String>,
    pub ipv4_router: Option<String>,
    pub ipv6_addresses: Vec<String>,
    pub ipv6_prefix_length: Option<u8>,
    pub ipv6_router: Option<String>,
    pub dns_servers: Vec<String>,
    pub search_domains: Vec<String>,
    pub low_data_mode: bool,
    pub rx_bytes: u64,
    pub tx_bytes: u64,
    pub rx_packets: u64,
    pub tx_packets: u64,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum IpcRequest {
    Status,
    SetLowDataMode { id: String, enabled: bool },
    GetLogs,
    ClearLogs,
}

#[derive(Debug, Serialize)]
pub struct IpcResponse {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub daemon_commit: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub devices: Option<Vec<DeviceStatusDto>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub logs: Option<Vec<String>>,
}

impl IpcResponse {
    pub fn ok_devices(devices: Vec<DeviceStatusDto>) -> Self {
        Self {
            ok: true,
            error: None,
            daemon_commit: Some(env!("EASY_RNDIS_GIT_COMMIT").to_string()),
            devices: Some(devices),
            logs: None,
        }
    }

    pub fn ok_logs(logs: Vec<String>) -> Self {
        Self {
            ok: true,
            error: None,
            daemon_commit: Some(env!("EASY_RNDIS_GIT_COMMIT").to_string()),
            devices: None,
            logs: Some(logs),
        }
    }

    pub fn ok_empty() -> Self {
        Self {
            ok: true,
            error: None,
            daemon_commit: Some(env!("EASY_RNDIS_GIT_COMMIT").to_string()),
            devices: None,
            logs: None,
        }
    }

    pub fn err(msg: impl Into<String>) -> Self {
        Self {
            ok: false,
            error: Some(msg.into()),
            daemon_commit: Some(env!("EASY_RNDIS_GIT_COMMIT").to_string()),
            devices: None,
            logs: None,
        }
    }
}

pub enum ManagerCommand {
    GetStatus {
        reply: oneshot::Sender<Vec<DeviceStatusDto>>,
    },
    SetLowDataMode {
        id: String,
        enabled: bool,
        reply: oneshot::Sender<Result<()>>,
    },
}

pub struct SocketCleanup {
    path: PathBuf,
    dev: u64,
    ino: u64,
}

impl Drop for SocketCleanup {
    fn drop(&mut self) {
        // Only remove the socket if it is still the exact inode bound by this daemon (HIGH-4).
        if let Ok(meta) = std::fs::symlink_metadata(&self.path) {
            if meta.file_type().is_socket() && meta.dev() == self.dev && meta.ino() == self.ino {
                let _ = std::fs::remove_file(&self.path);
            }
        }
    }
}

pub fn bind_unix_socket(path: &Path) -> Result<(UnixListener, SocketCleanup)> {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }

    // Refuse to unlink non-socket files or actively-listened sockets (HIGH-4).
    match std::fs::symlink_metadata(path) {
        Ok(meta) => {
            if !meta.file_type().is_socket() {
                return Err(Error::Net(format!(
                    "refusing to overwrite non-socket file at {}",
                    path.display()
                )));
            }
            if std::os::unix::net::UnixStream::connect(path).is_ok() {
                return Err(Error::Net(format!(
                    "another easy-rndis daemon is already listening on {}",
                    path.display()
                )));
            }
            std::fs::remove_file(path).map_err(|e| {
                Error::Net(format!(
                    "failed to remove stale socket {}: {e}",
                    path.display()
                ))
            })?;
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => {
            return Err(Error::Net(format!(
                "failed to inspect socket path {}: {err}",
                path.display()
            )));
        }
    }

    let listener = UnixListener::bind(path)
        .map_err(|e| Error::Net(format!("failed to bind unix socket {}: {e}", path.display())))?;

    let bound_meta = std::fs::symlink_metadata(path).map_err(|e| {
        Error::Net(format!(
            "failed to stat bound socket {}: {e}",
            path.display()
        ))
    })?;

    // Mode 0666 allows the non-root SwiftUI GUI to read live status & logs.
    if let Err(err) = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o666)) {
        warn!(path = %path.display(), %err, "failed to chmod unix socket");
    }

    info!(socket = %path.display(), "IPC Unix socket listening (status/logs)");
    Ok((
        listener,
        SocketCleanup {
            path: path.to_path_buf(),
            dev: bound_meta.dev(),
            ino: bound_meta.ino(),
        },
    ))
}

pub async fn run_ipc_server(
    listener: UnixListener,
    cmd_tx: mpsc::Sender<ManagerCommand>,
    mut shutdown: watch::Receiver<bool>,
) {
    let semaphore = Arc::new(tokio::sync::Semaphore::new(32));

    loop {
        tokio::select! {
            _ = shutdown.changed() => {
                if *shutdown.borrow() {
                    break;
                }
            }
            accept_res = listener.accept() => {
                match accept_res {
                    Ok((stream, _)) => {
                        let Ok(permit) = Arc::clone(&semaphore).try_acquire_owned() else {
                            warn!("IPC connection limit reached; rejecting client");
                            continue;
                        };
                        let tx = cmd_tx.clone();
                        tokio::spawn(async move {
                            let _permit = permit;
                            handle_client(stream, tx).await;
                        });
                    }
                    Err(err) => {
                        warn!(%err, "IPC accept error");
                    }
                }
            }
        }
    }
}

async fn handle_client(stream: UnixStream, cmd_tx: mpsc::Sender<ManagerCommand>) {
    let (reader, mut writer) = stream.into_split();
    let mut reader = BufReader::new(reader);
    let mut buf = Vec::with_capacity(256);

    loop {
        buf.clear();
        let read_res = tokio::time::timeout(IPC_IO_TIMEOUT, async {
            let mut limited = (&mut reader).take(MAX_IPC_LINE_BYTES + 1);
            limited.read_until(b'\n', &mut buf).await
        })
        .await;

        let n = match read_res {
            Ok(Ok(0)) => break,
            Ok(Ok(n)) => n,
            Ok(Err(_)) | Err(_) => break,
        };

        if n as u64 > MAX_IPC_LINE_BYTES || !buf.ends_with(b"\n") {
            let err_msg = "{\"ok\":false,\"error\":\"request too large or missing newline\"}\n";
            let _ = tokio::time::timeout(IPC_IO_TIMEOUT, writer.write_all(err_msg.as_bytes())).await;
            break;
        }

        let line = match std::str::from_utf8(&buf) {
            Ok(s) => s.trim(),
            Err(_) => {
                let err_msg = "{\"ok\":false,\"error\":\"invalid UTF-8 request\"}\n";
                let _ = tokio::time::timeout(IPC_IO_TIMEOUT, writer.write_all(err_msg.as_bytes())).await;
                break;
            }
        };
        if line.is_empty() {
            continue;
        }

        debug!(req = line, "IPC request");
        let resp = match serde_json::from_str::<IpcRequest>(line) {
            Ok(req) => dispatch_request(req, &cmd_tx).await,
            Err(err) => IpcResponse::err(format!("invalid request: {err}")),
        };
        let mut encoded = match serde_json::to_string(&resp) {
            Ok(s) => s,
            Err(err) => format!("{{\"ok\":false,\"error\":\"serialize error: {err}\"}}"),
        };
        encoded.push('\n');
        match tokio::time::timeout(IPC_IO_TIMEOUT, writer.write_all(encoded.as_bytes())).await {
            Ok(Ok(())) => {}
            _ => break,
        }
    }
}

async fn dispatch_request(
    req: IpcRequest,
    cmd_tx: &mpsc::Sender<ManagerCommand>,
) -> IpcResponse {
    match req {
        IpcRequest::Status => {
            let (tx, rx) = oneshot::channel();
            if cmd_tx.send(ManagerCommand::GetStatus { reply: tx }).await.is_err() {
                return IpcResponse::err("daemon shutting down");
            }
            match rx.await {
                Ok(devices) => IpcResponse::ok_devices(devices),
                Err(_) => IpcResponse::err("daemon did not respond"),
            }
        }
        IpcRequest::SetLowDataMode { id, enabled } => {
            let (tx, rx) = oneshot::channel();
            if cmd_tx
                .send(ManagerCommand::SetLowDataMode {
                    id,
                    enabled,
                    reply: tx,
                })
                .await
                .is_err()
            {
                return IpcResponse::err("daemon shutting down");
            }
            match rx.await {
                Ok(Ok(())) => IpcResponse::ok_empty(),
                Ok(Err(err)) => IpcResponse::err(err.to_string()),
                Err(_) => IpcResponse::err("daemon did not respond"),
            }
        }
        IpcRequest::GetLogs => IpcResponse::ok_logs(crate::log_ring::recent_logs()),
        IpcRequest::ClearLogs => {
            crate::log_ring::clear_logs();
            IpcResponse::ok_empty()
        }
    }
}
