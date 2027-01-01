mod error;
mod ipc;
mod log_ring;
mod manager;
mod net;
mod rndis;
mod store;
mod usb;

use std::os::unix::fs::FileTypeExt;
use std::path::{Path, PathBuf};
use std::process::Command as ProcessCommand;
use std::time::Duration;

use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::watch;
use tracing::{error, info};
use tracing_subscriber::EnvFilter;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

use crate::error::{Error, Result};
use crate::ipc::DEFAULT_SOCKET_PATH;
use crate::log_ring::LogRingLayer;
use crate::manager::{ManagerConfig, run_manager};
use crate::store::ServiceStore;
use crate::usb::discovery::find_rndis_devices;

const BINARY_INSTALL_PATH: &str = "/usr/local/bin/easy-rndis";
const PLIST_INSTALL_PATH: &str = "/Library/LaunchDaemons/com.easyrndis.daemon.plist";
const LAUNCHD_LABEL: &str = "com.easyrndis.daemon";
const LOG_PATH: &str = "/var/log/easy-rndis.log";

#[derive(Debug, PartialEq, Eq)]
struct Cli {
    command: Command,
    socket: PathBuf,
    keep_feth_mac: bool,
    no_boot: bool,
}

#[derive(Debug, PartialEq, Eq)]
enum Command {
    List,
    Run,
    Install,
    Uninstall,
    LowDataMode { iface: String, enabled: bool },
}

enum ParseOutcome {
    Parsed(Cli),
    Help,
    Version,
}

fn parse_args<I, S>(args: I) -> std::result::Result<ParseOutcome, String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut command: Option<Command> = None;
    let mut socket = PathBuf::from(DEFAULT_SOCKET_PATH);
    let mut keep_feth_mac = false;
    let mut no_boot = false;

    let mut iter = args.into_iter().skip(1);
    while let Some(arg) = iter.next() {
        let a = arg.as_ref();
        match a {
            "-h" | "--help" => return Ok(ParseOutcome::Help),
            "-V" | "--version" => return Ok(ParseOutcome::Version),
            "--keep-feth-mac" => keep_feth_mac = true,
            "--no-boot" => no_boot = true,
            "--socket" => {
                let val = iter
                    .next()
                    .ok_or_else(|| "missing value for --socket".to_string())?;
                socket = PathBuf::from(val.as_ref());
            }
            s if s.starts_with("--socket=") => {
                let val = &s["--socket=".len()..];
                if val.is_empty() {
                    return Err("missing value for --socket".to_string());
                }
                socket = PathBuf::from(val);
            }
            "list" if command.is_none() => command = Some(Command::List),
            "run" if command.is_none() => command = Some(Command::Run),
            "install" if command.is_none() => command = Some(Command::Install),
            "uninstall" if command.is_none() => command = Some(Command::Uninstall),
            "low-data-mode" if command.is_none() => {
                let iface = iter
                    .next()
                    .ok_or_else(|| "missing interface for low-data-mode".to_string())?
                    .as_ref()
                    .to_string();
                let mode = iter
                    .next()
                    .ok_or_else(|| "missing state (on|off) for low-data-mode".to_string())?;
                let enabled = match mode.as_ref() {
                    "on" | "1" | "true" => true,
                    "off" | "0" | "false" => false,
                    other => return Err(format!("invalid low-data-mode value '{other}' (expected on|off)")),
                };
                command = Some(Command::LowDataMode { iface, enabled });
            }
            other => return Err(format!("unexpected argument: {other}")),
        }
    }

    Ok(ParseOutcome::Parsed(Cli {
        command: command.unwrap_or(Command::Run),
        socket,
        keep_feth_mac,
        no_boot,
    }))
}

fn print_help() {
    println!(
        "easy-rndis {}\n\
         Userspace multi-device RNDIS daemon for macOS (nusb + feth + BPF, native SCNetworkService)\n\n\
         Usage: easy-rndis [OPTIONS] [COMMAND]\n\n\
         Commands:\n\
         \x20 list                          List all currently connected USB RNDIS devices (no root required)\n\
         \x20 run                           Run the multi-device RNDIS daemon in foreground (default; requires sudo)\n\
         \x20 install                       Install binary + LaunchDaemon and start the background service (requires sudo)\n\
         \x20 uninstall                     Stop and remove the LaunchDaemon and installed binary (requires sudo)\n\
         \x20 low-data-mode <iface> on|off  Toggle macOS Low Data Mode persistently on an EasyRNDIS interface (requires sudo)\n\n\
         Options:\n\
         \x20     --socket <SOCKET>  Path to the Unix domain socket for GUI IPC [default: {DEFAULT_SOCKET_PATH}]\n\
         \x20     --keep-feth-mac    Do not assign the RNDIS device's MAC address to the system feth interface\n\
         \x20     --no-boot          With 'install': do not start the daemon automatically at boot\n\
         \x20 -h, --help             Print help\n\
         \x20 -V, --version          Print version",
        env!("CARGO_PKG_VERSION"),
    );
}

