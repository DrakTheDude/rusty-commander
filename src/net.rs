//! Network shares in Files: `cd \\supermicro\datathree` (or `smb://supermicro/datathree`, with
//! or without the `cd`). If the share is already mounted, Files just goes there. If not, it is
//! mounted the best way this machine offers, in the terminal (a password or sudo may be asked):
//!
//! 1. **WSL:** `mount -t drvfs '\\server\share'`. Windows does the SMB, with the Windows login
//!    that already opened the share in Explorer. Needs sudo, no SMB password.
//! 2. **GNOME desktop:** `gio mount smb://server/share` (GVfs). No sudo; asks for the password.
//!    Lands under `/run/user/<uid>/gvfs/`.
//! 3. **Anything else:** `mount -t cifs` (cifs-utils) with sudo, as you, asking for the password.
//!
//! The verdict checks the share is really mounted (a mount table entry, or the GVfs folder),
//! never the command's exit code, and only then does the panel open it.

use std::collections::{BTreeMap, HashMap};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use crate::caps::output_within;
use crate::provider::{sanitize, shell_quote};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Share {
    pub server: String,
    pub share: String,
    /// Folders inside the share, if the path went deeper.
    pub rest: Vec<String>,
}

impl Share {
    /// `\\server\share` as Windows writes it.
    pub fn unc(&self) -> String {
        format!(r"\\{}\{}", self.server, self.share)
    }

    pub fn smb_url(&self) -> String {
        format!("smb://{}/{}", self.server, self.share)
    }

    /// Where we mount it ourselves (drvfs, cifs): `/mnt/net/<server>/<share>`.
    pub fn mount_point(&self) -> PathBuf {
        Path::new("/mnt/net")
            .join(self.server.to_lowercase())
            .join(self.share.to_lowercase())
    }

    /// Where GVfs puts it.
    pub fn gvfs_path(&self, uid: u32) -> PathBuf {
        PathBuf::from(format!(
            "/run/user/{uid}/gvfs/smb-share:server={},share={}",
            self.server.to_lowercase(),
            self.share.to_lowercase()
        ))
    }

    /// The mounted root plus the folders asked for inside it.
    pub fn inside(&self, root: &Path) -> PathBuf {
        self.rest
            .iter()
            .fold(root.to_path_buf(), |p, part| p.join(part))
    }
}

/// `\\server\share\a\b`, `smb://server/share/a/b`. A server and a share are both required:
/// `\\server` alone names no folder. Anything else is not a network path (None).
pub fn parse(s: &str) -> Option<Share> {
    let s = s.trim();
    let body = if let Some(b) = s.strip_prefix(r"\\") {
        b.replace('\\', "/")
    } else {
        s.strip_prefix("smb://")?.to_string()
    };
    let mut parts = body
        .split('/')
        .filter(|p| !p.is_empty())
        .map(str::to_string);
    let server = parts.next()?;
    let share = parts.next()?;
    // A name with control characters or a `..` cannot be a share we should touch.
    let all_ok = |p: &String| p != ".." && !p.chars().any(char::is_control);
    let rest: Vec<String> = parts.collect();
    if !all_ok(&server) || !all_ok(&share) || !rest.iter().all(all_ok) {
        return None;
    }
    Some(Share {
        server,
        share,
        rest,
    })
}

