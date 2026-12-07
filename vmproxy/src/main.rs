use anyhow::Context;
use base64::{Engine, engine::general_purpose::STANDARD_NO_PAD};
use bstr::{BString, ByteSlice};
use clap::Parser;
#[cfg(target_os = "linux")]
use common_utils::FromPath;
#[cfg(any(target_os = "freebsd", target_os = "macos"))]
use common_utils::VM_CTRL_PORT;
#[cfg(any(target_os = "freebsd", target_os = "linux"))]
use common_utils::path_safe_label_name;
use common_utils::{CustomActionConfig, Deferred, VM_GATEWAY_IP, VM_IP, ipc, vmctrl};
use ed25519_dalek::VerifyingKey;
use ipnet::Ipv4Net;
#[cfg(target_os = "linux")]
use libc::VMADDR_CID_ANY;
use serde::Serialize;
use std::collections::{BTreeSet, HashMap, HashSet};
#[cfg(target_os = "linux")]
use std::ffi::CString;
use std::ffi::OsStr;
use std::fs;
use std::io::{self, Read, Write};
use std::net::IpAddr;
#[cfg(any(target_os = "freebsd", target_os = "macos"))]
use std::net::TcpListener;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitCode, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;
use std::{env, thread};
#[cfg(target_os = "linux")]
use sys_mount::{UnmountFlags, unmount};
#[cfg(target_os = "linux")]
use vsock::{VsockAddr, VsockListener};

use crate::utils::{script, script_output};

mod kernel_cfg;
mod telnet_session;
mod utils;
mod zfs;

#[derive(Parser)]
#[command(version, about, long_about = None)]
#[clap(disable_help_flag = true)]
struct Cli {
    #[command(subcommand)]
    command: SubCmd,
}

#[derive(clap::Subcommand)]
enum SubCmd {
    Mount(MountArgs),
    Shell(ShellArgs),
}

#[derive(clap::Args)]
#[clap(disable_help_flag = true)]
struct MountArgs {
    disk_path: String,
    mount_name: String,
    #[arg(short, long)]
    custom_mount_point: bool, // if true, mount_name is not a hint but override
    #[arg(short = 't', long = "types")]
    fs_type: Option<String>,
    #[arg(long = "fs-driver")]
    fs_driver: Option<String>,
    #[arg(short = 'o', long = "options")]
    mount_options: Option<String>,
    #[arg(short, long)]
    decrypt: Option<String>,
    #[arg(long)]
    assemble_raid: bool,
    #[arg(long)]
    metadata_probed: bool,
    #[arg(short, long)]
    action: Option<String>,
    /// Path to the key file inside the VM
    #[arg(long = "key-file")]
    key_file: Option<String>,
    #[arg(long = "nfs-export-opts")]
    nfs_export_opts: Option<String>,
    #[arg(long = "ignore-permissions")]
    ignore_permissions: bool,
    #[arg(short, long, value_delimiter = ',', num_args = 0..)]
    bind_addrs: Vec<String>,
    #[arg(short, long)]
    multi_device: bool,
    #[arg(short, long)]
    reuse_passphrase: bool,
    #[arg(short, long)]
    host_rpcbind: bool,
    #[arg(short, long)]
    native_network: Option<Ipv4Net>,
    #[arg(short, long)]
    verbose: bool,
    #[arg(long = "telnet-public-key")]
    telnet_public_key: Option<String>,
}

#[derive(clap::Args)]
struct ShellArgs {
    /// Optional command to execute instead of an interactive shell
    #[arg(long)]
    command: Option<String>,
    /// DNS server to write to /etc/resolv.conf (Linux only)
    #[arg(long)]
    dns_server: Option<String>,
    /// vmnet CIDR for network interface configuration (no-TSI mode)
    #[arg(short, long)]
    native_network: Option<Ipv4Net>,
    #[arg(short, long)]
    verbose: bool,
}

#[derive(Serialize, Debug)]
struct PortDef<'a> {
    local: &'a str,
    remote: &'a str,
}

fn expose_port(client: &reqwest::blocking::Client, port_def: &PortDef) -> anyhow::Result<()> {
    client
        .post(&format!("http://{VM_GATEWAY_IP}/services/forwarder/expose"))
        .json(port_def)
        .send()
        .and_then(|res| res.error_for_status())
        .context(format!("Failed to expose port: {:?}", port_def))?;

    Ok(())
}

#[cfg(target_os = "freebsd")]
fn add_network_hosts(
    vm_gateway_ip: std::net::Ipv4Addr,
    vm_ip: std::net::Ipv4Addr,
) -> anyhow::Result<()> {
    let mut hosts = fs::OpenOptions::new()
        .append(true)
        .open("/etc/hosts")
        .context("Failed to open /etc/hosts")?;

    writeln!(
        hosts,
        "\n{vm_gateway_ip}\tanylinuxfs-host\n{vm_ip}\tanylinuxfs-guest"
    )
    .context("Failed to append anylinuxfs hosts entries")?;

    Ok(())
}

fn init_network(
    bind_addrs: &[String],
    host_rpcbind: bool,
    native_network: Option<Ipv4Net>,
    #[allow(unused)] dns_server: Option<&str>,
) -> anyhow::Result<()> {
    let vm_gateway_ip = native_network
        .map(|net| net.hosts().next())
        .flatten()
        .unwrap_or(
            VM_GATEWAY_IP
                .parse()
                .context("Failed to parse VM_GATEWAY_IP")?,
        );

    // In TSI mode dns_server is passed from the host; otherwise fall back to
    // the gateway (native_network's first host, or the default VM_GATEWAY_IP).
    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    {
        #[cfg(target_os = "linux")]
        let resolv_conf = "/tmp/resolv.conf";
        #[cfg(target_os = "freebsd")]
        let resolv_conf = "/etc/resolv.conf";

        let dns = dns_server
            .map(str::to_owned)
            .unwrap_or_else(|| vm_gateway_ip.to_string());
        fs::write(resolv_conf, format!("nameserver {dns}\n"))
            .with_context(|| format!("Failed to write {resolv_conf}"))?;
    }

    // In TSI mode there is no virtual NIC to configure; the host kernel
    // handles networking transparently.  dns_server being Some is the TSI signal.
    #[cfg(target_os = "linux")]
    let tsi = dns_server.is_some();
    #[cfg(any(target_os = "freebsd", target_os = "macos"))]
    let tsi = false;

    if !tsi {
        let vm_ip = native_network
            .map(|net| net.hosts().nth(1))
            .flatten()
            .unwrap_or(VM_IP.parse().context("Failed to parse VM_IP")?);

        #[cfg(target_os = "freebsd")]
        add_network_hosts(vm_gateway_ip, vm_ip)?;

        let net_prefix_len = native_network.map(|net| net.prefix_len()).unwrap_or(24);

        #[cfg(target_os = "linux")]
        let script = format!(
            "ip addr add {vm_ip}/{net_prefix_len} dev eth0 \
                && ip link set eth0 up \
                && ip route add default via {vm_gateway_ip} dev eth0",
        );
        #[cfg(any(target_os = "freebsd", target_os = "macos"))]
        let script = format!(
            "ifconfig vtnet0 inet {vm_ip}/{net_prefix_len} \
                && route add default {vm_gateway_ip} \
                && ifconfig lo0 up",
        );

        Command::new("/bin/sh")
            .arg("-c")
            .arg(script)
            .status()
            .context("Failed to configure network interface")?;
    }

    if native_network.is_none() {
        let bind_addr_set: HashSet<_> = bind_addrs.iter().collect();
        let client = reqwest::blocking::Client::new();

        if !host_rpcbind {
            expose_port(
                &client,
                &PortDef {
                    local: ":111",
                    remote: &format!("{VM_IP}:111"),
                },
            )?;
        }

        for addr in bind_addr_set {
            expose_port(
                &client,
                &PortDef {
                    local: &format!("{addr}:2049"),
                    remote: &format!("{VM_IP}:2049"),
                },
            )?;
            expose_port(
                &client,
                &PortDef {
                    local: &format!("{addr}:32765"),
                    remote: &format!("{VM_IP}:32765"),
                },
            )?;
            expose_port(
                &client,
                &PortDef {
                    local: &format!("{addr}:32767"),
                    remote: &format!("{VM_IP}:32767"),
                },
            )?;
        }
    }

    Ok(())
}