#[tokio::main]
async fn main() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    tracing_subscriber::registry()
        .with(filter)
        .with(tracing_subscriber::fmt::layer())
        .with(LogRingLayer)
        .init();

    let cli = match parse_args(std::env::args()) {
        Ok(ParseOutcome::Parsed(c)) => c,
        Ok(ParseOutcome::Help) => {
            print_help();
            return;
        }
        Ok(ParseOutcome::Version) => {
            println!(
                "easy-rndis {} ({})",
                env!("CARGO_PKG_VERSION"),
                env!("EASY_RNDIS_GIT_COMMIT")
            );
            return;
        }
        Err(msg) => {
            eprintln!("error: {msg}\nRun 'easy-rndis --help' for usage.");
            std::process::exit(2);
        }
    };

    let result = match cli.command {
        Command::List => cmd_list().await,
        Command::Install => cmd_install(&cli.socket, !cli.no_boot),
        Command::Uninstall => cmd_uninstall(&cli.socket),
        Command::LowDataMode { iface, enabled } => {
            require_root("low-data-mode").and_then(|()| {
                crate::net::sc_service::set_low_data_mode(&iface, enabled)?;
                println!(
                    "Low Data Mode {} for {iface}.",
                    if enabled { "enabled" } else { "disabled" }
                );
                Ok(())
            })
        }
        Command::Run => {
            let config = ManagerConfig {
                adopt_device_mac: !cli.keep_feth_mac,
                socket_path: cli.socket,
                store_path: ServiceStore::default_path(),
            };

            let (shutdown_tx, shutdown_rx) = watch::channel(false);
            tokio::spawn(async move {
                let mut sigterm = signal(SignalKind::terminate()).ok();
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {
                        info!("received SIGINT");
                    }
                    _ = async {
                        if let Some(ref mut s) = sigterm {
                            s.recv().await;
                        } else {
                            std::future::pending::<()>().await;
                        }
                    } => {
                        info!("received SIGTERM");
                    }
                }
                let _ = shutdown_tx.send(true);
            });

            run_manager(config, shutdown_rx).await
        }
    };

    if let Err(err) = result {
        error!(%err, "easy-rndis failed");
        std::process::exit(1);
    }
}

fn require_root(action: &str) -> Result<()> {
    if unsafe { libc::geteuid() } != 0 {
        return Err(Error::Permission(format!(
            "'{action}' requires root privileges (run with sudo)"
        )));
    }
    Ok(())
}

fn query_launchd_loaded() -> Result<bool> {
    let target = format!("system/{LAUNCHD_LABEL}");
    let out = ProcessCommand::new("/bin/launchctl")
        .args(["print", &target])
        .output()
        .map_err(|e| Error::Net(format!("failed to run launchctl print: {e}")))?;
    if out.status.success() {
        return Ok(true);
    }
    if out.status.code() == Some(113) {
        return Ok(false);
    }
    let stderr = String::from_utf8_lossy(&out.stderr);
    Err(Error::Net(format!(
        "launchctl print {target} failed ({}): {}",
        out.status,
        stderr.trim()
    )))
}

fn bootout_and_wait() -> Result<()> {
    if !query_launchd_loaded()? {
        return Ok(());
    }
    let target = format!("system/{LAUNCHD_LABEL}");
    let out = ProcessCommand::new("/bin/launchctl")
        .args(["bootout", &target])
        .output()
        .map_err(|e| Error::Net(format!("failed to run launchctl bootout: {e}")))?;

    for _ in 0..50 {
        if !query_launchd_loaded()? {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(200));
    }

    let stderr = String::from_utf8_lossy(&out.stderr);
    Err(Error::Net(format!(
        "timed out waiting for {LAUNCHD_LABEL} to unload (bootout status: {}, stderr: {})",
        out.status,
        stderr.trim()
    )))
}