/// /proc/mounts writes spaces and backslashes as octal (`\134` is `\`).
fn unescape(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\\' && i + 3 < b.len() {
            let d = &b[i + 1..i + 4];
            if d.iter().all(|c| (b'0'..=b'7').contains(c)) {
                out.push((d[0] - b'0') * 64 + (d[1] - b'0') * 8 + (d[2] - b'0'));
                i += 4;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Where `share` is mounted already, from the text of /proc/mounts: a cifs mount of
/// `//server/share`, or a WSL drvfs mount of `\\server\share`. Names compare ignoring case,
/// as SMB does.
pub fn find_in_mounts(share: &Share, mounts: &str) -> Option<PathBuf> {
    let want_unc = share.unc().to_lowercase();
    let want_cifs = format!("//{}/{}", share.server, share.share).to_lowercase();
    mounts.lines().find_map(|l| {
        let f: Vec<&str> = l.split_whitespace().collect();
        let (dev, point, opts) = (unescape(f.first()?), unescape(f.get(1)?), f.get(3)?);
        let dev = dev.trim_end_matches(['\\', '/']).to_lowercase();
        let drvfs_path = opts
            .split(';')
            .find_map(|o| o.strip_prefix("path="))
            .map(|p| unescape(p).trim_end_matches('\\').to_lowercase())
            // WSL writes a share as `path=UNC\server\share`.
            .map(|p| match p.strip_prefix(r"unc\") {
                Some(rest) => format!(r"\\{rest}"),
                None => p,
            });
        (dev == want_unc || dev == want_cifs || drvfs_path.as_deref() == Some(&want_unc))
            .then(|| PathBuf::from(point))
    })
}

/// Already mounted, by us or by anyone: the folder to open.
pub fn mounted(share: &Share, uid: u32) -> Option<PathBuf> {
    let mounts = std::fs::read_to_string("/proc/mounts").unwrap_or_default();
    if let Some(p) = find_in_mounts(share, &mounts) {
        return Some(p);
    }
    let g = share.gvfs_path(uid);
    g.is_dir().then_some(g)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Method {
    Drvfs,
    Gio,
    Cifs,
}

/// What this machine can mount SMB with, best first. `has` says whether a program or file
/// exists (injected, so tests do not depend on the machine).
pub fn method(wsl: bool, has: impl Fn(&str) -> bool, session_bus: bool) -> Option<Method> {
    if wsl {
        return Some(Method::Drvfs);
    }
    let gvfs_smb = has("/usr/libexec/gvfsd-smb") || has("/usr/lib/gvfs/gvfsd-smb");
    if has("gio") && session_bus && gvfs_smb {
        return Some(Method::Gio);
    }
    if has("mount.cifs") {
        return Some(Method::Cifs);
    }
    None
}

pub fn is_wsl() -> bool {
    Path::new("/proc/sys/fs/binfmt_misc/WSLInterop").exists()
        || std::fs::read_to_string("/proc/version")
            .is_ok_and(|v| v.to_lowercase().contains("microsoft"))
}

/// The command that mounts `share` with `m`, and the folder it will appear at.
pub fn mount_command(
    share: &Share,
    m: Method,
    uid: u32,
    gid: u32,
    user: &str,
) -> (String, PathBuf) {
    match m {
        Method::Gio => (
            format!("gio mount {}", shell_quote(&share.smb_url())),
            share.gvfs_path(uid),
        ),
        Method::Drvfs | Method::Cifs => {
            let at = share.mount_point();
            let at_q = shell_quote(&at.display().to_string());
            let mount = if m == Method::Drvfs {
                format!(
                    "mount -t drvfs {} {at_q} -o uid={uid},gid={gid}",
                    shell_quote(&share.unc())
                )
            } else {
                // mount.cifs asks for the password itself; files belong to you, not root,
                // and nosuid,nodev prevents remote servers from presenting SUID or device nodes.
                format!(
                    "mount -t cifs {} {at_q} -o username={},uid={uid},gid={gid},nosuid,nodev",
                    shell_quote(&format!("//{}/{}", share.server, share.share)),
                    shell_quote(user)
                )
            };
            let inner = format!("mkdir -p {at_q} && {mount}");
            (format!("sudo sh -c {}", shell_quote(&inner)), at)
        }
    }
}

/// Said when nothing can mount SMB here.
pub fn no_method(share: &Share) -> String {
    format!(
        "{} is not mounted, and nothing here can mount it: install cifs-utils \
         (sudo apt install cifs-utils), or gvfs-backends on a GNOME desktop",
        sanitize(&share.unc())
    )
}

/// A share mounted right now, however it got there.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Mounted {
    /// `\\server\share` for SMB, `server:/export` for NFS.
    pub label: String,
    pub point: PathBuf,
    /// "SMB", "SMB (WSL)", "SMB (GVfs)", "NFS".
    pub kind: &'static str,
}

impl Mounted {
    /// How to take it down: GVfs mounts belong to the user (no sudo); the rest are root's.
    pub fn unmount_command(&self) -> String {
        if self.kind == "SMB (GVfs)" {
            let s = parse(&self.label).map(|s| s.smb_url()).unwrap_or_default();
            format!("gio mount -u {}", shell_quote(&s))
        } else {
            format!(
                "sudo umount {}",
                shell_quote(&self.point.display().to_string())
            )
        }
    }
}

/// Every network share in the mount table, plus GVfs's SMB shares in `gvfs` (a folder).
pub fn list_mounted(mounts: &str, gvfs: Option<&Path>) -> Vec<Mounted> {
    let mut out: Vec<Mounted> = mounts
        .lines()
        .filter_map(|l| {
            let f: Vec<&str> = l.split_whitespace().collect();
            let (dev, point, fstype, opts) = (
                unescape(f.first()?),
                unescape(f.get(1)?),
                *f.get(2)?,
                *f.get(3)?,
            );
            let (label, kind) = match fstype {
                "cifs" | "smb3" => {
                    let body = dev.trim_start_matches('/').replace('/', r"\");
                    (format!(r"\\{body}"), "SMB")
                }
                "nfs" | "nfs4" => (dev.clone(), "NFS"),
                "9p" => {
                    let path = opts.split(';').find_map(|o| o.strip_prefix("path="))?;
                    let rest = unescape(path);
                    let rest = rest.strip_prefix(r"UNC\")?;
                    (format!(r"\\{}", rest.trim_end_matches('\\')), "SMB (WSL)")
                }
                _ => return None,
            };
            Some(Mounted {
                label: sanitize(&label),
                point: PathBuf::from(point),
                kind,
            })
        })
        .collect();
    if let Some(dir) = gvfs
        && let Ok(rd) = std::fs::read_dir(dir)
    {
        for e in rd.flatten() {
            let n = e.file_name().to_string_lossy().into_owned();
            let Some(spec) = n.strip_prefix("smb-share:") else {
                continue;
            };
            let get = |k: &str| {
                spec.split(',')
                    .find_map(|kv| kv.strip_prefix(k).and_then(|v| v.strip_prefix('=')))
            };
            if let (Some(server), Some(share)) = (get("server"), get("share")) {
                out.push(Mounted {
                    label: sanitize(&format!(r"\\{server}\{share}")),
                    point: e.path(),
                    kind: "SMB (GVfs)",
                });
            }
        }
    }
    out
}

/// Where shares opened before are remembered: `$XDG_STATE_HOME/rusty-commander/shares`.
pub fn recent_path() -> PathBuf {
    crate::history::default_path().with_file_name("shares")
}

/// Shares opened before, most recent last.
pub fn recent(file: &Path) -> Vec<String> {
    std::fs::read_to_string(file)
        .map(|t| {
            t.lines()
                .filter(|l| parse(l).is_some())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

/// Remember a share that was opened (moved to the end if known; at most 20 kept).
pub fn remember(file: &Path, unc: &str) {
    let mut list: Vec<String> = recent(file)
        .into_iter()
        .filter(|l| !l.eq_ignore_ascii_case(unc))
        .collect();
    list.push(unc.to_string());
    let skip = list.len().saturating_sub(20);
    save(file, &list[skip..]);
}

pub fn forget(file: &Path, unc: &str) {
    let list: Vec<String> = recent(file)
        .into_iter()
        .filter(|l| !l.eq_ignore_ascii_case(unc))
        .collect();
    save(file, &list);
}

fn save(file: &Path, list: &[String]) {
    if let Some(dir) = file.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let _ = std::fs::write(
        file,
        list.iter().map(|l| format!("{l}\n")).collect::<String>(),
    );
}

// ---- Live interfaces, routes, DNS, listening sockets, and probes ---------- //

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NetCounters {
    pub rx_bytes: u64,
    pub tx_bytes: u64,
    pub rx_errs: u64,
    pub tx_errs: u64,
}

#[derive(Clone, Debug)]
pub struct InterfaceInfo {
    pub name: String,
    pub state: String,
    pub ipv4: Vec<String>,
    pub ipv6: Vec<String>,
    pub mac: Option<String>,
    pub mtu: Option<u32>,
    pub speed_mbps: Option<i64>,
    pub counters: NetCounters,
    pub gateway: Option<String>,
}

impl InterfaceInfo {
    /// True for noisy virtual or unused down links hidden by default unless `F4 All` is on.
    pub fn is_virtual_noise(&self) -> bool {
        let n = self.name.as_str();
        n.starts_with("veth")
            || n.starts_with("br-")
            || n.starts_with("virbr")
            || n == "loopback0"
            || (n == "lo" && self.state != "up")
            || (self.state == "down" && self.ipv4.is_empty() && self.ipv6.is_empty())
    }

    pub fn primary_addr(&self) -> String {
        if let Some(v4) = self.ipv4.first() {
            v4.clone()
        } else if let Some(v6) = self.ipv6.first() {
            v6.clone()
        } else {
            self.state.clone()
        }
    }
}

/// Parse `/proc/net/dev` into per-interface byte & error counters.
pub fn parse_net_dev_full(text: &str) -> HashMap<String, NetCounters> {
    let mut out = HashMap::new();
    for line in text.lines() {
        let Some((name, rest)) = line.split_once(':') else {
            continue;
        };
        let v: Vec<u64> = rest
            .split_whitespace()
            .map(|x| x.parse().unwrap_or(0))
            .collect();
        if v.len() >= 11 {
            out.insert(
                name.trim().to_string(),
                NetCounters {
                    rx_bytes: v[0],
                    rx_errs: v[2],
                    tx_bytes: v[8],
                    tx_errs: v[10],
                },
            );
        }
    }
    out
}

/// Parse `/proc/net/route` for default IPv4 gateways (`Destination == 00000000`, `Flags & 2 != 0`).
pub fn parse_default_gateways(text: &str) -> HashMap<String, String> {
    let mut out = HashMap::new();
    for line in text.lines().skip(1) {
        let f: Vec<&str> = line.split_whitespace().collect();
        if f.len() < 4 {
            continue;
        }
        let iface = f[0];
        let dest = f[1];
        let gw_hex = f[2];
        let flags = u32::from_str_radix(f[3], 16).unwrap_or(0);
        if dest == "00000000"
            && (flags & 0x2) != 0
            && let Ok(raw) = u32::from_str_radix(gw_hex, 16)
        {
            let ip = Ipv4Addr::from(raw.to_le_bytes());
            out.entry(iface.to_string())
                .or_insert_with(|| ip.to_string());
        }
    }
    out
}

/// Parse `/etc/resolv.conf` for `nameserver` entries.
pub fn parse_dns_servers(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('#') || trimmed.starts_with(';') {
            continue;
        }
        let mut parts = trimmed.split_whitespace();
        if parts.next() == Some("nameserver")
            && let Some(addr) = parts.next()
        {
            let clean = sanitize(addr);
            if !out.contains(&clean) {
                out.push(clean);
            }
        }
    }
    out
}

/// Read IPv4 and IPv6 addresses (with CIDR prefix) per interface via `libc::getifaddrs`.
fn read_ifaddrs() -> HashMap<String, (Vec<String>, Vec<String>)> {
    let mut map: HashMap<String, (Vec<String>, Vec<String>)> = HashMap::new();
    let mut head: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: `getifaddrs` initializes `head` on success; we always free it before returning.
    if unsafe { libc::getifaddrs(&mut head) } != 0 || head.is_null() {
        return map;
    }
    let mut cur = head;
    while !cur.is_null() {
        // SAFETY: `cur` is a valid non-null node from `getifaddrs`.
        let ifa = unsafe { &*cur };
        if !ifa.ifa_name.is_null() && !ifa.ifa_addr.is_null() {
            // SAFETY: `ifa_name` is a NUL-terminated C string owned by `getifaddrs`.
            let name = unsafe { std::ffi::CStr::from_ptr(ifa.ifa_name) }
                .to_string_lossy()
                .into_owned();
            // SAFETY: `ifa_addr` is valid for at least `sa_family`.
            let family = unsafe { (*ifa.ifa_addr).sa_family } as i32;
            let entry = map.entry(name).or_default();
            if family == libc::AF_INET {
                // SAFETY: `AF_INET` guarantees `sockaddr_in`.
                let sin = unsafe { &*(ifa.ifa_addr as *const libc::sockaddr_in) };
                let ip = Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr));
                let prefix = if !ifa.ifa_netmask.is_null() {
                    let mask = unsafe { &*(ifa.ifa_netmask as *const libc::sockaddr_in) };
                    Some(u32::from_be(mask.sin_addr.s_addr).count_ones())
                } else {
                    None
                };
                let label = match prefix {
                    Some(p) => format!("{ip}/{p}"),
                    None => ip.to_string(),
                };
                if !entry.0.contains(&label) {
                    entry.0.push(label);
                }
            } else if family == libc::AF_INET6 {
                // SAFETY: `AF_INET6` guarantees `sockaddr_in6`.
                let sin6 = unsafe { &*(ifa.ifa_addr as *const libc::sockaddr_in6) };
                let ip = Ipv6Addr::from(sin6.sin6_addr.s6_addr);
                let prefix = if !ifa.ifa_netmask.is_null() {
                    let mask = unsafe { &*(ifa.ifa_netmask as *const libc::sockaddr_in6) };
                    Some(
                        mask.sin6_addr
                            .s6_addr
                            .iter()
                            .map(|b| b.count_ones())
                            .sum::<u32>(),
                    )
                } else {
                    None
                };
                let label = match prefix {
                    Some(p) => format!("{ip}/{p}"),
                    None => ip.to_string(),
                };
                if !entry.1.contains(&label) {
                    entry.1.push(label);
                }
            }
        }
        cur = ifa.ifa_next;
    }
    // SAFETY: `head` was allocated by `getifaddrs`.
    unsafe { libc::freeifaddrs(head) };
    map
}

/// Snapshot all Linux network interfaces from `/sys/class/net`, `/proc/net/dev`, `getifaddrs`,
/// and `/proc/net/route`.
pub fn read_interfaces() -> Vec<InterfaceInfo> {
    let dev_text = std::fs::read_to_string("/proc/net/dev").unwrap_or_default();
    let counters = parse_net_dev_full(&dev_text);
    let route_text = std::fs::read_to_string("/proc/net/route").unwrap_or_default();
    let gateways = parse_default_gateways(&route_text);
    let mut addrs = read_ifaddrs();

    let mut names: Vec<String> = std::fs::read_dir("/sys/class/net")
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    if names.is_empty() {
        names = counters.keys().cloned().collect();
    }
    names.sort_by(|a, b| {
        // Put interfaces with a default gateway first, then real links, then loopback/virtual.
        let rank = |n: &str| -> u8 {
            if gateways.contains_key(n) {
                0
            } else if n == "lo" {
                2
            } else if n.starts_with("veth") || n.starts_with("br-") {
                3
            } else {
                1
            }
        };
        rank(a).cmp(&rank(b)).then_with(|| a.cmp(b))
    });

    names
        .into_iter()
        .map(|name| {
            let sys = Path::new("/sys/class/net").join(&name);
            let read_trim = |f: &str| {
                std::fs::read_to_string(sys.join(f))
                    .ok()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
            };
            let state = read_trim("operstate").unwrap_or_else(|| "unknown".into());
            let mac = read_trim("address").filter(|m| m != "00:00:00:00:00:00");
            let mtu = read_trim("mtu").and_then(|s| s.parse::<u32>().ok());
            let speed_mbps = read_trim("speed")
                .and_then(|s| s.parse::<i64>().ok())
                .filter(|&v| v > 0);
            let (ipv4, ipv6) = addrs.remove(&name).unwrap_or_default();
            let c = counters.get(&name).cloned().unwrap_or(NetCounters {
                rx_bytes: 0,
                tx_bytes: 0,
                rx_errs: 0,
                tx_errs: 0,
            });
            let gateway = gateways.get(&name).cloned();
            InterfaceInfo {
                name,
                state,
                ipv4,
                ipv6,
                mac,
                mtu,
                speed_mbps,
                counters: c,
                gateway,
            }
        })
        .collect()
}

pub fn read_dns_servers() -> Vec<String> {
    let text = std::fs::read_to_string("/etc/resolv.conf").unwrap_or_default();
    parse_dns_servers(&text)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ListeningPort {
    pub proto: &'static str,
    pub bind: String,
    pub port: u16,
    pub inode: u64,
    pub pid: Option<u32>,
    pub process: Option<String>,
    pub established: usize,
    pub peers: Vec<String>,
}

fn parse_proc_addr(hex: &str, ipv6: bool) -> Option<(IpAddr, u16)> {
    let (ip_hex, port_hex) = hex.split_once(':')?;
    let port = u16::from_str_radix(port_hex, 16).ok()?;
    let ip = if ipv6 {
        if ip_hex.len() != 32 {
            return None;
        }
        let mut bytes = [0u8; 16];
        // /proc/net/tcp6 writes 4 little-endian 32-bit words.
        for word in 0..4 {
            let chunk = &ip_hex[word * 8..(word + 1) * 8];
            let w = u32::from_str_radix(chunk, 16).ok()?;
            bytes[word * 4..(word + 1) * 4].copy_from_slice(&w.to_le_bytes());
        }
        IpAddr::V6(Ipv6Addr::from(bytes))
    } else {
        if ip_hex.len() != 8 {
            return None;
        }
        let raw = u32::from_str_radix(ip_hex, 16).ok()?;
        IpAddr::V4(Ipv4Addr::from(raw.to_le_bytes()))
    };
    Some((ip, port))
}

/// Parse `/proc/net/{tcp,tcp6,udp,udp6}` returning `(listeners, established_peers_by_local_port)`.
pub fn parse_proc_net_sockets(
    text: &str,
    proto: &'static str,
    ipv6: bool,
) -> (Vec<ListeningPort>, HashMap<u16, Vec<String>>) {
    let is_tcp = proto.starts_with("tcp");
    let mut listeners = Vec::new();
    let mut est_peers: HashMap<u16, Vec<String>> = HashMap::new();

    for line in text.lines().skip(1) {
        let f: Vec<&str> = line.split_whitespace().collect();
        if f.len() < 10 {
            continue;
        }
        let Some((local_ip, local_port)) = parse_proc_addr(f[1], ipv6) else {
            continue;
        };
        let state = f[3];
        let inode = f[9].parse::<u64>().unwrap_or(0);

        if is_tcp {
            if state == "0A" {
                listeners.push(ListeningPort {
                    proto,
                    bind: local_ip.to_string(),
                    port: local_port,
                    inode,
                    pid: None,
                    process: None,
                    established: 0,
                    peers: Vec::new(),
                });
            } else if state == "01"
                && let Some((rem_ip, rem_port)) = parse_proc_addr(f[2], ipv6)
            {
                let peers = est_peers.entry(local_port).or_default();
                if peers.len() < 12 {
                    peers.push(format!("{rem_ip}:{rem_port}"));
                }
            }
        } else if local_port > 0 && state == "07" {
            // UDP bound listening socket (`07` = TCP_CLOSE, the state Linux uses for unconnected UDP).
            listeners.push(ListeningPort {
                proto,
                bind: local_ip.to_string(),
                port: local_port,
                inode,
                pid: None,
                process: None,
                established: 0,
                peers: Vec::new(),
            });
        }
    }

    (listeners, est_peers)
}

/// Best-effort map of socket inode -> `(pid, comm)` by scanning readable `/proc/<pid>/fd` entries.
fn map_socket_inodes() -> HashMap<u64, (u32, String)> {
    let mut map = HashMap::new();
    let Ok(proc_rd) = std::fs::read_dir("/proc") else {
        return map;
    };
    for entry in proc_rd.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|s| s.parse::<u32>().ok())
        else {
            continue;
        };
        let fd_dir = entry.path().join("fd");
        let Ok(fds) = std::fs::read_dir(fd_dir) else {
            continue;
        };
        let mut comm: Option<String> = None;
        for fd in fds.flatten() {
            let Ok(link) = std::fs::read_link(fd.path()) else {
                continue;
            };
            let s = link.to_string_lossy();
            if let Some(rest) = s.strip_prefix("socket:[").and_then(|r| r.strip_suffix(']'))
                && let Ok(inode) = rest.parse::<u64>()
            {
                let name = comm.get_or_insert_with(|| {
                    std::fs::read_to_string(entry.path().join("comm"))
                        .map(|c| sanitize(c.trim()))
                        .unwrap_or_else(|_| format!("pid {pid}"))
                });
                map.entry(inode).or_insert_with(|| (pid, name.clone()));
            }
        }
    }
    map
}

/// Read all listening TCP/UDP sockets across IPv4 & IPv6 with owning process names where readable.
pub fn read_listening_ports() -> Vec<ListeningPort> {
    let mut all: BTreeMap<(u16, &'static str, String), ListeningPort> = BTreeMap::new();
    let mut peers_by_port: HashMap<u16, Vec<String>> = HashMap::new();

    for (path, proto, ipv6) in [
        ("/proc/net/tcp", "tcp", false),
        ("/proc/net/tcp6", "tcp6", true),
        ("/proc/net/udp", "udp", false),
        ("/proc/net/udp6", "udp6", true),
    ] {
        let Ok(text) = std::fs::read_to_string(path) else {
            continue;
        };
        let (listeners, peers) = parse_proc_net_sockets(&text, proto, ipv6);
        for (port, ps) in peers {
            peers_by_port.entry(port).or_default().extend(ps);
        }
        for l in listeners {
            all.entry((l.port, l.proto, l.bind.clone())).or_insert(l);
        }
    }

    let inodes = map_socket_inodes();
    all.into_values()
        .map(|mut l| {
            if let Some((pid, proc_name)) = inodes.get(&l.inode) {
                l.pid = Some(*pid);
                l.process = Some(proc_name.clone());
            }
            if l.proto.starts_with("tcp")
                && let Some(ps) = peers_by_port.get(&l.port)
            {
                l.established = ps.len();
                l.peers = ps.clone();
            }
            l
        })
        .collect()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SshHost {
    pub alias: String,
    pub hostname: Option<String>,
    pub user: Option<String>,
    pub port: u16,
    pub identity_file: Option<String>,
    pub proxy_jump: Option<String>,
}

impl SshHost {
    /// Concrete host/IP to probe or ping (`HostName` if configured, otherwise the `Host` alias).
    pub fn target_host(&self) -> &str {
        self.hostname.as_deref().unwrap_or(self.alias.as_str())
    }

    /// Compact `user@host:port` display label for the Network panel column.
    pub fn endpoint_label(&self) -> String {
        let host = sanitize(self.target_host());
        let with_user = match &self.user {
            Some(u) if !u.is_empty() => format!("{}@{host}", sanitize(u)),
            _ => host,
        };
        if self.port != 22 {
            format!("{with_user}:{}", self.port)
        } else {
            with_user
        }
    }
}

/// Parse OpenSSH `~/.ssh/config` text into concrete (non-wildcard) `Host` entries.
pub fn parse_ssh_config(text: &str) -> Vec<SshHost> {
    let mut hosts: Vec<SshHost> = Vec::new();
    let mut active_indices: Vec<usize> = Vec::new();
    let mut in_match = false;

    for raw in text.lines() {
        let line = raw.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        // OpenSSH accepts both `Key Value` and `Key=Value` (with optional whitespace).
        let (key_raw, val_raw) = if let Some((k, v)) = line.split_once([' ', '\t', '=']) {
            (k.trim(), v.trim().trim_start_matches('=').trim())
        } else {
            continue;
        };
        if val_raw.is_empty() {
            continue;
        }
        let key = key_raw.to_ascii_lowercase();
        let unquote = |s: &str| s.trim_matches('"').trim_matches('\'').to_string();

        if key == "match" {
            in_match = true;
            active_indices.clear();
            continue;
        }
        if key == "host" {
            in_match = false;
            active_indices.clear();
            for pat in val_raw.split_whitespace() {
                let alias = unquote(pat);
                if alias.is_empty()
                    || alias.starts_with('-')
                    || alias.starts_with('!')
                    || alias.contains('*')
                    || alias.contains('?')
                {
                    continue;
                }
                if let Some(pos) = hosts.iter().position(|h| h.alias == alias) {
                    active_indices.push(pos);
                } else {
                    hosts.push(SshHost {
                        alias: sanitize(&alias),
                        hostname: None,
                        user: None,
                        port: 22,
                        identity_file: None,
                        proxy_jump: None,
                    });
                    active_indices.push(hosts.len() - 1);
                }
            }
            continue;
        }
        if in_match || active_indices.is_empty() {
            continue;
        }
        let val = unquote(val_raw);
        for &idx in &active_indices {
            let h = &mut hosts[idx];
            match key.as_str() {
                "hostname" if h.hostname.is_none() => h.hostname = Some(sanitize(&val)),
                "user" if h.user.is_none() => h.user = Some(sanitize(&val)),
                "port" if h.port == 22 => {
                    if let Ok(p) = val.parse::<u16>()
                        && p > 0
                    {
                        h.port = p;
                    }
                }
                "identityfile" if h.identity_file.is_none() => {
                    h.identity_file = Some(sanitize(&val))
                }
                "proxyjump" if h.proxy_jump.is_none() => h.proxy_jump = Some(sanitize(&val)),
                _ => {}
            }
        }
    }
    hosts
}

/// Read concrete SSH host aliases from `~/.ssh/config` (skipped in unit tests unless called via `parse_ssh_config`).
pub fn read_ssh_hosts() -> Vec<SshHost> {
    if cfg!(test) {
        return Vec::new();
    }
    let Some(home) = std::env::var_os("HOME").map(PathBuf::from) else {
        return Vec::new();
    };
    let path = home.join(".ssh").join("config");
    std::fs::read_to_string(path)
        .map(|t| parse_ssh_config(&t))
        .unwrap_or_default()
}

/// Pure-Rust TCP connect probe returning round-trip milliseconds if the port accepts connections.
pub fn probe_tcp(host: &str, port: u16, timeout: Duration) -> Result<u64, String> {
    let addrs: Vec<SocketAddr> = (host, port)
        .to_socket_addrs()
        .map_err(|e| format!("DNS lookup failed: {e}"))?
        .collect();
    let addr = *addrs
        .first()
        .ok_or_else(|| "no address resolved".to_string())?;
    let start = Instant::now();
    TcpStream::connect_timeout(&addr, timeout).map_err(|e| format!("{e}"))?;
    Ok(start.elapsed().as_millis() as u64)
}

/// Run a short 3-packet ICMP ping (bounded to 5 s) and return a concise summary.
pub fn ping_host(host: &str) -> Result<String, String> {
    let clean = host.trim();
    if clean.is_empty() || clean.starts_with('-') || clean.chars().any(char::is_control) {
        return Err("invalid host name".into());
    }
    let out = output_within(
        Command::new("ping").args(["-c", "3", "-W", "2", "-n", clean]),
        Duration::from_secs(7),
    )
    .map_err(|e| format!("ping failed: {e}"))?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    let loss = stdout
        .lines()
        .find(|l| l.contains("packet loss"))
        .map(|l| sanitize(l.trim()));
    let rtt = stdout
        .lines()
        .find(|l| l.contains("min/avg/max"))
        .map(|l| sanitize(l.trim()));
    if out.status.success() {
        match (rtt, loss) {
            (Some(r), Some(l)) => Ok(format!("{r} ({l})")),
            (Some(r), None) => Ok(r),
            (None, Some(l)) => Ok(l),
            (None, None) => Ok("host reachable".into()),
        }
    } else {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        if !stderr.is_empty() {
            Err(sanitize(&stderr))
        } else if let Some(l) = loss {
            Err(l)
        } else {
            Err(format!("{clean} did not reply"))
        }
    }
}

/// Best-effort share server browse via `smbclient -N -L //<server>` (5 s timeout).
pub fn browse_smb_server(server: &str) -> Result<Vec<String>, String> {
    let clean = server.trim();
    if clean.is_empty() || clean.starts_with('-') || clean.chars().any(char::is_control) {
        return Err("invalid server name".into());
    }
    let out = output_within(
        Command::new("smbclient").args(["-N", "-L", &format!("//{clean}")]),
        Duration::from_secs(5),
    )
    .map_err(|_| "smbclient not installed".to_string())?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    let mut shares = Vec::new();
    for line in stdout.lines() {
        let trimmed = line.trim();
        let parts: Vec<&str> = trimmed.split_whitespace().collect();
        if parts.len() >= 2 && matches!(parts[1], "Disk" | "IPC" | "Printer") {
            shares.push(format!("{} ({})", sanitize(parts[0]), parts[1]));
        }
    }
    if shares.is_empty() && !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(if err.is_empty() {
            "anonymous browse refused (credentials required)".into()
        } else {
            sanitize(&err)
        });
    }
    Ok(shares)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unc_and_smb_urls_parse_the_same() {
        let a = parse(r"\\supermicro\datathree\photos\2024").unwrap();
        let b = parse("smb://supermicro/datathree/photos/2024").unwrap();
        assert_eq!(a, b);
        assert_eq!(a.unc(), r"\\supermicro\datathree");
        assert_eq!(a.rest, ["photos", "2024"]);
        assert!(
            parse(r"\\supermicro").is_none(),
            "a server alone is not a folder"
        );
        assert!(parse("/home/drax").is_none());
        assert!(parse("//usr/lib").is_none(), "a POSIX path, not a share");
        assert!(parse(r"\\srv\share\..\..\etc").is_none());
    }

    #[test]
    fn existing_mounts_are_found_whichever_way_they_were_made() {
        let s = parse(r"\\SuperMicro\DataThree").unwrap();
        let wsl = r"\134\134supermicro\134datathree /mnt/net/supermicro/datathree 9p rw,aname=drvfs;path=\134\134supermicro\134datathree;uid=1000 0 0";
        assert_eq!(
            find_in_mounts(&s, wsl),
            Some("/mnt/net/supermicro/datathree".into())
        );
        // Exactly as WSL wrote it on the real machine.
        let real = r"\134\134supermicro\134datathree /mnt/net/supermicro/datathree 9p rw,relatime,aname=drvfs;path=UNC\supermicro\datathree;uid=1000;gid=1000 0 0";
        assert_eq!(
            find_in_mounts(&s, real),
            Some("/mnt/net/supermicro/datathree".into())
        );
        let only_opts =
            r"drvfs /mnt/x 9p rw,aname=drvfs;path=UNC\supermicro\datathree;uid=1000 0 0";
        assert_eq!(
            find_in_mounts(&s, only_opts),
            Some("/mnt/x".into()),
            "the UNC form"
        );
        let cifs = "//supermicro/datathree /media/nas cifs rw,vers=3.1.1 0 0";
        assert_eq!(find_in_mounts(&s, cifs), Some("/media/nas".into()));
        let other = "C:\\134 /mnt/c 9p rw,aname=drvfs;path=C:\\;uid=1000 0 0";
        assert_eq!(find_in_mounts(&s, other), None);
    }

    #[test]
    fn every_kind_of_network_mount_is_listed() {
        let mounts = r"//nas/media /media/nas cifs rw 0 0
srv:/export /mnt/nfs nfs4 rw 0 0
\134\134supermicro\134datathree /mnt/net/supermicro/datathree 9p rw,aname=drvfs;path=UNC\supermicro\datathree;uid=1000 0 0
C:\134 /mnt/c 9p rw,aname=drvfs;path=C:\;uid=1000 0 0
/dev/sda1 / ext4 rw 0 0";
        let g = tempfile::tempdir().unwrap();
        std::fs::create_dir(g.path().join("smb-share:server=box,share=docs")).unwrap();
        let m = list_mounted(mounts, Some(g.path()));
        let labels: Vec<(&str, &str)> = m.iter().map(|x| (x.label.as_str(), x.kind)).collect();
        assert_eq!(
            labels,
            [
                (r"\\nas\media", "SMB"),
                ("srv:/export", "NFS"),
                (r"\\supermicro\datathree", "SMB (WSL)"),
                (r"\\box\docs", "SMB (GVfs)"),
            ],
            "C: is a local drive, / a disk: neither is listed"
        );
        assert_eq!(m[0].unmount_command(), "sudo umount '/media/nas'");
        assert_eq!(m[3].unmount_command(), "gio mount -u 'smb://box/docs'");
    }

    #[test]
    fn recent_shares_are_kept_once_newest_last() {
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("state/shares");
        remember(&f, r"\\a\one");
        remember(&f, r"\\b\two");
        remember(&f, r"\\A\ONE");
        assert_eq!(
            recent(&f),
            [r"\\b\two", r"\\A\ONE"],
            "case-insensitive, moved to the end"
        );
        forget(&f, r"\\b\two");
        assert_eq!(recent(&f), [r"\\A\ONE"]);
    }

    #[test]
    fn the_best_method_wins() {
        let none = |_: &str| false;
        let all = |_: &str| true;
        assert_eq!(method(true, none, false), Some(Method::Drvfs));
        assert_eq!(method(false, all, true), Some(Method::Gio));
        assert_eq!(
            method(false, all, false),
            Some(Method::Cifs),
            "no desktop session"
        );
        assert_eq!(
            method(false, |p| p == "mount.cifs", true),
            Some(Method::Cifs)
        );
        assert_eq!(method(false, none, true), None);
    }

    #[test]
    fn mount_commands_quote_what_they_are_given() {
        let s = parse(r"\\srv\it's").unwrap();
        let (cmd, at) = mount_command(&s, Method::Drvfs, 1000, 1000, "drax");
        assert_eq!(at, PathBuf::from("/mnt/net/srv/it's"));
        assert!(cmd.starts_with("sudo sh -c '"), "{cmd}");
        // Run it through sh -n (parse only): the quote in the share name must not break out.
        let ok = std::process::Command::new("sh")
            .args(["-n", "-c", &cmd])
            .status()
            .unwrap()
            .success();
        assert!(ok, "{cmd}");
        let (g, at) = mount_command(&s, Method::Gio, 1000, 1000, "drax");
        assert_eq!(g, "gio mount 'smb://srv/it'\\''s'");
        assert!(at.starts_with("/run/user/1000/gvfs/"));
    }

    #[test]
    fn parses_routes_dns_and_listening_sockets() {
        let routes = "Iface\tDestination\tGateway\tFlags\tRefCnt\tUse\tMetric\tMask\tMTU\tWindow\tIRTT\n\
                      eth0\t00000000\t01001AAC\t0003\t0\t0\t0\t00000000\t0\t0\t0\n\
                      eth0\t00001AAC\t00000000\t0001\t0\t0\t0\t00F0FFFF\t0\t0\t0\n";
        let gws = parse_default_gateways(routes);
        assert_eq!(gws.get("eth0").map(String::as_str), Some("172.26.0.1"));

        let resolv = "# generated\nnameserver 1.1.1.1\nnameserver 8.8.8.8\nnameserver 1.1.1.1\n";
        assert_eq!(parse_dns_servers(resolv), vec!["1.1.1.1", "8.8.8.8"]);

        // 0100007F:244C -> 127.0.0.1:9292 listening (0A); established peer on same port (01).
        let tcp = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n\
                   0: 0100007F:244C 00000000:0000 0A 00000000:00000000 00:00000000 00000000 1000 0 12345\n\
                   1: 0100007F:244C 0100007F:C350 01 00000000:00000000 00:00000000 00000000 1000 0 12346\n";
        let (listeners, peers) = parse_proc_net_sockets(tcp, "tcp", false);
        assert_eq!(listeners.len(), 1);
        assert_eq!(listeners[0].bind, "127.0.0.1");
        assert_eq!(listeners[0].port, 9292);
        assert_eq!(listeners[0].inode, 12345);
        assert_eq!(peers.get(&9292).map(Vec::len), Some(1));
    }

    #[test]
    fn parses_ssh_config_skipping_wildcards_and_preserving_options() {
        let cfg = "\
# Global defaults
Host *
    ServerAliveInterval 60

Host kairos-2u # 2U homelab node
    HostName 10.0.0.42
    User drax
    Port 2222
    IdentityFile ~/.ssh/id_ed25519

Host pve
    HostName=10.0.0.10
    User=root
    ProxyJump bastion

Match host *.internal
    User ops
";
        let hosts = parse_ssh_config(cfg);
        assert_eq!(hosts.len(), 2);
        assert_eq!(hosts[0].alias, "kairos-2u");
        assert_eq!(hosts[0].target_host(), "10.0.0.42");
        assert_eq!(hosts[0].user.as_deref(), Some("drax"));
        assert_eq!(hosts[0].port, 2222);
        assert_eq!(hosts[0].endpoint_label(), "drax@10.0.0.42:2222");
        assert_eq!(hosts[0].identity_file.as_deref(), Some("~/.ssh/id_ed25519"));

        assert_eq!(hosts[1].alias, "pve");
        assert_eq!(hosts[1].target_host(), "10.0.0.10");
        assert_eq!(hosts[1].user.as_deref(), Some("root"));
        assert_eq!(hosts[1].port, 22);
        assert_eq!(hosts[1].proxy_jump.as_deref(), Some("bastion"));
        assert_eq!(hosts[1].endpoint_label(), "root@10.0.0.10");
    }
}