#[cfg(target_os = "freebsd")]
fn setup_fs_overlay(dir: &str) -> anyhow::Result<()> {
    let status = script(&format!(
        "mount -t tmpfs tmpfs /overlay/{} && mount -t unionfs /overlay/{} /{}",
        dir, dir, dir
    ))
    .status()
    .context(format!("Failed to setup overlay for {}", dir))?;

    if !status.success() {
        anyhow::bail!("Failed to setup overlay for {}", dir);
    }

    Ok(())
}

#[cfg(target_os = "freebsd")]
fn setup_writable_dirs_for_nfsd() -> anyhow::Result<()> {
    for dir in &["etc", "var"] {
        setup_fs_overlay(dir)?;
    }
    Ok(())
}

fn exec_shell(cmd: Option<&str>) -> anyhow::Result<()> {
    let err = if let Some(cmd) = cmd {
        Command::new("/bin/sh").args(["-c", cmd]).exec()
    } else {
        #[cfg(target_os = "linux")]
        {
            Command::new("/bin/bash").arg("-l").exec()
        }
        #[cfg(any(target_os = "freebsd", target_os = "macos"))]
        {
            Command::new("/start-shell.sh").exec()
        }
    };
    Err(err).context("Failed to exec shell")
}

trait StreamListener: Send + Sync + 'static {
    fn incoming(&self) -> impl Iterator<Item = io::Result<impl Read + Write + Send>>;
}

#[cfg(target_os = "linux")]
impl StreamListener for VsockListener {
    fn incoming(&self) -> impl Iterator<Item = io::Result<impl Read + Write + Send>> {
        self.incoming()
    }
}

#[cfg(any(target_os = "freebsd", target_os = "macos"))]
impl StreamListener for TcpListener {
    fn incoming(&self) -> impl Iterator<Item = io::Result<impl Read + Write + Send>> {
        self.incoming()
    }
}

struct CtrlSocketServer {
    done_rx: mpsc::Receiver<()>,
    quit_rx: mpsc::Receiver<()>,
    report_tx: mpsc::Sender<vmctrl::Report>,
}

impl CtrlSocketServer {
    fn new(
        listener: impl StreamListener,
        native_network: Option<Ipv4Net>,
        bind_addrs: Vec<String>,
        telnet_public_key: String,
    ) -> Self {
        let (done_tx, done_rx) = mpsc::channel();
        let (quit_tx, quit_rx) = mpsc::channel();
        let (report_tx, report_rx) = mpsc::channel();

        _ = thread::spawn(move || {
            let done_tx = Arc::new(Mutex::new(Some(done_tx)));
            let report_rx = Arc::new(Mutex::new(Some(report_rx)));
            let telnetd = Arc::new(Mutex::new(None));

            thread::scope(|s| {
                let events_subscribed = Arc::new(AtomicBool::new(false));

                for stream in listener.incoming() {
                    let mut stream = match stream {
                        Ok(s) => s,
                        Err(e) => {
                            eprintln!("Failed to accept vmctrl connection: {}", e);
                            break;
                        }
                    };

                    let done_tx = Arc::clone(&done_tx);
                    let report_rx = Arc::clone(&report_rx);
                    let events_subscribed = Arc::clone(&events_subscribed);
                    let telnetd = Arc::clone(&telnetd);

                    if let Ok(cmd) = ipc::Handler::read_request(&mut stream) {
                        println!("Received command: '{:?}'", &cmd);
                        match cmd {
                            vmctrl::Request::Quit => {
                                _ = quit_tx.send(());
                                _ = ipc::Handler::write_response(
                                    &mut stream,
                                    &vmctrl::Response::Ack,
                                );
                                _ = stream.flush();

                                if !events_subscribed.load(Ordering::Relaxed) {
                                    if let Some(done_tx) = done_tx.lock().unwrap().take() {
                                        _ = done_tx.send(());
                                    }
                                }
                                break;
                            }
                            vmctrl::Request::SubscribeEvents => {
                                // Set the flag *before* spawning so a racing
                                // Quit that arrives on the next iteration of
                                // the accept loop sees the subscription as
                                // active and defers the done_tx signal to the
                                // subscriber (which will fire it after
                                // writing the ReportEvent response).
                                events_subscribed.store(true, Ordering::Relaxed);
                                s.spawn(move || {
                                    if let Some(report_rx) = report_rx.lock().unwrap().take() {
                                        let report = report_rx.recv().map_or_else(
                                            |e| vmctrl::Report {
                                                kernel_log: e.to_string().into(),
                                            },
                                            |v| v,
                                        );
                                        if let Err(e) = ipc::Handler::write_response(
                                            &mut stream,
                                            &vmctrl::Response::ReportEvent(report),
                                        ) {
                                            eprintln!(
                                                "Failed to write VM report response: {:#}",
                                                e
                                            );
                                        } else {
                                            _ = stream.flush();
                                            println!("Sent report to vmctrl client");
                                        }
                                        if let Some(done_tx) = done_tx.lock().unwrap().take() {
                                            _ = done_tx.send(());
                                        }
                                    } else {
                                        eprintln!("Report channel already taken");
                                    }
                                });
                            }
                            vmctrl::Request::StartTelnet => {
                                let response = start_telnetd(
                                    native_network,
                                    &bind_addrs,
                                    &telnet_public_key,
                                    &telnetd,
                                )
                                .map(|()| vmctrl::Response::TelnetReady { port: 2323 });
                                match response {
                                    Ok(response) => {
                                        _ = ipc::Handler::write_response(&mut stream, &response);
                                        _ = stream.flush();
                                    }
                                    Err(error) => {
                                        eprintln!("Failed to start Telnet service: {error:#}");
                                    }
                                }
                            }
                        }
                    }
                }
            });
        });

        Self {
            done_rx,
            quit_rx,
            report_tx,
        }
    }

    fn wait_for_quit_cmd(&self) {
        _ = self.quit_rx.recv();
    }

    fn send_report(&self, report: vmctrl::Report) -> anyhow::Result<()> {
        self.report_tx
            .send(report)
            .context("Failed to send report to ctrl socket")?;

        // wait for the thread that actually sends the data
        _ = self.done_rx.recv();
        Ok(())
    }
}