fn run_checked(bin: &str, args: &[&str]) -> Result<()> {
    let out = ProcessCommand::new(bin)
        .args(args)
        .output()
        .map_err(|e| Error::Net(format!("failed to run {bin} {args:?}: {e}")))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(Error::Net(format!(
            "{bin} {} failed ({}): {}",
            args.join(" "),
            out.status,
            stderr.trim()
        )));
    }
    Ok(())
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn cmd_install(socket: &Path, start_at_boot: bool) -> Result<()> {
    require_root("install")?;

    let current_exe = std::env::current_exe()?;
    let dest_bin = Path::new(BINARY_INSTALL_PATH);
    let dest_plist = Path::new(PLIST_INSTALL_PATH);

    std::fs::create_dir_all("/usr/local/bin")?;
    std::fs::create_dir_all("/Library/LaunchDaemons")?;

    // Unload any existing LaunchDaemon cleanly before replacing files.
    let target = format!("system/{LAUNCHD_LABEL}");
    bootout_and_wait()?;

    // Install binary (skip if already invoked directly from /usr/local/bin/easy-rndis).
    let same_file = std::fs::canonicalize(&current_exe)
        .ok()
        .zip(std::fs::canonicalize(dest_bin).ok())
        .is_some_and(|(a, b)| a == b);
    if !same_file {
        let src_str = current_exe.to_string_lossy();
        run_checked(
            "/usr/bin/install",
            &["-m", "755", "-o", "root", "-g", "wheel", &src_str, BINARY_INSTALL_PATH],
        )?;
    }

    // Write LaunchDaemon plist atomically via temp file + `install`.
    let boot_tag = if start_at_boot { "<true/>" } else { "<false/>" };
    let sock_xml = xml_escape(&socket.to_string_lossy());
    let plist_xml = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{LAUNCHD_LABEL}</string>
    <key>ProgramArguments</key>
    <array>
        <string>{BINARY_INSTALL_PATH}</string>
        <string>run</string>
        <string>--socket</string>
        <string>{sock_xml}</string>
    </array>
    <key>RunAtLoad</key>
    {boot_tag}
    <key>KeepAlive</key>
    {boot_tag}
    <key>ProcessType</key>
    <string>Interactive</string>
    <key>StandardOutPath</key>
    <string>{LOG_PATH}</string>
    <key>StandardErrorPath</key>
    <string>{LOG_PATH}</string>
</dict>
</plist>
"#
    );

    let tmp_plist = std::env::temp_dir().join(format!("{LAUNCHD_LABEL}.{}.plist", std::process::id()));
    std::fs::write(&tmp_plist, plist_xml)?;
    let tmp_str = tmp_plist.to_string_lossy().into_owned();
    let install_plist_res = run_checked(
        "/usr/bin/install",
        &["-m", "644", "-o", "root", "-g", "wheel", &tmp_str, PLIST_INSTALL_PATH],
    );
    let _ = std::fs::remove_file(&tmp_plist);
    install_plist_res?;

    run_checked("/bin/launchctl", &["bootstrap", "system", PLIST_INSTALL_PATH])?;
    if !start_at_boot {
        run_checked("/bin/launchctl", &["kickstart", &target])?;
    }

    println!(
        "Installed and started {LAUNCHD_LABEL} ({}, start at boot: {}).",
        dest_plist.display(),
        if start_at_boot { "enabled" } else { "disabled" }
    );
    Ok(())
}

fn cmd_uninstall(socket: &Path) -> Result<()> {
    require_root("uninstall")?;

    bootout_and_wait()?;

    for path in [PLIST_INSTALL_PATH, BINARY_INSTALL_PATH] {
        if Path::new(path).exists() {
            std::fs::remove_file(path)?;
        }
    }
    if let Ok(meta) = std::fs::symlink_metadata(socket) {
        if meta.file_type().is_socket() {
            let _ = std::fs::remove_file(socket);
        }
    }

    println!("Uninstalled {LAUNCHD_LABEL}.");
    Ok(())
}

async fn cmd_list() -> Result<()> {
    let devices = find_rndis_devices().await?;
    if devices.is_empty() {
        println!("No USB RNDIS devices found.");
        return Ok(());
    }

    println!("Found {} USB RNDIS device(s):", devices.len());
    for (_, dev) in devices {
        println!(
            "  - {} ({:04x}:{:04x}) [bus {}, addr {}, ctrl if {}, data if {}, IN 0x{:02x}, OUT 0x{:02x}, speed: {}]",
            dev.display_name(),
            dev.vendor_id,
            dev.product_id,
            dev.bus_id,
            dev.device_address,
            dev.control_if,
            dev.data_if,
            dev.bulk_in_ep,
            dev.bulk_out_ep,
            dev.usb_speed.as_deref().unwrap_or("unknown"),
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_launchd_plist_and_install_arguments() {
        let parsed = parse_args([
            "/usr/local/bin/easy-rndis",
            "run",
            "--socket",
            "/var/run/easy-rndis.sock",
        ])
        .expect("plist arguments should parse");
        match parsed {
            ParseOutcome::Parsed(cli) => {
                assert_eq!(cli.command, Command::Run);
                assert_eq!(cli.socket, PathBuf::from("/var/run/easy-rndis.sock"));
                assert!(!cli.keep_feth_mac);
                assert!(!cli.no_boot);
            }
            _ => panic!("expected Parsed outcome"),
        }

        let install_parsed = parse_args(["easy-rndis", "install", "--no-boot"])
            .expect("install arguments should parse");
        match install_parsed {
            ParseOutcome::Parsed(cli) => {
                assert_eq!(cli.command, Command::Install);
                assert!(cli.no_boot);
            }
            _ => panic!("expected Parsed outcome"),
        }
        let ldm_parsed = parse_args(["easy-rndis", "low-data-mode", "feth23820", "on"])
            .expect("low-data-mode arguments should parse");
        match ldm_parsed {
            ParseOutcome::Parsed(cli) => {
                assert_eq!(
                    cli.command,
                    Command::LowDataMode {
                        iface: "feth23820".into(),
                        enabled: true,
                    }
                );
            }
            _ => panic!("expected Parsed outcome"),
        }
    }
}
