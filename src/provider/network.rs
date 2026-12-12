//! Network: live interfaces (IPs, live RX/TX rates & 2-minute Detail graphs), listening
//! TCP/UDP ports (with owning processes & active peers), and SMB/NFS shares (mounted & recent).
//!
//! Keys:
//! - `Enter` on a share mounts/opens it in Files; on an interface or port opens Info.
//! - `F4` toggles active vs all interfaces (including virtual Docker `veth*`/`br-*` links).
//! - `F5` Mount: prompts for `\\server\share` or `smb://server/share` and mounts/opens it.
//! - `F6` Probe: checks SMB/NFS server reachability & shares, interface routing/DNS, or port peers.
//! - `F7` Ping: runs a non-blocking 3-packet ICMP ping job against the selected server/gateway.
//! - `F8` Unmount (destructive, verified by absence) or Forget (recent share).

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use ratatui::layout::Constraint;

use super::{
    ActionCtx, ActionDef, Column, Graph, Item, ItemKind, Nav, Outcome, Provider, Source,
    TerminalRun, Verify, sanitize, shell_quote,
};
use crate::jobs::{JobEnd, JobSpec, human_bytes};
use crate::net::{self, InterfaceInfo, ListeningPort, Mounted, SshHost};

const HISTORY_CAP: usize = 120;

enum Row {
    Header,
    Interface(InterfaceInfo),
    Port(ListeningPort),
    Mounted(Mounted),
    /// `\\server\share`, opened before, not mounted now.
    Recent(String),
    SshHost(SshHost),
}

struct IfaceSample {
    rx_bytes: u64,
    tx_bytes: u64,
    at: Instant,
    rx_rate: Option<f64>,
    tx_rate: Option<f64>,
    rx_hist: VecDeque<f64>,
    tx_hist: VecDeque<f64>,
}

pub struct NetworkProvider {
    rows: Vec<Row>,
    items: Vec<Item>,
    /// The recent-shares file; None in tests that must not touch ~/.local/state.
    recent_file: Option<PathBuf>,
    show_all_ifaces: bool,
    iface_samples: HashMap<String, IfaceSample>,
    /// Cached `statvfs` capacity per mount point from `refresh()` so `details()` never blocks drawing.
    mount_spaces: HashMap<PathBuf, (u64, u64)>,
    dns_servers: Vec<String>,
}

fn gvfs_dir() -> PathBuf {
    // SAFETY: getuid has no preconditions and cannot fail.
    PathBuf::from(format!("/run/user/{}/gvfs", unsafe { libc::getuid() }))
}

fn read_mounted() -> Vec<Mounted> {
    let mounts = std::fs::read_to_string("/proc/mounts").unwrap_or_default();
    net::list_mounted(&mounts, Some(&gvfs_dir()))
}

fn fmt_rate(bps: f64) -> String {
    if bps < 1024.0 {
        format!("{bps:.0} B/s")
    } else if bps < 1024.0 * 1024.0 {
        format!("{:.1} KB/s", bps / 1024.0)
    } else if bps < 1024.0 * 1024.0 * 1024.0 {
        format!("{:.1} MB/s", bps / (1024.0 * 1024.0))
    } else {
        format!("{:.2} GB/s", bps / (1024.0 * 1024.0 * 1024.0))
    }
}