fn start_telnetd(
    native_network: Option<Ipv4Net>,
    bind_addrs: &[String],
    telnet_public_key: &str,
    telnetd: &Mutex<Option<Child>>,
) -> anyhow::Result<()> {
    let mut telnetd = telnetd.lock().unwrap();
    if let Some(child) = telnetd.as_mut() {
        if child
            .try_wait()
            .context("Check Telnet service status")?
            .is_none()
        {
            return Ok(());
        }
    }

    #[cfg(target_os = "freebsd")]
    ensure_telnet_pty()?;

    let mut command = telnetd_command(telnet_public_key);
    let child = command.spawn().context("Start Telnet service")?;

    if native_network.is_none() {
        let client = reqwest::blocking::Client::new();
        for local in telnet_forward_locals(bind_addrs) {
            let port_def = PortDef {
                local: &local,
                remote: &format!("{VM_IP}:2323"),
            };
            if let Err(error) = expose_port(&client, &port_def) {
                let mut child = child;
                _ = child.kill();
                return Err(error);
            }
        }
    }

    *telnetd = Some(child);
    Ok(())
}

fn telnet_forward_locals(bind_addrs: &[String]) -> BTreeSet<String> {
    bind_addrs
        .iter()
        .filter_map(|addr| parse_scoped_ip_addr(addr))
        .filter(|(_, ip)| ip.is_loopback())
        .filter_map(|(addr, ip)| match ip {
            IpAddr::V4(_) if !addr.contains('%') => Some(format!("{addr}:2323")),
            IpAddr::V4(_) => None,
            IpAddr::V6(_) => Some(format!("[{addr}]:2323")),
        })
        .collect()
}

fn validate_telnet_public_key(encoded: &str) -> anyhow::Result<VerifyingKey> {
    let key: [u8; 32] = STANDARD_NO_PAD
        .decode(encoded)
        .context("Decode Telnet public key")?
        .try_into()
        .map_err(|_| anyhow::anyhow!("Invalid Telnet public key length"))?;
    VerifyingKey::from_bytes(&key).context("Invalid Telnet public key")
}

fn parse_scoped_ip_addr(addr: &str) -> Option<(&str, IpAddr)> {
    let addr = addr
        .strip_prefix('[')
        .and_then(|addr| addr.strip_suffix(']'))
        .unwrap_or(addr);
    let ip = addr.split_once('%').map_or(addr, |(ip, _)| ip);
    ip.parse().ok().map(|ip| (addr, ip))
}

#[cfg(target_os = "freebsd")]
fn ensure_telnet_pty() -> anyhow::Result<()> {
    if Path::new("/dev/ptmx").exists() {
        return Ok(());
    }

    let status = Command::new("/sbin/kldload")
        .arg("pty")
        .status()
        .context("Load PTY driver for Telnet")?;
    if !status.success() && !Path::new("/dev/ptmx").exists() {
        anyhow::bail!("Load PTY driver for Telnet exited with {status}");
    }
    if !Path::new("/dev/ptmx").exists() {
        anyhow::bail!("PTY driver loaded without creating /dev/ptmx required by Telnet");
    }
    Ok(())
}

fn telnetd_command(telnet_public_key: &str) -> Command {
    #[cfg(target_os = "linux")]
    let mut command = Command::new("/bin/busybox-extras");
    #[cfg(any(target_os = "freebsd", target_os = "macos"))]
    let mut command = Command::new("/usr/local/bin/busybox");

    command.args([
        "telnetd",
        "-F",
        "-p",
        "2323",
        "-b",
        "0.0.0.0",
        "-l",
        "/telnet-session",
        "-f",
        "/dev/null",
    ]);
    command.env("ALFS_TELNET_PUBLIC_KEY", telnet_public_key);
    command
}

fn is_read_only_set<'a>(mut mount_options: impl Iterator<Item = &'a str>) -> bool {
    mount_options.any(|opt| opt == "ro")
}

fn terminate_child(child: &mut Child, child_name: &str) -> anyhow::Result<()> {
    common_utils::terminate_child(child, child_name, None)
}

struct CustomActionRunner {
    config: Option<CustomActionConfig>,
    env: HashMap<String, String>,
}

impl CustomActionRunner {
    pub fn new(config: Option<CustomActionConfig>) -> Self {
        Self {
            config,
            env: HashMap::new(),
        }
    }

    pub fn set_env(&mut self, key: impl Into<String>, value: String) {
        self.env.insert(key.into(), value);
    }

    fn execute_action(&self, command: impl AsRef<OsStr>) -> anyhow::Result<()> {
        let status = Command::new("/bin/sh")
            .arg("-c")
            .arg(command)
            .envs(self.env.iter())
            .status()?;

        if !status.success() {
            anyhow::bail!(
                "command failed with status: {}",
                status
                    .code()
                    .map(|c| c.to_string())
                    .unwrap_or("unknown".to_owned())
            );
        }
        Ok(())
    }

    pub fn before_mount(&self) -> anyhow::Result<()> {
        if let Some(action) = &self.config {
            if !action.before_mount().is_empty() {
                println!("<anylinuxfs-force-output:on>");
                println!("Running before_mount action: `{}`", action.before_mount());
                let result = self.execute_action(action.before_mount());
                println!("<anylinuxfs-force-output:off>");
                result?;
            }
        }
        Ok(())
    }

    pub fn after_mount(&self) -> anyhow::Result<()> {
        if let Some(action) = &self.config {
            if !action.after_mount().is_empty() {
                println!("<anylinuxfs-force-output:on>");
                println!("Running after_mount action: `{}`", action.after_mount());
                let result = self.execute_action(action.after_mount());
                println!("<anylinuxfs-force-output:off>");
                result?;
            }
        }
        Ok(())
    }

    pub fn before_unmount(&self) -> anyhow::Result<()> {
        if let Some(action) = &self.config {
            if !action.before_unmount().is_empty() {
                println!(
                    "Running before_unmount action: `{}`",
                    action.before_unmount()
                );
                self.execute_action(action.before_unmount())?;
            }
        }
        Ok(())
    }
}

// TODO: we might need this for custom actions on FreeBSD
#[cfg(target_os = "linux")]
fn statfs(path: impl AsRef<Path>) -> io::Result<libc::statfs> {
    let c_path = CString::from_path(path.as_ref());
    let mut buf: libc::statfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statfs(c_path.as_ptr(), &mut buf) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(buf)
}

fn export_args_for_path(
    _path: &str,
    export_mode: &str,
    _fsid: usize,
    export_args_override: Option<&str>,
) -> anyhow::Result<String> {
    #[cfg(target_os = "linux")]
    let mut export_args = if let Some(override_args) = export_args_override {
        override_args.to_owned()
    } else {
        format!("{export_mode},no_subtree_check,no_root_squash,insecure")
    };
    #[cfg(any(target_os = "freebsd", target_os = "macos"))]
    let export_args = if let Some(override_args) = export_args_override {
        override_args.to_owned()
    } else {
        format!(
            "{}-maproot=root",
            if export_mode == "ro" { "-ro " } else { "" }
        )
    };

    #[cfg(target_os = "linux")]
    if statfs(_path)
        .with_context(|| format!("statfs failed for {_path}"))?
        .f_type
        == 0x65735546
    {
        // exporting FUSE requires fsid
        if !export_args.contains("fsid=") {
            export_args += &format!(",fsid={}", _fsid)
        }
    }
    Ok(export_args)
}