fn share_server(label: &str) -> Option<String> {
    if let Some(s) = net::parse(label) {
        return Some(s.server);
    }
    // NFS form: `server:/export`
    label
        .split_once(':')
        .map(|(srv, _)| srv.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn mount_space(path: &Path) -> Option<(u64, u64)> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let c = CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut vfs: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: `c` is a valid NUL-terminated path and `vfs` is writable.
    if unsafe { libc::statvfs(c.as_ptr(), &mut vfs) } != 0 {
        return None;
    }
    let fr = vfs.f_frsize;
    let total = vfs.f_blocks.saturating_mul(fr);
    let avail = vfs.f_bavail.saturating_mul(fr);
    (total > 0).then_some((total, avail))
}

fn header_item(key: &str, title: &str) -> Item {
    Item {
        key: format!("hdr:{key}"),
        name: format!("░▒▓ {title} ▓▒░"),
        cols: vec![String::new(), String::new()],
        kind: ItemKind::Header,
    }
}

impl NetworkProvider {
    pub fn new(recent_file: Option<PathBuf>) -> Result<Self> {
        let mut p = Self {
            rows: Vec::new(),
            items: Vec::new(),
            recent_file,
            show_all_ifaces: false,
            iface_samples: HashMap::new(),
            mount_spaces: HashMap::new(),
            dns_servers: Vec::new(),
        };
        p.refresh()?;
        Ok(p)
    }

    fn ping_target(&self, idx: usize) -> Option<(String, String)> {
        match self.rows.get(idx) {
            Some(Row::Mounted(m)) => share_server(&m.label).map(|s| (s.clone(), s)),
            Some(Row::Recent(unc)) => share_server(unc).map(|s| (s.clone(), s)),
            Some(Row::Interface(iface)) => {
                if let Some(gw) = &iface.gateway {
                    Some((gw.clone(), format!("gateway {gw}")))
                } else {
                    iface.ipv4.first().map(|cidr| {
                        let ip = cidr.split('/').next().unwrap_or(cidr).to_string();
                        (ip.clone(), ip)
                    })
                }
            }
            Some(Row::Port(p)) => {
                let host = match p.bind.as_str() {
                    "0.0.0.0" => "127.0.0.1",
                    "::" => "::1",
                    other => other,
                };
                Some((host.to_string(), format!("{host}:{}", p.port)))
            }
            Some(Row::SshHost(h)) => {
                let host = h.target_host().to_string();
                Some((host, h.alias.clone()))
            }
            _ => None,
        }
    }
}

impl Provider for NetworkProvider {
    fn source(&self) -> Source {
        Source::Network
    }

    fn title(&self) -> String {
        let ifaces = self
            .rows
            .iter()
            .filter(|r| matches!(r, Row::Interface(_)))
            .count();
        let ports = self
            .rows
            .iter()
            .filter(|r| matches!(r, Row::Port(_)))
            .count();
        let shares = self
            .rows
            .iter()
            .filter(|r| matches!(r, Row::Mounted(_) | Row::Recent(_)))
            .count();
        let ssh = self
            .rows
            .iter()
            .filter(|r| matches!(r, Row::SshHost(_)))
            .count();
        let ssh_part = if ssh > 0 {
            format!(" · {ssh} ssh")
        } else {
            String::new()
        };
        format!(
            "Network: {ifaces} ifaces · {ports} ports · {shares} shares{ssh_part}{}",
            if self.show_all_ifaces { " [all]" } else { "" }
        )
    }

    fn columns(&self) -> Vec<Column> {
        vec![
            Column::new("Name", Constraint::Min(20)),
            Column::new("Address / Mount", Constraint::Fill(1)),
            Column::new("Status / Rate", Constraint::Fill(1)),
        ]
    }

    fn items(&self) -> &[Item] {
        &self.items
    }

    fn refresh(&mut self) -> Result<()> {
        let now = Instant::now();
        self.dns_servers = net::read_dns_servers();

        // 1. Live interfaces + RX/TX rate history.
        let all_ifaces = net::read_interfaces();
        let mut live_names: HashSet<String> = HashSet::with_capacity(all_ifaces.len());
        let mut shown_ifaces = Vec::new();
        for iface in all_ifaces {
            live_names.insert(iface.name.clone());
            let entry = self
                .iface_samples
                .entry(iface.name.clone())
                .or_insert_with(|| IfaceSample {
                    rx_bytes: iface.counters.rx_bytes,
                    tx_bytes: iface.counters.tx_bytes,
                    at: now,
                    rx_rate: None,
                    tx_rate: None,
                    rx_hist: VecDeque::new(),
                    tx_hist: VecDeque::new(),
                });
            let dt = now.duration_since(entry.at).as_secs_f64();
            if dt >= 0.25 {
                let rx_bps = iface.counters.rx_bytes.saturating_sub(entry.rx_bytes) as f64 / dt;
                let tx_bps = iface.counters.tx_bytes.saturating_sub(entry.tx_bytes) as f64 / dt;
                entry.rx_bytes = iface.counters.rx_bytes;
                entry.tx_bytes = iface.counters.tx_bytes;
                entry.at = now;
                entry.rx_rate = Some(rx_bps);
                entry.tx_rate = Some(tx_bps);
                entry.rx_hist.push_back(rx_bps);
                entry.tx_hist.push_back(tx_bps);
                if entry.rx_hist.len() > HISTORY_CAP {
                    entry.rx_hist.pop_front();
                    entry.tx_hist.pop_front();
                }
            }
            if self.show_all_ifaces || !iface.is_virtual_noise() {
                shown_ifaces.push(iface);
            }
        }
        self.iface_samples.retain(|k, _| live_names.contains(k));

        // 2. Listening ports.
        let ports = net::read_listening_ports();

        // 3. Mounted & recent SMB/NFS shares.
        let mounted = read_mounted();
        let recent = self
            .recent_file
            .as_deref()
            .map(net::recent)
            .unwrap_or_default();
        let mut share_rows: Vec<Row> = mounted.into_iter().map(Row::Mounted).collect();
        for r in recent.into_iter().rev() {
            let up = share_rows.iter().any(|row| match row {
                Row::Mounted(m) => m.label.eq_ignore_ascii_case(&r),
                _ => false,
            });
            if !up {
                share_rows.push(Row::Recent(r));
            }
        }

        // 4. SSH Hosts from ~/.ssh/config.
        let ssh_hosts = net::read_ssh_hosts();

        // Assemble sectioned list.
        let mut rows = Vec::new();
        let mut items = Vec::new();

        if !shown_ifaces.is_empty() {
            rows.push(Row::Header);
            items.push(header_item(
                "ifaces",
                if self.show_all_ifaces {
                    "Interfaces (all)"
                } else {
                    "Interfaces"
                },
            ));
            for iface in shown_ifaces {
                let rate_col = match self.iface_samples.get(&iface.name) {
                    Some(s) if s.rx_rate.is_some() => format!(
                        "↓{} ↑{}",
                        fmt_rate(s.rx_rate.unwrap_or(0.0)),
                        fmt_rate(s.tx_rate.unwrap_or(0.0))
                    ),
                    _ => match (iface.speed_mbps, &iface.gateway) {
                        (Some(mbps), Some(gw)) if mbps >= 1000 => {
                            format!("{}Gb/s · gw {gw}", mbps / 1000)
                        }
                        (Some(mbps), _) if mbps >= 1000 => {
                            format!("{} · {}Gb/s", iface.state, mbps / 1000)
                        }
                        (Some(mbps), _) => format!("{} · {mbps}Mb/s", iface.state),
                        (None, Some(gw)) => format!("{} · gw {gw}", iface.state),
                        (None, None) => iface.state.clone(),
                    },
                };
                let kind = if iface.state == "up" {
                    ItemKind::Ok
                } else if iface.state == "down" {
                    ItemKind::Dim
                } else {
                    ItemKind::File
                };
                items.push(Item {
                    key: format!("if:{}", iface.name),
                    name: sanitize(&iface.name),
                    cols: vec![sanitize(&iface.primary_addr()), rate_col],
                    kind,
                });
                rows.push(Row::Interface(iface));
            }
        }

        self.mount_spaces.clear();
        if !share_rows.is_empty() {
            rows.push(Row::Header);
            items.push(header_item("shares", "Shares"));
            for row in share_rows {
                match &row {
                    Row::Mounted(m) => {
                        let space = mount_space(&m.point);
                        if let Some(sp) = space {
                            self.mount_spaces.insert(m.point.clone(), sp);
                        }
                        let status = match space {
                            Some((_, avail)) => format!("{} · {} free", m.kind, human_bytes(avail)),
                            None => m.kind.into(),
                        };
                        items.push(Item {
                            key: format!("m:{}", m.point.display()),
                            name: m.label.clone(),
                            cols: vec![sanitize(&m.point.display().to_string()), status],
                            kind: ItemKind::Ok,
                        });
                    }
                    Row::Recent(unc) => {
                        items.push(Item {
                            key: format!("r:{}", unc.to_lowercase()),
                            name: sanitize(unc),
                            cols: vec!["not mounted".into(), "recent".into()],
                            kind: ItemKind::Dim,
                        });
                    }
                    _ => {}
                }
                rows.push(row);
            }
        }

        if !ssh_hosts.is_empty() {
            rows.push(Row::Header);
            items.push(header_item("ssh", "SSH Hosts"));
            for h in ssh_hosts {
                let status = match &h.proxy_jump {
                    Some(j) => format!("ssh · via {}", sanitize(j)),
                    None => "ssh".into(),
                };
                items.push(Item {
                    key: format!("ssh:{}", h.alias),
                    name: h.alias.clone(),
                    cols: vec![h.endpoint_label(), status],
                    kind: ItemKind::Link,
                });
                rows.push(Row::SshHost(h));
            }
        }

        if !ports.is_empty() {
            rows.push(Row::Header);
            items.push(header_item("ports", "Ports"));
            for p in ports {
                let owner = match (&p.process, p.pid) {
                    (Some(name), Some(pid)) if p.established > 0 => {
                        format!("{name} ({pid}) · {} est", p.established)
                    }
                    (Some(name), Some(pid)) => format!("{name} ({pid})"),
                    (Some(name), None) => name.clone(),
                    _ if p.established > 0 => format!("{} est", p.established),
                    _ => "listen".into(),
                };
                let kind = if p.bind == "127.0.0.1" || p.bind == "::1" {
                    ItemKind::File
                } else {
                    ItemKind::Ok
                };
                items.push(Item {
                    key: format!("p:{}:{}:{}", p.proto, p.bind, p.port),
                    name: format!("{} :{}", p.proto, p.port),
                    cols: vec![sanitize(&p.bind), owner],
                    kind,
                });
                rows.push(Row::Port(p));
            }
        }

        self.rows = rows;
        self.items = items;
        Ok(())
    }

    fn status(&self, idx: usize) -> String {
        match self.rows.get(idx) {
            Some(Row::Interface(i)) => {
                let dns = if self.dns_servers.is_empty() {
                    String::new()
                } else {
                    format!(" · DNS {}", self.dns_servers.join(", "))
                };
                format!(
                    "{}: {} ({}){dns} · F4 all/active · F6 routes · F7 ping · F9 graph",
                    sanitize(&i.name),
                    sanitize(&i.primary_addr()),
                    i.state
                )
            }
            Some(Row::Port(p)) => format!(
                "{} {}:{} · F5 mount share · F6 probe · F7 ping",
                p.proto,
                sanitize(&p.bind),
                p.port
            ),
            Some(Row::Mounted(_)) => {
                "Enter opens in Files · F5 mount · F6 probe · F7 ping · F8 unmount".into()
            }
            Some(Row::Recent(_)) => {
                "Enter mounts & opens · F5 mount · F6 probe · F7 ping · F8 forget".into()
            }
            Some(Row::SshHost(h)) => format!(
                "SSH {} ({}) · Enter opens ssh shell · F6 probe tcp:{} · F7 ping",
                h.alias,
                h.endpoint_label(),
                h.port
            ),
            _ => r"F5 mounts a share (\\server\share) · F4 toggles all interfaces".into(),
        }
    }

    fn activate(&mut self, idx: usize) -> Result<Nav> {
        Ok(match self.rows.get(idx) {
            Some(Row::Mounted(m)) => Nav::OpenFiles {
                dir: m.point.clone(),
                select: None,
            },
            Some(Row::Recent(unc)) => Nav::OpenShare(unc.clone()),
            Some(Row::SshHost(h)) => Nav::Outcome(Outcome::RunInTerminal(
                TerminalRun::new(format!("ssh {}", shell_quote(&h.alias)), "/").full_screen(),
            )),
            Some(Row::Interface(_) | Row::Port(_)) => Nav::Outcome(Outcome::Info {
                title: self
                    .items
                    .get(idx)
                    .map_or_else(|| "Network".into(), |i| i.name.clone()),
                rows: self.details(idx),
            }),
            _ => Nav::Stay,
        })
    }

    fn action(&self, key: u8, idx: usize) -> Option<ActionDef> {
        let row = self.rows.get(idx);
        match key {
            4 => Some(ActionDef::new(if self.show_all_ifaces {
                "Active"
            } else {
                "All"
            })),
            5 => Some(ActionDef::new("Mount").prompt(r"Mount share (\\server\share or smb://): ")),
            6 => Some(
                ActionDef::new("Probe")
                    .withheld_if(matches!(row, None | Some(Row::Header)), "nothing selected"),
            ),
            7 => Some(ActionDef::new("Ping").withheld_if(
                self.ping_target(idx).is_none(),
                "no host to ping on this row",
            )),
            8 => match row {
                Some(Row::Mounted(_)) => Some(ActionDef::new("Unmount").destructive()),
                Some(Row::Recent(_)) => Some(ActionDef::new("Forget")),
                _ => Some(
                    ActionDef::new("Unmount")
                        .withheld_if(true, "only shares can be unmounted or forgotten"),
                ),
            },
            _ => None,
        }
    }

    fn perform(&mut self, key: u8, idx: usize, ctx: &ActionCtx) -> Result<Outcome> {
        match key {
            4 => {
                self.show_all_ifaces = !self.show_all_ifaces;
                Ok(Outcome::Done(if self.show_all_ifaces {
                    "Showing all network interfaces".into()
                } else {
                    "Showing active network interfaces".into()
                }))
            }
            5 => {
                let raw = ctx.input.unwrap_or("").trim();
                if raw.is_empty() {
                    bail!("enter a share path like \\\\server\\share or smb://server/share");
                }
                if net::parse(raw).is_none() {
                    bail!(
                        "not a share path: `{}` (expected \\\\server\\share or smb://server/share)",
                        sanitize(raw)
                    );
                }
                Ok(Outcome::OpenShare(raw.to_string()))
            }
            6 => match self.rows.get(idx) {
                Some(Row::Mounted(m)) => {
                    let mut rows = self.details(idx);
                    if let Some(srv) = share_server(&m.label) {
                        let port = if m.kind == "NFS" { 2049 } else { 445 };
                        let reach = match net::probe_tcp(&srv, port, Duration::from_secs(2)) {
                            Ok(ms) => format!("reachable ({ms} ms on tcp:{port})"),
                            Err(e) => format!("unreachable on tcp:{port}: {e}"),
                        };
                        rows.push(("Probe".into(), reach));
                        if m.kind != "NFS"
                            && let Ok(shares) = net::browse_smb_server(&srv)
                            && !shares.is_empty()
                        {
                            rows.push(("Server shares".into(), shares.join(", ")));
                        }
                    }
                    Ok(Outcome::Info {
                        title: format!("Probe {}", m.label),
                        rows,
                    })
                }
                Some(Row::Recent(unc)) => {
                    let mut rows = self.details(idx);
                    if let Some(srv) = share_server(unc) {
                        let reach = match net::probe_tcp(&srv, 445, Duration::from_secs(2)) {
                            Ok(ms) => format!("SMB reachable ({ms} ms on tcp:445)"),
                            Err(e) => format!("unreachable on tcp:445: {e}"),
                        };
                        rows.push(("Probe".into(), reach));
                        match net::browse_smb_server(&srv) {
                            Ok(shares) if !shares.is_empty() => {
                                rows.push(("Server shares".into(), shares.join(", ")));
                            }
                            Ok(_) => rows.push(("Server shares".into(), "(none listed)".into())),
                            Err(e) => rows.push(("Browse".into(), e)),
                        }
                    }
                    Ok(Outcome::Info {
                        title: format!("Probe {}", sanitize(unc)),
                        rows,
                    })
                }
                Some(Row::Interface(i)) => {
                    let mut rows = self.details(idx);
                    if let Some(gw) = &i.gateway {
                        let r = match net::ping_host(gw) {
                            Ok(s) => s,
                            Err(e) => e,
                        };
                        rows.push(("Gateway ping".into(), r));
                    }
                    Ok(Outcome::Info {
                        title: format!("Interface {}", sanitize(&i.name)),
                        rows,
                    })
                }
                Some(Row::Port(p)) => {
                    let mut rows = self.details(idx);
                    if p.proto.starts_with("tcp") {
                        let host = match p.bind.as_str() {
                            "0.0.0.0" => "127.0.0.1",
                            "::" => "::1",
                            other => other,
                        };
                        let r = match net::probe_tcp(host, p.port, Duration::from_secs(1)) {
                            Ok(ms) => format!("accepting connections ({ms} ms)"),
                            Err(e) => format!("connect failed: {e}"),
                        };
                        rows.push(("TCP check".into(), r));
                    }
                    Ok(Outcome::Info {
                        title: format!("{} :{}", p.proto, p.port),
                        rows,
                    })
                }
                Some(Row::SshHost(h)) => {
                    let mut rows = self.details(idx);
                    let reach =
                        match net::probe_tcp(h.target_host(), h.port, Duration::from_secs(2)) {
                            Ok(ms) => format!("SSH reachable ({ms} ms on tcp:{})", h.port),
                            Err(e) => format!("unreachable on tcp:{}: {e}", h.port),
                        };
                    rows.push(("Probe".into(), reach));
                    Ok(Outcome::Info {
                        title: format!("SSH {}", h.alias),
                        rows,
                    })
                }
                _ => bail!("nothing selected to probe"),
            },
            7 => {
                let Some((host, label)) = self.ping_target(idx) else {
                    bail!("no host to ping on this row");
                };
                let job_label = format!("Ping {label}");
                let busy = self.items.get(idx).map(|i| i.key.clone());
                Ok(Outcome::Job(JobSpec::new(
                    job_label,
                    busy,
                    move |_jctx| match net::ping_host(&host) {
                        Ok(summary) => Ok(JobEnd::Done(format!("Ping {host}: {summary}"))),
                        Err(e) => bail!("Ping {host}: {e}"),
                    },
                )))
            }
            8 => match self.rows.get(idx) {
                Some(Row::Mounted(m)) => {
                    let (point, label) = (m.point.clone(), m.label.clone());
                    // Gone from the mount table (or the GVfs folder gone): that is the verdict.
                    let verify: Verify = Box::new(move || {
                        if read_mounted().iter().any(|x| x.point == point) {
                            bail!("{label} is still mounted (in use? a shell or program inside it)")
                        }
                        Ok(format!("Unmounted {label}"))
                    });
                    Ok(Outcome::RunInTerminal(
                        TerminalRun::new(m.unmount_command(), "/")
                            .verify(verify)
                            .full_screen(),
                    ))
                }
                Some(Row::Recent(unc)) => {
                    if let Some(f) = &self.recent_file {
                        net::forget(f, unc);
                    }
                    Ok(Outcome::Done(format!("Forgot {}", sanitize(unc))))
                }
                _ => bail!("only shares can be unmounted or forgotten"),
            },
            _ => bail!("F{key} does nothing here"),
        }
    }

    fn details(&self, idx: usize) -> Vec<(String, String)> {
        match self.rows.get(idx) {
            Some(Row::Interface(i)) => {
                let mut rows = vec![
                    ("Interface".into(), sanitize(&i.name)),
                    ("State".into(), sanitize(&i.state)),
                ];
                if !i.ipv4.is_empty() {
                    rows.push(("IPv4".into(), i.ipv4.join(", ")));
                }
                if !i.ipv6.is_empty() {
                    rows.push(("IPv6".into(), i.ipv6.join(", ")));
                }
                if let Some(gw) = &i.gateway {
                    rows.push(("Gateway".into(), gw.clone()));
                }
                if !self.dns_servers.is_empty() {
                    rows.push(("DNS".into(), self.dns_servers.join(", ")));
                }
                if let Some(mac) = &i.mac {
                    rows.push(("MAC".into(), sanitize(mac)));
                }
                if let Some(mtu) = i.mtu {
                    rows.push(("MTU".into(), mtu.to_string()));
                }
                if let Some(speed) = i.speed_mbps {
                    rows.push(("Link speed".into(), format!("{speed} Mb/s")));
                }
                if let Some(s) = self.iface_samples.get(&i.name)
                    && let (Some(rx), Some(tx)) = (s.rx_rate, s.tx_rate)
                {
                    rows.push((
                        "Live rate".into(),
                        format!("↓ {}  ↑ {}", fmt_rate(rx), fmt_rate(tx)),
                    ));
                }
                rows.push((
                    "Total RX / TX".into(),
                    format!(
                        "{} / {} (errs {}/{})",
                        human_bytes(i.counters.rx_bytes),
                        human_bytes(i.counters.tx_bytes),
                        i.counters.rx_errs,
                        i.counters.tx_errs,
                    ),
                ));
                rows
            }
            Some(Row::Port(p)) => {
                let mut rows = vec![
                    ("Protocol".into(), p.proto.to_string()),
                    ("Listen".into(), format!("{}:{}", sanitize(&p.bind), p.port)),
                    (
                        "Exposure".into(),
                        if p.bind == "127.0.0.1" || p.bind == "::1" {
                            "loopback only".into()
                        } else {
                            "all interfaces / network".into()
                        },
                    ),
                    (
                        "Process".into(),
                        match (&p.process, p.pid) {
                            (Some(name), Some(pid)) => format!("{name} (PID {pid})"),
                            (Some(name), None) => name.clone(),
                            _ => "(other user / root)".into(),
                        },
                    ),
                    ("Established".into(), p.established.to_string()),
                ];
                if !p.peers.is_empty() {
                    rows.push(("Peers".into(), p.peers.join(", ")));
                }
                rows
            }
            Some(Row::Mounted(m)) => {
                let mut rows = vec![
                    ("Share".into(), m.label.clone()),
                    (
                        "Mounted at".into(),
                        sanitize(&m.point.display().to_string()),
                    ),
                    ("Type".into(), m.kind.into()),
                ];
                if let Some((total, avail)) = self.mount_spaces.get(&m.point).copied() {
                    let used = total.saturating_sub(avail);
                    rows.push((
                        "Capacity".into(),
                        format!(
                            "{} used / {} total ({} free)",
                            human_bytes(used),
                            human_bytes(total),
                            human_bytes(avail)
                        ),
                    ));
                }
                rows.push(("Unmount with".into(), sanitize(&m.unmount_command())));
                rows
            }
            Some(Row::Recent(unc)) => vec![
                ("Share".into(), sanitize(unc)),
                ("State".into(), "not mounted; Enter mounts it".into()),
            ],
            Some(Row::SshHost(h)) => {
                let mut rows = vec![
                    ("SSH Host".into(), h.alias.clone()),
                    ("HostName".into(), sanitize(h.target_host())),
                    ("Port".into(), h.port.to_string()),
                ];
                if let Some(u) = &h.user {
                    rows.push(("User".into(), u.clone()));
                }
                if let Some(id) = &h.identity_file {
                    rows.push(("IdentityFile".into(), id.clone()));
                }
                if let Some(pj) = &h.proxy_jump {
                    rows.push(("ProxyJump".into(), pj.clone()));
                }
                rows.push(("Command".into(), format!("ssh {}", h.alias)));
                rows
            }
            _ => vec![],
        }
    }

    fn graph(&self, idx: usize) -> Option<Graph> {
        let Row::Interface(i) = self.rows.get(idx)? else {
            return None;
        };
        let s = self.iface_samples.get(&i.name)?;
        if s.rx_hist.is_empty() {
            return None;
        }
        let peak = s
            .rx_hist
            .iter()
            .chain(s.tx_hist.iter())
            .copied()
            .fold(0.0_f64, f64::max);
        let max = (peak * 1.15).max(1024.0);
        Some(Graph {
            series: vec![
                ("RX".into(), s.rx_hist.iter().copied().collect()),
                ("TX".into(), s.tx_hist.iter().copied().collect()),
            ],
            max,
            fmt: fmt_rate,
            bars: Vec::new(),
        })
    }

    fn refresh_every(&self) -> Option<Duration> {
        Some(Duration::from_secs(2))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fmt_rate_scales_bytes_kib_and_mib() {
        assert_eq!(fmt_rate(0.0), "0 B/s");
        assert_eq!(fmt_rate(512.0), "512 B/s");
        assert_eq!(fmt_rate(2048.0), "2.0 KB/s");
        assert_eq!(fmt_rate(5.0 * 1024.0 * 1024.0), "5.0 MB/s");
    }

    #[test]
    fn provider_toggles_f4_lists_recent_shares_and_forgets_them() {
        let dir = tempfile::tempdir().unwrap();
        let rec = dir.path().join("shares.txt");
        std::fs::write(&rec, "\\\\nas.local\\media\n\\\\nas.local\\backups\n").unwrap();

        let mut p = NetworkProvider::new(Some(rec.clone())).unwrap();
        assert_eq!(p.source(), Source::Network);
        assert!(!p.items().is_empty());

        // Recent shares appear in listing and expose details + F8 Forget.
        let share_idx = p
            .items()
            .iter()
            .position(|i| i.name.contains("nas.local\\media"))
            .expect("recent share listed");
        let det = p.details(share_idx);
        assert!(det.iter().any(|(k, v)| k == "Share" && v.contains("media")));
        let f8 = p.action(8, share_idx).unwrap();
        assert_eq!(f8.label, "Forget");
        assert_eq!(f8.verb, crate::provider::Verb::Constructive);

        // F4 toggles active vs all interfaces.
        let before = p.show_all_ifaces;
        let ctx = ActionCtx {
            target_dir: None,
            input: None,
            dest: None,
            overwrite: false,
        };
        let out = p.perform(4, 0, &ctx).unwrap();
        assert!(matches!(out, Outcome::Done(_)));
        assert_ne!(p.show_all_ifaces, before);

        // F8 Forget removes the share from the file.
        let share_idx = p
            .items()
            .iter()
            .position(|i| i.name.contains("nas.local\\media"))
            .unwrap();
        let out = p.perform(8, share_idx, &ctx).unwrap();
        assert!(matches!(out, Outcome::Done(s) if s.contains("Forgot")));
        let left = std::fs::read_to_string(&rec).unwrap();
        assert!(!left.contains("media") && left.contains("backups"));
    }

    #[test]
    fn interface_graph_builds_rx_tx_series_and_headers_withhold_actions() {
        let mut p = NetworkProvider::new(None).unwrap();
        // Section header at index 0 withholds destructive F8.
        if let Some(hdr_idx) = p.items().iter().position(|i| i.kind == ItemKind::Header) {
            assert!(p.action(8, hdr_idx).unwrap().withheld.is_some());
            assert!(p.graph(hdr_idx).is_none());
        }
        // Seed a synthetic interface sample and verify dual-series Graph output.
        p.rows.push(Row::Interface(InterfaceInfo {
            name: "eth-test".into(),
            state: "up".into(),
            ipv4: vec!["192.0.2.10/24".into()],
            ipv6: vec![],
            mac: Some("aa:bb:cc:dd:ee:ff".into()),
            mtu: Some(1500),
            speed_mbps: Some(2500),
            counters: net::NetCounters::default(),
            gateway: Some("192.0.2.1".into()),
        }));
        let mut sample = IfaceSample {
            rx_bytes: 4096,
            tx_bytes: 1024,
            at: Instant::now(),
            rx_rate: Some(4096.0),
            tx_rate: Some(1024.0),
            rx_hist: VecDeque::new(),
            tx_hist: VecDeque::new(),
        };
        sample.rx_hist.push_back(4096.0);
        sample.tx_hist.push_back(1024.0);
        p.iface_samples.insert("eth-test".into(), sample);
        let idx = p.rows.len() - 1;
        let g = p.graph(idx).expect("interface graph");
        assert_eq!(g.series.len(), 2);
        assert_eq!(g.series[0].0, "RX");
        assert_eq!(g.series[1].0, "TX");
        assert!(g.max >= 4096.0);
    }
}