const ALFS_PASSPHRASE_PREFIX: &[u8] = b"ALFS_PASSPHRASE";

fn get_pwds_from_env() -> HashMap<usize, BString> {
    let mut pwds = HashMap::new();
    for (key, value) in env::vars_os() {
        let key_bstr = BString::from(key.as_bytes());
        if key_bstr.starts_with(ALFS_PASSPHRASE_PREFIX) {
            let idx = key_bstr
                .strip_prefix(ALFS_PASSPHRASE_PREFIX)
                .and_then(|s| str::from_utf8(s).ok())
                .and_then(|s| s.parse::<usize>().ok())
                .unwrap_or(1);
            let pwd = BString::from(value.as_bytes());
            pwds.insert(idx, pwd);
        }
    }
    pwds
}

#[cfg(any(target_os = "freebsd", target_os = "macos"))]
const KEY_FILE_MOUNT_DIR: &str = "/tmp/alfs_keyfiles";
#[cfg(any(target_os = "freebsd", target_os = "macos"))]
const KEY_FILE_ISO_DEV: &str = "/dev/iso9660/ALFS_KEYFILE";
#[cfg(any(target_os = "freebsd", target_os = "macos"))]
const KEY_FILE_NAME_IN_ISO: &str = "keyfile";

/// Resolve the key file path inside the VM.
/// For Linux: the path is directly accessible (passed via --key-file).
/// For FreeBSD: if the key file ISO device exists (identified by label ALFS_KEYFILE),
/// mount it and return the path to the key file inside it.
#[allow(unused_variables)]
fn setup_key_file_path(
    key_file: Option<String>,
    deferred: &mut Deferred,
) -> anyhow::Result<Option<String>> {
    #[cfg(any(target_os = "freebsd", target_os = "macos"))]
    if Path::new(KEY_FILE_ISO_DEV).exists() {
        fs::create_dir_all(KEY_FILE_MOUNT_DIR).context("Failed to create key file mount dir")?;
        let status = Command::new("mount")
            .args(["-t", "cd9660", KEY_FILE_ISO_DEV, KEY_FILE_MOUNT_DIR])
            .status()
            .context("Failed to mount key file ISO")?;
        if !status.success() {
            anyhow::bail!(
                "Failed to mount key file ISO {}: exit code {}",
                KEY_FILE_ISO_DEV,
                status.code().unwrap_or(-1)
            );
        }
        deferred.add(|| {
            let _ = Command::new("umount").arg(KEY_FILE_MOUNT_DIR).status();
        });
        return Ok(Some(format!(
            "{}/{}",
            KEY_FILE_MOUNT_DIR, KEY_FILE_NAME_IN_ISO
        )));
    }

    Ok(key_file)
}

fn main() -> ExitCode {
    if env::args_os().next().and_then(|path| {
        std::path::Path::new(&path)
            .file_name()
            .map(|name| name == "telnet-session")
    }) == Some(true)
    {
        return telnet_session::run().map_or_else(
            |error| {
                eprintln!("{error:#}");
                ExitCode::FAILURE
            },
            |_| ExitCode::SUCCESS,
        );
    }
    if let Err(e) = run() {
        eprintln!("Error: {:#}", e);
        eprintln!("<anylinuxfs-exit-code:1>");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

fn mount_tmpfs(paths: &[&str]) -> anyhow::Result<()> {
    for path in paths {
        let status = script(&format!("mount -t tmpfs tmpfs {}", path))
            .status()
            .context(format!("Failed to mount tmpfs on {path}"))?;

        if !status.success() {
            anyhow::bail!("Failed to mount tmpfs on {path}");
        }
    }
    Ok(())
}

const KERNEL_LOG_PATH: &str = "/tmp/kernel.log";

/// Bundles the mutable disk/volume state that flows through the entire
/// vmproxy lifecycle — decryption, volume activation, filesystem detection,
/// mount-label resolution, mounting, and NFS export generation.
struct VmDiskContext {
    disk_path: String,
    fs_type: Option<String>,
    fs_driver: Option<String>,
    mount_options: Option<String>,
    mount_name: String,
    verbose: bool,
    metadata_probed: bool,
    mapper_ident_prefix: &'static str,
    cryptsetup_op: &'static str,
    assemble_raid: bool,
    env_pwds: HashMap<usize, BString>,
    key_file_path: Option<String>,
    // Derived state (populated during the lifecycle)
    is_raid: bool,
    is_zfs: bool,
    zfs_mountpoints: Vec<zfs::Mountpoint>,
    zfs_pools: Vec<String>,
}

impl VmDiskContext {
    fn new(cli: &MountArgs, key_file_path: Option<String>) -> Self {
        let (mapper_ident_prefix, cryptsetup_op) = match cli.fs_type.as_deref() {
            Some("crypto_LUKS") => ("luks", "open"),
            Some("BitLocker") => ("btlk", "bitlkOpen"),
            _ => ("luks", "open"),
        };

        VmDiskContext {
            disk_path: cli.disk_path.clone(),
            fs_type: cli.fs_type.clone(),
            fs_driver: cli.fs_driver.clone(),
            mount_options: cli.mount_options.clone(),
            mount_name: cli.mount_name.clone(),
            verbose: cli.verbose,
            metadata_probed: cli.metadata_probed,
            mapper_ident_prefix,
            cryptsetup_op,
            assemble_raid: cli.assemble_raid,
            env_pwds: get_pwds_from_env(),
            key_file_path,
            is_raid: false,
            is_zfs: false,
            zfs_mountpoints: vec![],
            zfs_pools: vec![],
        }
    }

    fn env_has_passphrase(&self) -> bool {
        !self.env_pwds.is_empty()
    }

    fn is_logical(&self) -> bool {
        self.disk_path.starts_with("/dev/mapper") || self.is_raid
    }

    fn specified_read_only(&self) -> bool {
        self.mount_options
            .as_deref()
            .map(|opts| is_read_only_set(opts.split(',')))
            .unwrap_or(false)
    }

    /// Disable TTY echo on `fd` with `TCSANOW` (without flushing pending input)
    /// and return the previous `termios` attributes for restoration.
    fn disable_tty_echo(fd: libc::c_int) -> Option<libc::termios> {
        if unsafe { libc::isatty(fd) } == 0 {
            return None;
        }
        let mut orig = std::mem::MaybeUninit::<libc::termios>::uninit();
        if unsafe { libc::tcgetattr(fd, orig.as_mut_ptr()) } != 0 {
            return None;
        }
        let orig = unsafe { orig.assume_init() };
        let mut no_echo = orig;
        no_echo.c_lflag &= !(libc::ECHO | libc::ECHONL);
        if unsafe { libc::tcsetattr(fd, libc::TCSANOW, &no_echo) } != 0 {
            return None;
        }
        Some(orig)
    }

    /// Read a passphrase from the guest TTY while suppressing echo *before*
    /// signaling `<anylinuxfs-passphrase-prompt:start>` to the host.
    ///
    /// Disabling echo up front prevents a fast caller (e.g. `expect` or paste)
    /// from echoing the passphrase in plaintext into the console log, and using
    /// `rpassword` (`TCSANOW`) instead of letting `cryptsetup` inherit the TTY
    /// (`TCSAFLUSH`) avoids discarding early keystrokes.
    fn read_passphrase_from_tty(deferred: &mut Deferred) -> anyhow::Result<BString> {
        let orig_termios = Self::disable_tty_echo(libc::STDIN_FILENO);
        let restore_echo = orig_termios.map(|orig| {
            deferred.add(move || unsafe {
                libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &orig);
            })
        });

        println!("<anylinuxfs-passphrase-prompt:start>");
        let _ = io::stdout().flush();
        let prompt_end = deferred.add(|| {
            println!("<anylinuxfs-passphrase-prompt:end>");
            let _ = io::stdout().flush();
        });

        let pwd = BString::from(
            rpassword::read_password()
                .context("Failed to read passphrase from terminal")?
                .as_bytes(),
        );
        deferred.call_now(prompt_end);
        if let Some(action) = restore_echo {
            deferred.call_now(action);
        }
        Ok(pwd)
    }

    /// Decrypt LUKS/BitLocker volumes using cryptsetup.
    fn decrypt(
        &self,
        decrypt_devs: &str,
        reuse_passphrase: bool,
        deferred: &mut Deferred,
    ) -> anyhow::Result<()> {
        let env_has_passphrase = self.env_has_passphrase();
        let pwd_for_all = if reuse_passphrase && self.key_file_path.is_none() {
            let pwd = if let Some(passphrase) = self.env_pwds.get(&1) {
                BString::from(passphrase.as_bytes())
            } else if env_has_passphrase {
                anyhow::bail!(
                    "Missing environment variable {}",
                    ALFS_PASSPHRASE_PREFIX.as_bstr()
                );
            } else {
                Self::read_passphrase_from_tty(deferred)?
            };
            Some(pwd)
        } else {
            None
        };

        let key_file_args: &[&str] = if let Some(key_file) = self.key_file_path.as_deref() {
            &["--key-file", key_file]
        } else {
            &[]
        };
        let input_mode = if self.key_file_path.is_some() {
            Stdio::inherit
        } else {
            Stdio::piped
        };

        for (i, dev) in decrypt_devs.split(",").enumerate() {
            let prompt_pwd = if self.key_file_path.is_some() || pwd_for_all.is_some() {
                None
            } else if let Some(env_pwd) = self.env_pwds.get(&(i + 1)) {
                Some(BString::from(env_pwd.as_bytes()))
            } else if env_has_passphrase {
                anyhow::bail!(
                    "Missing environment variable {}{} for device {}",
                    ALFS_PASSPHRASE_PREFIX.as_bstr(),
                    i + 1,
                    dev
                );
            } else {
                Some(Self::read_passphrase_from_tty(deferred)?)
            };

            let mut cryptsetup = Command::new("/sbin/cryptsetup")
                .arg("-T1")
                .arg(self.cryptsetup_op)
                .args(key_file_args)
                .arg(&dev)
                .arg(format!("{}{i}", self.mapper_ident_prefix))
                .stdin(input_mode())
                .spawn()?;

            let pwd = pwd_for_all.as_ref().or(prompt_pwd.as_ref());
            let cryptsetup_result = if let Some(pwd) = pwd {
                {
                    let mut stdin = cryptsetup
                        .stdin
                        .take()
                        .context("Failed to open stdin pipe for cryptsetup")?;
                    stdin.write_all(pwd.as_bytes())?;
                } // must close stdin before waiting for child
                cryptsetup.wait()?
            } else {
                cryptsetup.wait()?
            };

            if !cryptsetup_result.success() {
                anyhow::bail!(
                    "Failed to open encrypted device '{}': {}",
                    dev,
                    cryptsetup_result
                        .code()
                        .map(|c| c.to_string())
                        .unwrap_or("unknown".to_owned())
                );
            }
        }
        Ok(())
    }

    /// Activate RAID and LVM volumes, updating `disk_path` and `fs_type`.
    fn activate_volume_managers(&mut self) -> anyhow::Result<()> {
        self.is_raid = self.assemble_raid || self.disk_path.starts_with("/dev/md");
        if self.is_raid {
            let _mdadm_assemble_result = Command::new("/sbin/mdadm")
                .arg("--assemble")
                .arg("--scan")
                .status()
                .context("Failed to run mdadm command")?;

            let md_path = script_output("mdadm --detail --scan | cut -d' ' -f2")
                .context("Failed to get RAID device path from mdadm")?
                .trim()
                .to_owned();

            if !md_path.is_empty() && !self.disk_path.starts_with("/dev/mapper") {
                self.disk_path = md_path;
            }
        }

        #[cfg(target_os = "linux")]
        let _vgchange_result = Command::new("/sbin/vgchange")
            .arg("-ay")
            .status()
            .context("Failed to run vgchange command")?;

        match self.fs_type.as_deref() {
            Some("crypto_LUKS") | Some("BitLocker") => {
                self.disk_path = format!("/dev/mapper/{}0", self.mapper_ident_prefix);
                self.fs_type = None;
            }
            _ => {}
        }

        self.is_zfs = self.fs_type.as_deref() == Some("zfs_member");
        Ok(())
    }

    /// Detect filesystem type from the disk using the native OS utility.
    fn detect_fs_type(&mut self) -> anyhow::Result<()> {
        if self.disk_path.is_empty() {
            return Ok(());
        }

        match self.fs_type.as_deref() {
            Some("auto") | None => {
                #[cfg(target_os = "linux")]
                let fs = Command::new("/sbin/blkid")
                    .arg(&self.disk_path)
                    .arg("-s")
                    .arg("TYPE")
                    .arg("-o")
                    .arg("value")
                    .output()
                    .context("Failed to run blkid command")?
                    .stdout;

                #[cfg(any(target_os = "freebsd", target_os = "macos"))]
                let fs = Command::new("/usr/sbin/fstyp")
                    .arg("-u")
                    .arg(&self.disk_path)
                    .output()
                    .context("Failed to run fstyp command")?
                    .stdout;

                let fs = String::from_utf8_lossy(&fs).trim().to_owned();
                println!("<anylinuxfs-type:{}>", &fs);
                self.fs_type = if !fs.is_empty() { Some(fs) } else { None };
            }
            Some("zfs_member") => {
                self.fs_type = Some("zfs".to_owned());
                println!("<anylinuxfs-type:{}>", self.fs_type.as_deref().unwrap());
            }
            _ => (),
        }
        self.is_zfs = matches!(self.fs_type.as_deref(), Some("zfs" | "zfs_member"));
        Ok(())
    }

    /// Resolve a filesystem label for the mount point name.
    fn resolve_mount_label(&mut self) -> anyhow::Result<()> {
        if self.disk_path.is_empty() {
            return Ok(());
        }

        if self.is_zfs {
            #[cfg(target_os = "linux")]
            script("modprobe zfs")
                .status()
                .context("Failed to load zfs module")?;
            let label = "zfs_root".to_owned();
            println!("<anylinuxfs-label:{}>", &label);
            self.mount_name = label;
            return Ok(());
        }

        if self.metadata_probed && !self.is_logical() {
            return Ok(());
        }

        #[cfg(target_os = "linux")]
        let label = Command::new("/sbin/blkid")
            .arg(&self.disk_path)
            .arg("-s")
            .arg("LABEL")
            .arg("-o")
            .arg("value")
            .output()
            .context("Failed to run blkid command")?
            .stdout;

        #[cfg(target_os = "freebsd")]
        let label = Command::new("/usr/sbin/fstyp")
            .arg("-l")
            .arg(&self.disk_path)
            .output()
            .context("Failed to run fstyp command")?
            .stdout;

        #[cfg(target_os = "linux")]
        if let Some(label) =
            path_safe_label_name(&String::from_utf8_lossy(&label).trim().to_owned())
        {
            println!("<anylinuxfs-label:{}>", &label);
            self.mount_name = label;
        }

        #[cfg(target_os = "freebsd")]
        if let Some(label) = fstyp_label(&label).and_then(|label| path_safe_label_name(&label)) {
            println!("<anylinuxfs-label:{}>", &label);
            self.mount_name = label;
        }
        Ok(())
    }

    /// Import ZFS pools and populate zfs_mountpoints / zfs_pools.
    fn import_zfs_pools(&mut self, mount_point: &str) -> anyhow::Result<()> {
        if !self.is_zfs {
            return Ok(());
        }
        let (status, mountpoints, zpools) =
            zfs::import_all_zpools(mount_point, self.specified_read_only())?;
        if !status.success() {
            anyhow::bail!(
                "Importing zpools failed with error code {}",
                status
                    .code()
                    .map(|c| c.to_string())
                    .unwrap_or("unknown".to_owned())
            );
        }
        self.zfs_mountpoints = mountpoints;
        self.zfs_pools = zpools;
        Ok(())
    }

    /// Mount the filesystem (ZFS or regular) and register deferred cleanup.
    fn mount(&self, mount_point: &str, deferred: &mut Deferred) -> anyhow::Result<()> {
        let mnt_args = if !self.is_zfs {
            let mnt_args = [
                "-t",
                self.fs_driver
                    .as_deref()
                    .or(self.fs_type.as_deref())
                    .unwrap_or("auto"),
                &self.disk_path,
                mount_point,
            ]
            .into_iter()
            .chain(
                self.mount_options
                    .as_deref()
                    .into_iter()
                    .flat_map(|opts| ["-o", opts]),
            )
            .chain(self.verbose.then_some("-v").into_iter());

            let mnt_args: Vec<&str> = mnt_args.collect();
            println!("mount args: {:?}", &mnt_args);
            mnt_args
        } else {
            vec![]
        };

        // we must show any output of mount command
        // in case there's a warning (e.g. NTFS cannot be accessed rw)
        println!("<anylinuxfs-force-output:on>");
        let force_output_off = deferred.add(|| {
            println!("<anylinuxfs-force-output:off>");
        });

        let mnt_result = if self.is_zfs {
            zfs::mount_datasets(
                &self.zfs_mountpoints,
                &self.env_pwds,
                self.key_file_path.as_deref(),
            )?
        } else {
            let mount_bin = if cfg!(target_os = "freebsd") {
                "/sbin/mount"
            } else {
                "/bin/mount"
            };
            Command::new(mount_bin)
                .args(mnt_args)
                .status()
                .context("Failed to run mount command")?
        };

        if !mnt_result.success() {
            anyhow::bail!(
                "Mounting {} on {} failed with error code {}",
                self.disk_path,
                mount_point,
                mnt_result
                    .code()
                    .map(|c| c.to_string())
                    .unwrap_or("unknown".to_owned())
            );
        }
        deferred.call_now(force_output_off);

        println!(
            "'{}' mounted successfully on '{}', filesystem {}.",
            self.disk_path,
            mount_point,
            self.fs_type.as_deref().unwrap_or("unknown")
        );

        let is_zfs = self.is_zfs;
        let zfs_export_script = self
            .zfs_pools
            .iter()
            .rev()
            .map(|pool| format!("zpool export {}", pool))
            .collect::<Vec<String>>()
            .join(" && ");

        deferred.add({
            let mount_point = mount_point.to_owned();
            move || {
                let mut backoff = Duration::from_millis(50);
                let umount_action: &dyn Fn() -> _ = if is_zfs {
                    &|| script(&zfs_export_script).status().map(|_| ())
                } else {
                    #[cfg(target_os = "linux")]
                    {
                        &|| unmount(&mount_point, UnmountFlags::empty())
                    }
                    #[cfg(not(target_os = "linux"))]
                    {
                        &|| Ok(())
                    }
                };
                while let Err(e) = umount_action() {
                    eprintln!("Failed to unmount '{}': {}", &mount_point, e);
                    thread::sleep(backoff);
                    backoff = std::cmp::min(backoff * 2, Duration::from_secs(32));
                }
                println!("Unmounted '{}' successfully.", &mount_point);

                _ = fs::remove_dir(&mount_point);
            }
        });

        Ok(())
    }

    /// Build NFS export configuration and write /etc/exports (or /tmp/exports).
    fn build_nfs_exports(
        &self,
        export_paths: Vec<String>,
        export_mode: &str,
        effective_export_args_override: Option<&str>,
    ) -> anyhow::Result<()> {
        let all_exports = if self.is_zfs {
            let mut paths: BTreeSet<_> = self
                .zfs_mountpoints
                .iter()
                .map(|m| m.path.clone())
                .collect();

            for path in &export_paths {
                paths.insert(path.clone());
            }

            let mut exports = vec![];
            for (i, p) in paths.into_iter().enumerate() {
                let a = export_args_for_path(&p, export_mode, i, effective_export_args_override)?;
                exports.push((p, a));
            }
            exports
        } else {
            let mut exports = vec![];
            let paths: BTreeSet<_> = export_paths.into_iter().collect();
            for (i, path) in paths.into_iter().enumerate() {
                let args =
                    export_args_for_path(&path, export_mode, i, effective_export_args_override)?;
                exports.push((path, args));
            }
            exports
        };
        let mut exports_content = String::new();

        for (export_path, export_args) in &all_exports {
            println!("<anylinuxfs-nfs-export:{}>", export_path);
            #[cfg(target_os = "linux")]
            {
                exports_content += &format!("\"{}\"      *({})\n", export_path, export_args);
            }
            #[cfg(any(target_os = "freebsd", target_os = "macos"))]
            {
                exports_content += &format!("{} {},network 0.0.0.0/0\n", export_path, export_args);
            }
        }

        let nfs_exports_path = if cfg!(target_os = "freebsd") {
            "/etc/exports"
        } else {
            "/tmp/exports"
        };

        fs::write(nfs_exports_path, exports_content)
            .context(format!("Failed to write to {}", nfs_exports_path))?;
        println!("Successfully initialized {}.", nfs_exports_path);
        Ok(())
    }
}

fn run() -> anyhow::Result<()> {
    let cli = Cli::parse();

    #[cfg(target_os = "linux")]
    let tmpfs_dirs = &[
        "/.config",
        "/.cache",
        "/mnt",
        "/tmp",
        "/run",
        "/var/lib/nfs",
        "/etc/lvm/archive",
        "/etc/lvm/backup",
    ];

    #[cfg(any(target_os = "freebsd", target_os = "macos"))]
    let tmpfs_dirs = &["/mnt", "/tmp"];

    mount_tmpfs(tmpfs_dirs)?;

    #[cfg(target_os = "linux")]
    for dir in ["/var/lib/nfs/rpc_pipefs", "/var/lib/nfs/sm"] {
        fs::create_dir_all(dir).with_context(|| format!("Failed to create directory '{}'", dir))?;
    }

    #[cfg(target_os = "freebsd")]
    {
        setup_writable_dirs_for_nfsd().context("Failed to setup writable dirs for nfsd")?;
    }

    if let SubCmd::Shell(ref args) = cli.command {
        init_network(&[], true, args.native_network, args.dns_server.as_deref())
            .context("Failed to initialize network")?;
        exec_shell(args.command.as_deref())?;
        unreachable!();
    }

    // Shadow `cli` with MountArgs for the rest of the function.
    let SubCmd::Mount(ref cli) = cli.command else {
        unreachable!()
    };

    let telnet_public_key = cli
        .telnet_public_key
        .as_deref()
        .context("Missing Telnet public key")?;
    validate_telnet_public_key(telnet_public_key)?;

    init_network(&cli.bind_addrs, cli.host_rpcbind, cli.native_network, None)
        .context("Failed to initialize network")?;

    #[cfg(target_os = "linux")]
    let listener = {
        let addr = VsockAddr::new(VMADDR_CID_ANY, 12700);
        VsockListener::bind(&addr)?
    };
    #[cfg(any(target_os = "freebsd", target_os = "macos"))]
    let listener = TcpListener::bind(&format!("0.0.0.0:{}", VM_CTRL_PORT))?;

    let ctrl_server = CtrlSocketServer::new(
        listener,
        cli.native_network,
        cli.bind_addrs.clone(),
        telnet_public_key.to_owned(),
    );
    println!("<anylinuxfs-vmproxy-ready>");

    let mut deferred = Deferred::new();

    deferred.add(|| {
        let kernel_log_warning = format!(
            "Warning: failed to dump dmesg output to {}",
            KERNEL_LOG_PATH
        );
        match script(&format!("dmesg > {}", KERNEL_LOG_PATH)).status() {
            Ok(status) if !status.success() => {
                eprintln!("{}", kernel_log_warning);
            }
            Err(e) => {
                eprintln!("{}: {:#}", kernel_log_warning, e);
            }
            _ => {}
        }

        let mut kernel_log_content = Vec::new();
        match fs::File::open(KERNEL_LOG_PATH) {
            Ok(mut kernel_log_file) => _ = kernel_log_file.read_to_end(&mut kernel_log_content),
            Err(_) => {}
        }
        // we must move the log somewhere persistent where the host can access it;
        // guests such as FreeBSD might not be running from a virtiofs mounted root
        ctrl_server
            .send_report(vmctrl::Report {
                kernel_log: kernel_log_content.into(),
            })
            .ok();
    });

    let custom_action_cfg = if let Some(action) = cli.action.as_deref() {
        Some(CustomActionConfig::percent_decode(action)?)
    } else {
        None
    };
    let nfs_export_override = custom_action_cfg
        .as_ref()
        .map(|cfg| cfg.override_nfs_export().to_owned())
        .filter(|s| !s.is_empty());
    let nfs_export_subdirs = custom_action_cfg
        .as_ref()
        .map(|cfg| cfg.nfs_export_subdirs().to_vec())
        .unwrap_or_default();
    let export_args_override = cli.nfs_export_opts.as_deref();
    let ignore_permissions = cli.ignore_permissions;
    let mut custom_action = CustomActionRunner::new(custom_action_cfg);

    // Resolve key file path inside the VM.
    // For Linux: the path is directly accessible via the virtiofs rootfs (--key-file arg).
    // For FreeBSD: detect the ISO by label and mount it automatically.
    let key_file_path = setup_key_file_path(cli.key_file.clone(), &mut deferred)
        .context("Failed to set up encryption key file")?;

    let mut dsk = VmDiskContext::new(cli, key_file_path);

    // decrypt LUKS/BitLocker volumes if any
    if let Some(decrypt) = &cli.decrypt {
        dsk.decrypt(decrypt, cli.reuse_passphrase, &mut deferred)?;
    }

    dsk.activate_volume_managers()?;

    dsk.detect_fs_type()?;

    if !cli.custom_mount_point {
        dsk.resolve_mount_label()?;
    }

    // scan multidisk volumes
    if cli.multi_device && dsk.fs_type.as_deref() == Some("btrfs") {
        Command::new("/sbin/btrfs")
            .args(["device", "scan"])
            .status()
            .context("Failed to run btrfs command")?;
    }

    common_utils::fail_for_known_nonmountable_types(dsk.fs_type.as_deref())?;

    let mount_point = if !dsk.mount_name.is_empty() {
        let mount_point = format!("/mnt/{}", dsk.mount_name);
        custom_action.set_env("ALFS_VM_MOUNT_POINT", mount_point.clone());

        fs::create_dir_all(&mount_point)
            .context(format!("Failed to create directory '{}'", &mount_point))?;
        println!("Directory '{}' created successfully.", &mount_point);
        mount_point
    } else {
        "".into()
    };

    dsk.import_zfs_pools(&mount_point)?;

    #[cfg(all(feature = "freebsd", target_os = "linux"))]
    {
        // Inform the user about ZFS crypto performance on Linux arm64 and suggest using FreeBSD
        if dsk.zfs_mountpoints.iter().any(|m| m.encrypted) {
            println!("<anylinuxfs-force-output:on>");
            println!("Warning: Using encrypted ZFS datasets on Linux with ARM64 hardware results");
            println!("in degraded performance due to GPL/CDDL license incompatibility.");
            println!("You can use a FreeBSD VM which is not affected by this issue.");
            println!(
                "Simply run `anylinuxfs config --zfs-os freebsd` to set it as default for ZFS."
            );
            println!("For more information, see https://github.com/openzfs/zfs/issues/12171");
            println!("<anylinuxfs-force-output:off>");
        }
    }

    custom_action
        .before_mount()
        .context("before_mount action")?;

    if !dsk.disk_path.is_empty() && !mount_point.is_empty() {
        dsk.mount(&mount_point, &mut deferred)?;
    }

    custom_action.after_mount().context("after_mount action")?;

    deferred.add(move || {
        if let Err(e) = custom_action.before_unmount() {
            eprintln!("before_unmount action: {:#}", e);
        };
    });

    let effective_mount_options = {
        let opts = script_output(&format!(
            "mount | grep {} | awk -F'(' '{{ print $2 }}' | tr -d ')'",
            &dsk.disk_path
        ))
        .with_context(|| format!("Failed to get mount options for {}", &dsk.disk_path))?
        .trim()
        .to_owned();
        println!("Effective mount options: {}", opts);
        opts
    }
    .split(',')
    .map(|s| s.to_owned())
    .collect::<Vec<String>>();

    let effective_read_only = if dsk.is_zfs {
        // we don't check effective ro flag for ZFS
        // (it's only useful for NTFS in hibernation anyway)
        dsk.specified_read_only()
    } else {
        is_read_only_set(effective_mount_options.iter().map(String::as_str))
    };

    if dsk.specified_read_only() != effective_read_only {
        println!("<anylinuxfs-mount:changed-to-ro>");
    }

    let export_path = match nfs_export_override {
        Some(path) => path,
        _ => mount_point,
    };
    let export_paths: Vec<String> = std::iter::once(export_path.clone())
        .chain(nfs_export_subdirs.iter().map(|s| {
            PathBuf::from_iter([&export_path, s])
                .to_string_lossy()
                .into()
        }))
        .collect();

    let export_mode = if effective_read_only { "ro" } else { "rw" };

    let squash_opts_storage;
    let effective_export_args_override = if ignore_permissions && export_args_override.is_none() {
        squash_opts_storage =
            format!("{export_mode},no_subtree_check,all_squash,anonuid=0,anongid=0,insecure");
        Some(squash_opts_storage.as_str())
    } else {
        export_args_override
    };

    dsk.build_nfs_exports(export_paths, export_mode, effective_export_args_override)?;

    match Command::new("/usr/local/bin/entrypoint.sh").spawn() {
        Ok(mut hnd) => {
            ctrl_server.wait_for_quit_cmd();
            println!("Exiting...");

            if let Err(e) = terminate_child(&mut hnd, "entrypoint.sh") {
                eprintln!("{:#}", e);
            }
        }
        Err(e) => {
            eprintln!("Failed to start entrypoint.sh: {:#}", e);
        }
    }

    Ok(())
}

/// Extract the optional label from `fstyp -l`, whose output is
/// `<filesystem type> <label>` when the filesystem provides one.
#[cfg(any(target_os = "freebsd", test))]
fn fstyp_label(output: &[u8]) -> Option<String> {
    String::from_utf8_lossy(output)
        .lines()
        .find_map(|line| line.split_once(' ').map(|(_, label)| label.to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_mount(args: &[&str]) -> MountArgs {
        let full: Vec<&str> = std::iter::once("vmproxy")
            .chain(std::iter::once("mount"))
            .chain(args.iter().copied())
            .collect();
        let cli = Cli::parse_from(full);
        match cli.command {
            SubCmd::Mount(mount_args) => mount_args,
            _ => panic!("expected mount subcommand"),
        }
    }

    #[test]
    fn test_is_read_only_set() {
        assert!(is_read_only_set(["ro"].into_iter()));
        assert!(is_read_only_set(["rw", "ro"].into_iter()));
        assert!(is_read_only_set(["noatime", "ro", "nosuid"].into_iter()));
        assert!(!is_read_only_set(["rw"].into_iter()));
        assert!(!is_read_only_set(["noatime"].into_iter()));
        assert!(!is_read_only_set(std::iter::empty()));
    }

    #[test]
    fn fstyp_label_parses_labeled_and_unlabeled_output() {
        assert_eq!(fstyp_label(b"ufs rootfs\n"), Some("rootfs".to_owned()));
        assert_eq!(fstyp_label(b"ufs\n"), None);
    }

    #[test]
    fn telnetd_binds_to_ipv4() {
        let command = telnetd_command("AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA");
        let args: Vec<_> = command
            .get_args()
            .map(|arg| arg.to_str().unwrap())
            .collect();
        assert!(args.windows(2).any(|args| args == ["-b", "0.0.0.0"]));
    }

    #[test]
    fn telnet_forwarding_uses_only_loopback_bind_addresses() {
        let bind_addrs = vec![
            "127.0.0.1".to_owned(),
            "127.0.0.2".to_owned(),
            "[::1%1]".to_owned(),
            "192.0.2.10".to_owned(),
            "2001:db8::10".to_owned(),
            "not-an-address".to_owned(),
            "127.0.0.1".to_owned(),
        ];

        assert_eq!(
            telnet_forward_locals(&bind_addrs),
            BTreeSet::from([
                "127.0.0.1:2323".to_owned(),
                "127.0.0.2:2323".to_owned(),
                "[::1%1]:2323".to_owned(),
            ])
        );
    }

    #[test]
    fn test_vm_disk_context_specified_read_only() {
        let cli = parse_mount(&["/dev/vda", "test"]);
        let dsk = VmDiskContext::new(&cli, None);
        assert!(!dsk.specified_read_only());

        let cli = parse_mount(&["/dev/vda", "test", "-o", "ro,noatime"]);
        let dsk = VmDiskContext::new(&cli, None);
        assert!(dsk.specified_read_only());
    }

    #[test]
    fn test_vm_disk_context_mapper_prefix_luks() {
        let cli = parse_mount(&["/dev/vda", "test", "-t", "crypto_LUKS"]);
        let dsk = VmDiskContext::new(&cli, None);
        assert_eq!(dsk.mapper_ident_prefix, "luks");
        assert_eq!(dsk.cryptsetup_op, "open");
    }

    #[test]
    fn test_vm_disk_context_mapper_prefix_bitlocker() {
        let cli = parse_mount(&["/dev/vda", "test", "-t", "BitLocker"]);
        let dsk = VmDiskContext::new(&cli, None);
        assert_eq!(dsk.mapper_ident_prefix, "btlk");
        assert_eq!(dsk.cryptsetup_op, "bitlkOpen");
    }

    #[test]
    fn test_vm_disk_context_mapper_prefix_default() {
        let cli = parse_mount(&["/dev/vda", "test", "-t", "ext4"]);
        let dsk = VmDiskContext::new(&cli, None);
        assert_eq!(dsk.mapper_ident_prefix, "luks");
        assert_eq!(dsk.cryptsetup_op, "open");
    }

    #[test]
    fn test_vm_disk_context_is_logical() {
        let cli = parse_mount(&["/dev/mapper/luks0", "test"]);
        let dsk = VmDiskContext::new(&cli, None);
        assert!(dsk.is_logical());

        let cli = parse_mount(&["/dev/vda", "test"]);
        let dsk = VmDiskContext::new(&cli, None);
        assert!(!dsk.is_logical());

        let cli = parse_mount(&["/dev/vda", "test"]);
        let mut dsk = VmDiskContext::new(&cli, None);
        dsk.is_raid = true;
        assert!(dsk.is_logical());
    }

    #[test]
    fn test_vm_disk_context_env_has_passphrase() {
        let cli = parse_mount(&["/dev/vda", "test"]);
        let dsk = VmDiskContext::new(&cli, None);
        // Without any ALFS_PASSPHRASE env vars set, env_pwds should be empty
        assert!(!dsk.env_has_passphrase());
    }

    #[test]
    fn test_disable_tty_echo_suppresses_echo_and_restores() {
        let mut master_fd: libc::c_int = -1;
        let mut slave_fd: libc::c_int = -1;
        assert_eq!(
            unsafe {
                libc::openpty(
                    &mut master_fd,
                    &mut slave_fd,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                )
            },
            0,
            "openpty failed"
        );

        let orig = VmDiskContext::disable_tty_echo(slave_fd).expect("should disable echo on tty");
        let mut cur = std::mem::MaybeUninit::<libc::termios>::uninit();
        assert_eq!(unsafe { libc::tcgetattr(slave_fd, cur.as_mut_ptr()) }, 0);
        let cur = unsafe { cur.assume_init() };
        assert_eq!(cur.c_lflag & (libc::ECHO | libc::ECHONL), 0);

        assert_eq!(
            unsafe { libc::tcsetattr(slave_fd, libc::TCSANOW, &orig) },
            0
        );
        let mut restored = std::mem::MaybeUninit::<libc::termios>::uninit();
        assert_eq!(
            unsafe { libc::tcgetattr(slave_fd, restored.as_mut_ptr()) },
            0
        );
        let restored = unsafe { restored.assume_init() };
        assert_eq!(restored.c_lflag, orig.c_lflag);

        unsafe {
            libc::close(master_fd);
            libc::close(slave_fd);
        }
    }
}
