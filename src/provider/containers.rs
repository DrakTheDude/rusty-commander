//! Containers, through the `docker` CLI with the person's own access (no sudo, ever: being in
//! the docker group is the permission). Laid out like folders: compose projects at the top,
//! Enter opens one, Backspace goes back. Containers outside any project sit at the top too.
//!
//! Design rules:
//! - `docker stats` blocks for about two seconds, so it runs on its own thread and the
//!   listing shows the last numbers it brought back. The list never waits for it.
//! - Stop only stops. It never touches the restart policy behind the person's back.
//! - Verdicts read the state afterwards: a restart counts only if StartedAt moved.

use std::collections::HashMap;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use ratatui::layout::Constraint;

use super::{
    ActionCtx, ActionDef, Column, Item, ItemKind, JobSpec, Nav, Outcome, Provider, Source,
    TerminalRun, sanitize, shell_quote,
};
use crate::caps::output_within;
use crate::jobs::JobEnd;

const LIST_FORMAT: &str = "{\"id\":{{json .ID}},\"name\":{{json .Names}},\"image\":{{json .Image}},\
\"state\":{{json .State}},\"status\":{{json .Status}},\"ports\":{{json .Ports}},\
\"project\":{{json (.Label \"com.docker.compose.project\")}},\
\"service\":{{json (.Label \"com.docker.compose.service\")}},\
\"workdir\":{{json (.Label \"com.docker.compose.project.working_dir\")}},\
\"config_files\":{{json (.Label \"com.docker.compose.project.config_files\")}}}";

const IMAGES_FORMAT: &str = "{\"repo\":{{json .Repository}},\"tag\":{{json .Tag}},\
\"id\":{{json .ID}},\"size\":{{json .Size}},\"created\":{{json .CreatedSince}}}";

const VOLUMES_FORMAT: &str = "{\"name\":{{json .Name}},\"driver\":{{json .Driver}},\
\"mountpoint\":{{json .Mountpoint}}}";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Container {
    pub id: String,
    pub name: String,
    pub image: String,
    /// running, exited, restarting, paused, created, dead.
    pub state: String,
    /// "Up 3 hours (healthy)", "Exited (1) 2 days ago".
    pub status: String,
    pub ports: String,
    pub project: String,
    pub service: String,
    pub workdir: String,
    pub config_files: String,
}

impl Container {
    pub fn running(&self) -> bool {
        self.state == "running"
    }

    fn health(&self) -> Option<&'static str> {
        if self.status.contains("(unhealthy)") {
            Some("unhealthy")
        } else if self.status.contains("(healthy)") {
            Some("healthy")
        } else if self.status.contains("(health: starting)") {
            Some("starting")
        } else {
            None
        }
    }

    /// The state column: "running", "running ✓", "running ✗", "exited (1)".
    fn state_label(&self) -> String {
        match (self.state.as_str(), self.health()) {
            ("running", Some("healthy")) => "running ✓".into(),
            ("running", Some("unhealthy")) => "unhealthy".into(),
            ("running", Some(_)) => "starting".into(),
            ("exited", _) => match exit_code(&self.status) {
                Some(c) => format!("exited ({c})"),
                None => "exited".into(),
            },
            (s, _) => s.to_string(),
        }
    }

    fn kind(&self) -> ItemKind {
        match (self.state.as_str(), self.health()) {
            ("running", Some("unhealthy")) => ItemKind::Bad,
            ("running", Some("starting")) => ItemKind::Warn,
            ("running", _) => ItemKind::Ok,
            ("restarting" | "paused", _) => ItemKind::Warn,
            ("dead", _) => ItemKind::Bad,
            ("exited", _) => match exit_code(&self.status) {
                // Stopped on request: SIGTERM (143) or Ctrl+C (130). Not a fault.
                Some(0 | 130 | 143) | None => ItemKind::Dim,
                // SIGKILL: a stop that timed out, or the OOM killer. Worth a look, not red.
                Some(137) => ItemKind::Warn,
                Some(_) => ItemKind::Bad,
            },
            _ => ItemKind::Dim,
        }
    }

    /// First safe compose YAML file, if the container came from compose.
    /// Rejects relative paths, `..` traversal, control characters, symlinks, non-YAML files,
    /// and protected system/config paths so a crafted image label cannot open an arbitrary file.
    fn compose_file(&self) -> Option<&str> {
        use std::path::{Component, Path};
        self.config_files.split(',').map(str::trim).find(|s| {
            if s.is_empty() || s.chars().any(char::is_control) {
                return false;
            }
            let p = Path::new(s);
            if !p.is_absolute()
                || p.components()
                    .any(|c| matches!(c, Component::ParentDir))
            {
                return false;
            }
            let is_yaml = p.extension().is_some_and(|ext| {
                ext.eq_ignore_ascii_case("yml") || ext.eq_ignore_ascii_case("yaml")
            });
            if !is_yaml || crate::tools::policy::protected_path_reason(p).is_some() {
                return false;
            }
            std::fs::symlink_metadata(p)
                .is_ok_and(|m| m.file_type().is_file() && !m.file_type().is_symlink())
        })
    }
}

/// "Exited (137) 2 hours ago" → 137.
pub fn exit_code(status: &str) -> Option<i32> {
    let rest = status.strip_prefix("Exited (")?;
    rest.split(')').next()?.parse().ok()
}

pub fn parse_ps(text: &str) -> Vec<Container> {
    #[derive(serde::Deserialize)]
    struct RowJson {
        #[serde(default)]
        id: String,
        #[serde(default)]
        name: String,
        #[serde(default)]
        image: String,
        #[serde(default)]
        state: String,
        #[serde(default)]
        status: String,
        #[serde(default)]
        ports: String,
        #[serde(default)]
        project: String,
        #[serde(default)]
        service: String,
        #[serde(default)]
        workdir: String,
        #[serde(default)]
        config_files: String,
    }
    text.lines()
        .filter_map(|l| {
            let trimmed = l.trim();
            if trimmed.is_empty() {
                return None;
            }
            if trimmed.starts_with('{') {
                let r: RowJson = serde_json::from_str(trimmed).ok()?;
                return Some(Container {
                    id: r.id,
                    name: r.name,
                    image: r.image,
                    state: r.state,
                    status: r.status,
                    ports: r.ports,
                    project: r.project,
                    service: r.service,
                    workdir: r.workdir,
                    config_files: r.config_files,
                });
            }
            // Legacy tab-separated fallback (only when line is not JSON).
            let f: Vec<&str> = l.split('\t').collect();
            if f.len() < 10 {
                return None;
            }
            Some(Container {
                id: f[0].into(),
                name: f[1].into(),
                image: f[2].into(),
                state: f[3].into(),
                status: f[4].into(),
                ports: f[5].into(),
                project: f[6].into(),
                service: f[7].into(),
                workdir: f[8].into(),
                config_files: f[9].into(),
            })
        })
        .collect()
}

/// "0.0.0.0:8000->8000/tcp, [::]:8000->8000/tcp, 8890/tcp" → "8000, 8890".
/// Published host ports first; IPv6 duplicates of the same mapping are dropped.
pub fn short_ports(ports: &str) -> String {
    let mut out: Vec<String> = Vec::new();
    for p in ports.split(", ").filter(|p| !p.is_empty()) {
        let host = match p.split_once("->") {
            Some((left, _)) => left.rsplit(':').next().unwrap_or(left).to_string(),
            None => p.split('/').next().unwrap_or(p).to_string(),
        };
        if !out.contains(&host) {
            out.push(host);
        }
    }
    out.join(", ")
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Usage {
    pub cpu: String,
    pub mem: String,
}

/// `docker stats --no-stream` lines: id \t cpu% \t "used / limit".
pub fn parse_stats(text: &str) -> HashMap<String, Usage> {
    text.lines()
        .filter_map(|l| {
            let mut f = l.split('\t');
            let (id, cpu, mem) = (f.next()?, f.next()?, f.next()?);
            let used = mem.split(" / ").next().unwrap_or(mem);
            Some((
                id.to_string(),
                Usage {
                    cpu: cpu.trim().to_string(),
                    mem: used.trim().to_string(),
                },
            ))
        })
        .collect()
}

fn docker(args: &[&str]) -> Result<String> {
    let out = output_within(Command::new("docker").args(args), Duration::from_secs(5))
        .with_context(|| format!("docker {}", args.first().unwrap_or(&"")))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        bail!(
            "{}",
            sanitize(err.lines().next().unwrap_or("docker failed").trim())
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// (running, StartedAt) per container name; absent from the map = no such container.
fn inspect_states(names: &[String]) -> HashMap<String, (bool, String)> {
    let mut args = vec![
        "inspect",
        "-f",
        "{{.Name}}\t{{.State.Running}}\t{{.State.StartedAt}}",
    ];
    args.extend(names.iter().map(String::as_str));
    // inspect exits non-zero if any name is missing but still prints the rest.
    let out = output_within(Command::new("docker").args(&args), Duration::from_secs(5))
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default();
    out.lines()
        .filter_map(|l| {
            let mut f = l.split('\t');
            let name = f.next()?.trim_start_matches('/').to_string();
            Some((name, (f.next()? == "true", f.next()?.to_string())))
        })
        .collect()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Verb {
    Start,
    Restart,
    Stop,
    Remove,
}

impl Verb {
    fn word(self) -> &'static str {
        match self {
            Verb::Start => "start",
            Verb::Restart => "restart",
            Verb::Stop => "stop",
            Verb::Remove => "rm",
        }
    }
    fn done(self) -> &'static str {
        match self {
            Verb::Start => "started",
            Verb::Restart => "restarted",
            Verb::Stop => "stopped",
            Verb::Remove => "removed",
        }
    }
}

/// Did `verb` take, for every container? Judged by state, not by docker's exit code.
pub fn judge(
    verb: &str,
    names: &[String],
    before: &HashMap<String, (bool, String)>,
    after: &HashMap<String, (bool, String)>,
) -> Result<()> {
    let mut bad = Vec::new();
    for n in names {
        let now = after.get(n);
        let ok = match verb {
            "rm" => now.is_none(),
            "stop" => now.is_some_and(|s| !s.0),
            "start" => now.is_some_and(|s| s.0),
            // Running again, and started anew: a restart that did not happen leaves
            // StartedAt where it was, even though the container is running.
            _ => now.is_some_and(|s| s.0 && before.get(n).is_none_or(|b| b.1 != s.1)),
        };
        if !ok {
            bad.push(n.clone());
        }
    }
    if bad.is_empty() {
        Ok(())
    } else {
        bail!("not {}: {}", verb, bad.join(", "))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DockerImage {
    pub id: String,
    pub repo_tag: String,
    pub size: String,
    pub created: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DockerVolume {
    pub name: String,
    pub driver: String,
    pub mountpoint: String,
}

pub fn parse_images(text: &str) -> Vec<DockerImage> {
    #[derive(serde::Deserialize)]
    struct ImgJson {
        #[serde(default)]
        repo: String,
        #[serde(default)]
        tag: String,
        #[serde(default)]
        id: String,
        #[serde(default)]
        size: String,
        #[serde(default)]
        created: String,
    }
    text.lines()
        .filter_map(|l| {
            let trimmed = l.trim();
            if trimmed.starts_with('{') {
                let r: ImgJson = serde_json::from_str(trimmed).ok()?;
                return Some(DockerImage {
                    repo_tag: format!("{}:{}", r.repo, r.tag),
                    id: r.id,
                    size: r.size,
                    created: r.created,
                });
            }
            let f: Vec<&str> = l.split('\t').collect();
            if f.len() < 5 {
                return None;
            }
            let repo_tag = if f[1] == "<none>" {
                format!("{}:<none>", f[0])
            } else {
                format!("{}:{}", f[0], f[1])
            };
            Some(DockerImage {
                repo_tag,
                id: f[2].into(),
                size: f[3].into(),
                created: f[4].into(),
            })
        })
        .collect()
}

pub fn parse_volumes(text: &str) -> Vec<DockerVolume> {
    #[derive(serde::Deserialize)]
    struct VolJson {
        #[serde(default)]
        name: String,
        #[serde(default)]
        driver: String,
        #[serde(default)]
        mountpoint: String,
    }
    text.lines()
        .filter_map(|l| {
            let trimmed = l.trim();
            if trimmed.starts_with('{') {
                let r: VolJson = serde_json::from_str(trimmed).ok()?;
                return Some(DockerVolume {
                    name: r.name,
                    driver: r.driver,
                    mountpoint: r.mountpoint,
                });
            }
            let f: Vec<&str> = l.split('\t').collect();
            if f.len() < 3 {
                return None;
            }
            Some(DockerVolume {
                name: f[0].into(),
                driver: f[1].into(),
                mountpoint: f[2].into(),
            })
        })
        .collect()
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum ContainerView {
    Top,
    Project(String),
    Images,
    Volumes,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Row {
    Header,
    Up,
    Loading,
    Project(String),
    Container(usize),
    ImagesFolder,
    VolumesFolder,
    Image(usize),
    Volume(usize),
}

struct DockerSnapshot {
    all: Result<Vec<Container>, String>,
    images: Option<Vec<DockerImage>>,
    volumes: Option<Vec<DockerVolume>>,
}

pub struct ContainersProvider {
    all: Vec<Container>,
    images: Vec<DockerImage>,
    volumes: Vec<DockerVolume>,
    view: ContainerView,
    rows: Vec<Row>,
    items: Vec<Item>,
    usage: Arc<Mutex<HashMap<String, Usage>>>,
    stats_busy: Arc<AtomicBool>,
    stats_at: Option<Instant>,
    pending: Option<mpsc::Receiver<DockerSnapshot>>,
    loaded: bool,
    last_error: Option<String>,
    editor: String,
}

impl ContainersProvider {
    pub fn new() -> Result<Self> {
        let mut p = Self {
            all: Vec::new(),
            images: Vec::new(),
            volumes: Vec::new(),
            view: ContainerView::Top,
            rows: vec![Row::Loading],
            items: vec![Item {
                key: "loading".into(),
                name: "Loading Docker containers…".into(),
                cols: vec!["fetching…".into(), String::new(), String::new(), String::new()],
                kind: ItemKind::Dim,
            }],
            usage: Arc::default(),
            stats_busy: Arc::default(),
            stats_at: None,
            pending: None,
            loaded: false,
            last_error: None,
            editor: super::default_editor(),
        };
        p.spawn_refresh();
        p.stats_in_background();
        Ok(p)
    }

    /// Run `docker ps`, `docker images`, and `docker volume ls` in parallel on a background
    /// thread so a slow/restarting Docker daemon never freezes the TUI thread.
    fn spawn_refresh(&mut self) {
        if self.pending.is_some() {
            return;
        }
        let (tx, rx) = mpsc::channel();
        self.pending = Some(rx);
        std::thread::spawn(move || {
            let (ps_res, img_res, vol_res) = std::thread::scope(|s| {
                let h1 = s.spawn(|| docker(&["ps", "-a", "--no-trunc", "--format", LIST_FORMAT]));
                let h2 = s.spawn(|| docker(&["images", "--format", IMAGES_FORMAT]));
                let h3 = s.spawn(|| docker(&["volume", "ls", "--format", VOLUMES_FORMAT]));
                (
                    h1.join()
                        .unwrap_or_else(|_| Err(anyhow::anyhow!("docker ps worker panicked"))),
                    h2.join()
                        .unwrap_or_else(|_| Err(anyhow::anyhow!("docker images worker panicked"))),
                    h3.join()
                        .unwrap_or_else(|_| Err(anyhow::anyhow!("docker volume worker panicked"))),
                )
            });
            let all = match ps_res {
                Ok(text) => {
                    let mut list = parse_ps(&text);
                    list.sort_by(|a, b| a.name.cmp(&b.name));
                    Ok(list)
                }
                Err(e) => Err(e.to_string()),
            };
            let images = img_res.ok().map(|t| parse_images(&t));
            let volumes = vol_res.ok().map(|t| parse_volumes(&t));
            let _ = tx.send(DockerSnapshot {
                all,
                images,
                volumes,
            });
        });
    }

    /// Kick off `docker stats` on a thread, at most every 3 s; results land in `usage`.
    fn stats_in_background(&mut self) {
        if self
            .stats_at
            .is_some_and(|t| t.elapsed() < Duration::from_secs(3))
            || self.stats_busy.swap(true, Ordering::AcqRel)
        {
            return;
        }
        self.stats_at = Some(Instant::now());
        let (usage, busy) = (self.usage.clone(), self.stats_busy.clone());
        std::thread::spawn(move || {
            if let Ok(text) = docker(&[
                "stats",
                "--no-stream",
                "--format",
                "{{.ID}}\t{{.CPUPerc}}\t{{.MemUsage}}",
            ]) && let Ok(mut u) = usage.lock()
            {
                *u = parse_stats(&text);
            }
            busy.store(false, Ordering::Release);
        });
    }

    fn container(&self, idx: usize) -> Option<&Container> {
        match self.rows.get(idx)? {
            Row::Container(i) => self.all.get(*i),
            _ => None,
        }
    }

    fn members(&self, project: &str) -> Vec<&Container> {
        self.all.iter().filter(|c| c.project == project).collect()
    }

    fn build(&mut self) {
        let usage = self.usage.lock().map(|u| u.clone()).unwrap_or_default();
        let use_of = |c: &Container| usage.get(&c.id[..c.id.len().min(12)]).cloned();
        self.rows.clear();
        self.items.clear();
        let push = |rows: &mut Vec<Row>, items: &mut Vec<Item>, row: Row, item: Item| {
            rows.push(row);
            items.push(item);
        };
        let container_item = |c: &Container| {
            let u = use_of(c).filter(|_| c.running()).unwrap_or_default();
            Item {
                key: format!("c:{}", c.name),
                name: sanitize(&c.name),
                cols: vec![
                    c.state_label(),
                    u.cpu,
                    u.mem,
                    sanitize(&short_ports(&c.ports)),
                ],
                kind: c.kind(),
            }
        };
        match self.view.clone() {
            ContainerView::Project(p) => {
                push(
                    &mut self.rows,
                    &mut self.items,
                    Row::Up,
                    Item {
                        key: "..".into(),
                        name: "..".into(),
                        cols: vec![String::new(); 4],
                        kind: ItemKind::Up,
                    },
                );
                for (i, c) in self.all.iter().enumerate() {
                    if c.project == p {
                        push(
                            &mut self.rows,
                            &mut self.items,
                            Row::Container(i),
                            container_item(c),
                        );
                    }
                }
            }
            ContainerView::Images => {
                push(
                    &mut self.rows,
                    &mut self.items,
                    Row::Up,
                    Item {
                        key: "..".into(),
                        name: "..".into(),
                        cols: vec![String::new(); 4],
                        kind: ItemKind::Up,
                    },
                );
                let mut local: Vec<usize> = Vec::new();
                let mut registry: Vec<usize> = Vec::new();
                let mut dangling: Vec<usize> = Vec::new();
                for (i, img) in self.images.iter().enumerate() {
                    if img.repo_tag.is_empty() || img.repo_tag.starts_with("<none>") {
                        dangling.push(i);
                    } else if img.repo_tag.contains('/')
                        && img
                            .repo_tag
                            .split('/')
                            .next()
                            .is_some_and(|first| first.contains('.') || first.contains(':'))
                    {
                        registry.push(i);
                    } else {
                        local.push(i);
                    }
                }
                let groups = [
                    ("Local & Hub", local),
                    ("Registry", registry),
                    ("Dangling", dangling),
                ];
                let show_headers = groups.iter().filter(|(_, v)| !v.is_empty()).count() > 1
                    || groups
                        .iter()
                        .any(|(name, v)| *name == "Dangling" && !v.is_empty());
                for (label, mut indices) in groups {
                    if indices.is_empty() {
                        continue;
                    }
                    indices.sort_by(|&a, &b| self.images[a].repo_tag.cmp(&self.images[b].repo_tag));
                    if show_headers {
                        let bytes: u64 = indices
                            .iter()
                            .filter_map(|&i| parse_docker_size_bytes(&self.images[i].size))
                            .sum();
                        let title = if bytes > 0 {
                            format!(
                                "░▒▓ {label} ({} · {}) ▓▒░",
                                indices.len(),
                                crate::jobs::human_bytes(bytes)
                            )
                        } else {
                            format!("░▒▓ {label} ({}) ▓▒░", indices.len())
                        };
                        push(
                            &mut self.rows,
                            &mut self.items,
                            Row::Header,
                            Item {
                                key: format!("h:img:{label}"),
                                name: title,
                                cols: vec![String::new(); 4],
                                kind: ItemKind::Header,
                            },
                        );
                    }
                    for i in indices {
                        let img = &self.images[i];
                        push(
                            &mut self.rows,
                            &mut self.items,
                            Row::Image(i),
                            Item {
                                key: format!("img:{}:{}", img.id, img.repo_tag),
                                name: sanitize(&img.repo_tag),
                                cols: vec![
                                    sanitize(&img.id.chars().take(12).collect::<String>()),
                                    String::new(),
                                    sanitize(&img.size),
                                    sanitize(&img.created),
                                ],
                                kind: if img.repo_tag.contains("<none>") {
                                    ItemKind::Dim
                                } else {
                                    ItemKind::File
                                },
                            },
                        );
                    }
                }
            }
            ContainerView::Volumes => {
                push(
                    &mut self.rows,
                    &mut self.items,
                    Row::Up,
                    Item {
                        key: "..".into(),
                        name: "..".into(),
                        cols: vec![String::new(); 4],
                        kind: ItemKind::Up,
                    },
                );
                for (i, vol) in self.volumes.iter().enumerate() {
                    push(
                        &mut self.rows,
                        &mut self.items,
                        Row::Volume(i),
                        Item {
                            key: format!("vol:{}", vol.name),
                            name: sanitize(&vol.name),
                            cols: vec![
                                sanitize(&vol.driver),
                                String::new(),
                                String::new(),
                                sanitize(&vol.mountpoint),
                            ],
                            kind: ItemKind::Dir,
                        },
                    );
                }
            }
            ContainerView::Top => {
                let mut projects: Vec<String> = self
                    .all
                    .iter()
                    .filter(|c| !c.project.is_empty())
                    .map(|c| c.project.clone())
                    .collect();
                projects.sort();
                projects.dedup();
                if !projects.is_empty() {
                    push(
                        &mut self.rows,
                        &mut self.items,
                        Row::Header,
                        Item {
                            key: "__hdr_compose__".into(),
                            name: "░▒▓ Compose ▓▒░".into(),
                            cols: vec![String::new(); 4],
                            kind: ItemKind::Header,
                        },
                    );
                }
                for p in projects {
                    let m = self.members(&p);
                    let up = m.iter().filter(|c| c.running()).count();
                    let kind = if m.iter().any(|c| c.kind() == ItemKind::Bad) {
                        ItemKind::Bad
                    } else if up == m.len() {
                        ItemKind::Dir
                    } else {
                        ItemKind::Warn
                    };
                    let item = Item {
                        key: format!("p:{p}"),
                        name: format!("{}/", sanitize(&p)),
                        cols: vec![
                            format!("{up}/{} up", m.len()),
                            String::new(),
                            String::new(),
                            String::new(),
                        ],
                        kind,
                    };
                    push(&mut self.rows, &mut self.items, Row::Project(p), item);
                }
                let standalone: Vec<usize> = self
                    .all
                    .iter()
                    .enumerate()
                    .filter(|(_, c)| c.project.is_empty())
                    .map(|(i, _)| i)
                    .collect();
                if !standalone.is_empty() {
                    push(
                        &mut self.rows,
                        &mut self.items,
                        Row::Header,
                        Item {
                            key: "__hdr_containers__".into(),
                            name: "░▒▓ Containers ▓▒░".into(),
                            cols: vec![String::new(); 4],
                            kind: ItemKind::Header,
                        },
                    );
                }
                for i in standalone {
                    push(
                        &mut self.rows,
                        &mut self.items,
                        Row::Container(i),
                        container_item(&self.all[i]),
                    );
                }
                push(
                    &mut self.rows,
                    &mut self.items,
                    Row::Header,
                    Item {
                        key: "__hdr_storage__".into(),
                        name: "░▒▓ Storage ▓▒░".into(),
                        cols: vec![String::new(); 4],
                        kind: ItemKind::Header,
                    },
                );
                push(
                    &mut self.rows,
                    &mut self.items,
                    Row::ImagesFolder,
                    Item {
                        key: "__images__".into(),
                        name: "images/".into(),
                        cols: vec![
                            format!("{} images", self.images.len()),
                            String::new(),
                            String::new(),
                            "Enter opens · F7 prune".into(),
                        ],
                        kind: ItemKind::Dir,
                    },
                );
                push(
                    &mut self.rows,
                    &mut self.items,
                    Row::VolumesFolder,
                    Item {
                        key: "__volumes__".into(),
                        name: "volumes/".into(),
                        cols: vec![
                            format!("{} volumes", self.volumes.len()),
                            String::new(),
                            String::new(),
                            "Enter opens · F7 prune".into(),
                        ],
                        kind: ItemKind::Dir,
                    },
                );
            }
        }
    }

    /// Run a verb on some containers as a job; the verdict comes from `docker inspect`.
    fn act(&self, verb: Verb, names: Vec<String>, what: String, busy: String) -> Outcome {
        let label = format!("{} {what}", capitalised(verb.word()));
        Outcome::Job(JobSpec::new(label, Some(busy), move |_ctx| {
            let before = inspect_states(&names);
            let mut args = vec![verb.word()];
            args.extend(names.iter().map(String::as_str));
            // A failure here is reported, but the verdict still comes from the state after:
            // docker can fail on one container and succeed on the others.
            let ran = Command::new("docker")
                .args(&args)
                .stdin(std::process::Stdio::null())
                .output();
            let after = inspect_states(&names);
            match judge(verb.word(), &names, &before, &after) {
                Ok(()) => Ok(JobEnd::Done(format!("{what}: {}", verb.done()))),
                Err(e) => {
                    let why = ran
                        .ok()
                        .map(|o| String::from_utf8_lossy(&o.stderr).into_owned())
                        .and_then(|s| s.lines().next().map(|l| sanitize(l.trim())))
                        .filter(|s| !s.is_empty());
                    match why {
                        Some(w) => bail!("{what}: {e} ({w})"),
                        None => bail!("{what}: {e}"),
                    }
                }
            }
        }))
    }

    /// What a key acts on: one container, or every container of a project.
    fn targets(&self, idx: usize) -> Option<(Vec<String>, String, String)> {
        match self.rows.get(idx)? {
            Row::Container(i) => {
                let c = self.all.get(*i)?;
                Some((
                    vec![c.name.clone()],
                    sanitize(&c.name),
                    format!("c:{}", c.name),
                ))
            }
            Row::Project(p) => Some((
                self.members(p).iter().map(|c| c.name.clone()).collect(),
                format!("project {}", sanitize(p)),
                format!("p:{p}"),
            )),
            Row::Header
            | Row::Up
            | Row::Loading
            | Row::ImagesFolder
            | Row::VolumesFolder
            | Row::Image(_)
            | Row::Volume(_) => None,
        }
    }
}

fn capitalised(s: &str) -> String {
    let mut c = s.chars();
    c.next()
        .map(|f| f.to_uppercase().collect::<String>() + c.as_str())
        .unwrap_or_default()
}

/// Parse Docker CLI size strings (`"1.23GB"`, `"456MB"`, `"78.9kB"`, `"2.1GiB"`, `"512B"`).
fn parse_docker_size_bytes(s: &str) -> Option<u64> {
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return None;
    }
    let split = trimmed
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .unwrap_or(trimmed.len());
    let num: f64 = trimmed[..split].trim().parse().ok()?;
    if !num.is_finite() || num < 0.0 {
        return None;
    }
    let unit = trimmed[split..].trim().to_ascii_lowercase();
    let mult: f64 = match unit.as_str() {
        "" | "b" => 1.0,
        "kb" => 1_000.0,
        "mb" => 1_000_000.0,
        "gb" => 1_000_000_000.0,
        "tb" => 1_000_000_000_000.0,
        "kib" => 1024.0,
        "mib" => 1024.0 * 1024.0,
        "gib" => 1024.0 * 1024.0 * 1024.0,
        "tib" => 1024.0 * 1024.0 * 1024.0 * 1024.0,
        _ => return None,
    };
    Some((num * mult).round() as u64)
}

impl ContainersProvider {
    fn images_total_bytes(&self) -> u64 {
        self.images
            .iter()
            .filter_map(|img| parse_docker_size_bytes(&img.size))
            .sum()
    }
}

impl Provider for ContainersProvider {
    fn source(&self) -> Source {
        Source::Containers
    }

    fn title(&self) -> String {
        match &self.view {
            ContainerView::Project(p) => {
                let m = self.members(p);
                let up = m.iter().filter(|c| c.running()).count();
                format!("Containers: {}: {up}/{} up", sanitize(p), m.len())
            }
            ContainerView::Images => format!("Docker Images ({})", self.images.len()),
            ContainerView::Volumes => format!("Docker Volumes ({})", self.volumes.len()),
            ContainerView::Top => {
                let up = self.all.iter().filter(|c| c.running()).count();
                format!("Containers: {up}/{} up", self.all.len())
            }
        }
    }

    fn columns(&self) -> Vec<Column> {
        match self.view {
            ContainerView::Images => vec![
                Column::new("Image", Constraint::Fill(2)),
                Column::new("ID", Constraint::Length(12)),
                Column::new("", Constraint::Length(1)),
                Column::new("Size", Constraint::Length(9)).right(),
                Column::new("Created", Constraint::Fill(1)),
            ],
            ContainerView::Volumes => vec![
                Column::new("Volume", Constraint::Fill(2)),
                Column::new("Driver", Constraint::Length(10)),
                Column::new("", Constraint::Length(1)),
                Column::new("", Constraint::Length(1)),
                Column::new("Mountpoint", Constraint::Fill(2)),
            ],
            ContainerView::Top | ContainerView::Project(_) => vec![
                Column::new("Name", Constraint::Fill(2)),
                Column::new("State", Constraint::Length(12)),
                Column::new("CPU", Constraint::Length(7)).right(),
                Column::new("Mem", Constraint::Length(9)).right(),
                Column::new("Ports", Constraint::Fill(1)),
            ],
        }
    }

    fn items(&self) -> &[Item] {
        &self.items
    }

    fn refresh(&mut self) -> Result<()> {
        self.spawn_refresh();
        self.stats_in_background();
        if self.loaded {
            self.build();
        }
        Ok(())
    }

    fn poll(&mut self) -> bool {
        let Some(rx) = &self.pending else {
            return false;
        };
        match rx.try_recv() {
            Ok(snap) => {
                self.pending = None;
                match snap.all {
                    Ok(all) => {
                        self.all = all;
                        self.last_error = None;
                    }
                    Err(err) => {
                        self.last_error = Some(err);
                    }
                }
                if let Some(images) = snap.images {
                    self.images = images;
                }
                if let Some(volumes) = snap.volumes {
                    self.volumes = volumes;
                }
                if let ContainerView::Project(p) = &self.view
                    && !self.all.iter().any(|c| &c.project == p)
                {
                    self.view = ContainerView::Top; // the project went away (compose down elsewhere)
                }
                self.loaded = true;
                self.stats_in_background();
                self.build();
                true
            }
            Err(mpsc::TryRecvError::Empty) => false,
            Err(mpsc::TryRecvError::Disconnected) => {
                self.pending = None;
                false
            }
        }
    }

    fn loading(&self) -> bool {
        self.pending.is_some()
    }

    fn status(&self, idx: usize) -> String {
        if let Some(err) = &self.last_error {
            return format!("docker error: {}", sanitize(err));
        }
        match self.rows.get(idx) {
            Some(Row::Loading) => "Loading Docker containers, images & volumes in background…".into(),
            Some(Row::Container(i)) => {
                let c = &self.all[*i];
                format!("{}  {}", sanitize(&c.image), sanitize(&c.status))
            }
            Some(Row::Project(p)) => format!(
                "{}  Enter opens",
                sanitize(self.members(p).first().map_or("", |c| c.workdir.as_str()))
            ),
            Some(Row::ImagesFolder) => {
                let total = self.images_total_bytes();
                if total > 0 {
                    format!(
                        "{} local Docker images ({}) · Enter opens",
                        self.images.len(),
                        crate::jobs::human_bytes(total)
                    )
                } else {
                    format!("{} local Docker images · Enter opens", self.images.len())
                }
            }
            Some(Row::VolumesFolder) => {
                format!("{} local Docker volumes · Enter opens", self.volumes.len())
            }
            Some(Row::Image(i)) => {
                let img = &self.images[*i];
                format!(
                    "{} ({}, {}) · F7 prune unused · F8 remove",
                    sanitize(&img.repo_tag),
                    sanitize(&img.size),
                    sanitize(&img.created)
                )
            }
            Some(Row::Volume(i)) => {
                let v = &self.volumes[*i];
                format!(
                    "{} ({}) · F7 prune unused · F8 remove",
                    sanitize(&v.name),
                    sanitize(&v.driver)
                )
            }
            Some(Row::Header) => String::new(),
            Some(Row::Up) => "back to Containers".into(),
            None if self.all.is_empty() => "No containers.".into(),
            None => String::new(),
        }
    }

    fn activate(&mut self, idx: usize) -> Result<Nav> {
        match self.rows.get(idx).cloned() {
            Some(Row::Up) => self.back(),
            Some(Row::Project(p)) => {
                self.view = ContainerView::Project(p);
                self.build();
                Ok(Nav::Moved(1.min(self.rows.len().saturating_sub(1))))
            }
            Some(Row::ImagesFolder) => {
                self.view = ContainerView::Images;
                self.build();
                Ok(Nav::Moved(1.min(self.rows.len().saturating_sub(1))))
            }
            Some(Row::VolumesFolder) => {
                self.view = ContainerView::Volumes;
                self.build();
                Ok(Nav::Moved(1.min(self.rows.len().saturating_sub(1))))
            }
            Some(Row::Container(i)) => {
                let name = self.all[i].name.clone();
                Ok(Nav::Outcome(Outcome::RunInTerminal(
                    TerminalRun::new(
                        format!(
                            "docker logs --tail 2000 -t {} 2>&1 | less -R +G",
                            shell_quote(&name)
                        ),
                        "/",
                    )
                    .full_screen(),
                )))
            }
            Some(Row::Header)
            | Some(Row::Loading)
            | Some(Row::Image(_))
            | Some(Row::Volume(_))
            | None => Ok(Nav::Stay),
        }
    }

    fn back(&mut self) -> Result<Nav> {
        let prev = std::mem::replace(&mut self.view, ContainerView::Top);
        if prev == ContainerView::Top {
            return Ok(Nav::Stay);
        }
        self.build();
        let target = match prev {
            ContainerView::Project(p) => Row::Project(p),
            ContainerView::Images => Row::ImagesFolder,
            ContainerView::Volumes => Row::VolumesFolder,
            ContainerView::Top => return Ok(Nav::Stay),
        };
        let at = self.rows.iter().position(|r| *r == target).unwrap_or(0);
        Ok(Nav::Moved(at))
    }

    fn action(&self, key: u8, idx: usize) -> Option<ActionDef> {
        if matches!(self.view, ContainerView::Images | ContainerView::Volumes) {
            let on_item = matches!(
                self.rows.get(idx),
                Some(Row::Image(_)) | Some(Row::Volume(_))
            );
            return Some(match key {
                7 => ActionDef::new("Prune").destructive(),
                8 => ActionDef::new("Remove")
                    .destructive()
                    .withheld_if(!on_item, "nothing selected"),
                _ => return None,
            });
        }
        let row = self.rows.get(idx);
        let c = self.container(idx);
        let project = match row {
            Some(Row::Project(p)) => Some(self.members(p)),
            _ => None,
        };
        let none = c.is_none() && project.is_none();
        let running = c.is_some_and(Container::running);
        let all_up = project
            .as_ref()
            .is_some_and(|m| m.iter().all(|c| c.running()));
        let none_up = project
            .as_ref()
            .is_some_and(|m| m.iter().all(|c| !c.running()));
        const NOTHING: &str = "nothing selected";
        Some(match key {
            4 if project.is_some() => {
                let has_file = project
                    .as_ref()
                    .and_then(|m| m.first().and_then(|c| c.compose_file()))
                    .is_some_and(|f| std::path::Path::new(f).is_file());
                ActionDef::new("Edit").withheld_if(!has_file, "no compose file found")
            }
            4 => ActionDef::new("Shell")
                .withheld_if(none, NOTHING)
                .withheld_if(!running, "not running"),
            5 => ActionDef::new("Start")
                .withheld_if(none, NOTHING)
                .withheld_if(running || all_up, "already running"),
            6 => ActionDef::new("Restart")
                .withheld_if(none, NOTHING)
                .withheld_if(!running && project.is_none(), "not running; F5 starts it")
                .withheld_if(none_up, "nothing running; F5 starts it"),
            7 => ActionDef::new("Stop")
                .destructive()
                .withheld_if(none, NOTHING)
                .withheld_if(!running && project.is_none(), "not running")
                .withheld_if(none_up, "nothing running"),
            8 => ActionDef::new("Remove")
                .destructive()
                .withheld_if(
                    project.is_some(),
                    "a whole project is compose down; not built yet",
                )
                .withheld_if(none, NOTHING)
                .withheld_if(running, "running; F7 stops it first"),
            _ => return None,
        })
    }

    fn perform(&mut self, key: u8, idx: usize, _ctx: &ActionCtx) -> Result<Outcome> {
        if self.view == ContainerView::Images {
            return match key {
                7 => Ok(Outcome::Job(JobSpec::new(
                    "Prune unused Docker images",
                    None,
                    move |_ctx| {
                        let out = docker(&["image", "prune", "-f"])?;
                        let summary = out
                            .lines()
                            .last()
                            .map(|l| sanitize(l.trim()))
                            .filter(|s| !s.is_empty())
                            .unwrap_or_else(|| "Pruned unused Docker images".into());
                        Ok(JobEnd::Done(summary))
                    },
                ))),
                8 => {
                    let Some(Row::Image(i)) = self.rows.get(idx) else {
                        bail!("no image selected");
                    };
                    let id = self.images[*i].id.clone();
                    let label_name = sanitize(&self.images[*i].repo_tag);
                    let busy = self.items.get(idx).map(|it| it.key.clone());
                    Ok(Outcome::Job(JobSpec::new(
                        format!("Remove image {label_name}"),
                        busy,
                        move |_ctx| {
                            docker(&["rmi", &id])?;
                            Ok(JobEnd::Done(format!("Removed image {label_name}")))
                        },
                    )))
                }
                _ => bail!("F{key} does nothing here"),
            };
        }
        if self.view == ContainerView::Volumes {
            return match key {
                7 => Ok(Outcome::Job(JobSpec::new(
                    "Prune unused Docker volumes",
                    None,
                    move |_ctx| {
                        let out = docker(&["volume", "prune", "-f"])?;
                        let summary = out
                            .lines()
                            .last()
                            .map(|l| sanitize(l.trim()))
                            .filter(|s| !s.is_empty())
                            .unwrap_or_else(|| "Pruned unused Docker volumes".into());
                        Ok(JobEnd::Done(summary))
                    },
                ))),
                8 => {
                    let Some(Row::Volume(i)) = self.rows.get(idx) else {
                        bail!("no volume selected");
                    };
                    let name = self.volumes[*i].name.clone();
                    let busy = self.items.get(idx).map(|it| it.key.clone());
                    Ok(Outcome::Job(JobSpec::new(
                        format!("Remove volume {}", sanitize(&name)),
                        busy,
                        move |_ctx| {
                            docker(&["volume", "rm", &name])?;
                            Ok(JobEnd::Done(format!("Removed volume {}", sanitize(&name))))
                        },
                    )))
                }
                _ => bail!("F{key} does nothing here"),
            };
        }
        if key == 4 {
            if let Some(Row::Project(p)) = self.rows.get(idx) {
                let m = self.members(p);
                let Some(file) = m.first().and_then(|c| c.compose_file()) else {
                    bail!("no compose file recorded for {}", sanitize(p));
                };
                return Ok(Outcome::RunInTerminal(super::edit_in_terminal(
                    &self.editor,
                    std::path::Path::new(file),
                )));
            }
            let Some(c) = self.container(idx) else {
                bail!("nothing selected");
            };
            // bash where the image has it, sh everywhere else.
            return Ok(Outcome::RunInTerminal(
                TerminalRun::new(
                    format!(
                        "docker exec -it {} sh -c 'command -v bash >/dev/null && exec bash || exec sh'",
                        shell_quote(&c.name)
                    ),
                    "/",
                )
                .full_screen(),
            ));
        }
        let verb = match key {
            5 => Verb::Start,
            6 => Verb::Restart,
            7 => Verb::Stop,
            8 => Verb::Remove,
            _ => bail!("F{key} does nothing here"),
        };
        let Some((mut names, what, busy)) = self.targets(idx) else {
            bail!("nothing selected");
        };
        if verb == Verb::Remove && self.container(idx).is_none_or(Container::running) {
            bail!("{what} is running; F7 stops it first");
        }
        // A project restart or stop acts on the running members; a start on the stopped ones.
        if let Some(Row::Project(p)) = self.rows.get(idx) {
            let want_running = verb != Verb::Start;
            names = self
                .members(p)
                .iter()
                .filter(|c| c.running() == want_running)
                .map(|c| c.name.clone())
                .collect();
        }
        if names.is_empty() {
            bail!("nothing to {} in {what}", verb.word());
        }
        Ok(self.act(verb, names, what, busy))
    }

    fn details(&self, idx: usize) -> Vec<(String, String)> {
        match self.rows.get(idx) {
            Some(Row::Container(i)) => {
                let c = &self.all[*i];
                let mut d = vec![
                    ("Name".into(), sanitize(&c.name)),
                    ("Image".into(), sanitize(&c.image)),
                    ("State".into(), c.state_label()),
                    ("Status".into(), sanitize(&c.status)),
                    ("Ports".into(), sanitize(&c.ports)),
                    ("ID".into(), c.id.chars().take(12).collect()),
                ];
                if !c.project.is_empty() {
                    d.push((
                        "Compose".into(),
                        format!("{} / {}", sanitize(&c.project), sanitize(&c.service)),
                    ));
                }
                d
            }
            Some(Row::Project(p)) => {
                let m = self.members(p);
                let mut d = vec![("Project".into(), sanitize(p))];
                if let Some(c) = m.first() {
                    d.push(("Folder".into(), sanitize(&c.workdir)));
                    d.push(("Compose file".into(), sanitize(&c.config_files)));
                }
                for c in m {
                    d.push((sanitize(&c.service), c.state_label()));
                }
                d
            }
            Some(Row::ImagesFolder) => {
                let total = self.images_total_bytes();
                let dangling = self
                    .images
                    .iter()
                    .filter(|img| img.repo_tag.starts_with("<none>") || img.repo_tag.is_empty())
                    .count();
                let mut d = vec![
                    ("Section".into(), "Docker Images".into()),
                    ("Images".into(), self.images.len().to_string()),
                    ("Dangling".into(), dangling.to_string()),
                    ("Total size".into(), crate::jobs::human_bytes(total)),
                ];
                if let Some((img, sz)) = self
                    .images
                    .iter()
                    .filter_map(|img| parse_docker_size_bytes(&img.size).map(|sz| (img, sz)))
                    .max_by_key(|(_, sz)| *sz)
                {
                    d.push((
                        "Largest".into(),
                        format!(
                            "{} ({})",
                            sanitize(&img.repo_tag),
                            crate::jobs::human_bytes(sz)
                        ),
                    ));
                }
                d
            }
            Some(Row::VolumesFolder) => {
                let mut by_driver: std::collections::BTreeMap<&str, usize> =
                    std::collections::BTreeMap::new();
                for v in &self.volumes {
                    *by_driver.entry(v.driver.as_str()).or_default() += 1;
                }
                let drivers = if by_driver.is_empty() {
                    "—".into()
                } else {
                    by_driver
                        .into_iter()
                        .map(|(drv, n)| format!("{} ({n})", sanitize(drv)))
                        .collect::<Vec<_>>()
                        .join(", ")
                };
                vec![
                    ("Section".into(), "Docker Volumes".into()),
                    ("Volumes".into(), self.volumes.len().to_string()),
                    ("Drivers".into(), drivers),
                ]
            }
            Some(Row::Image(i)) => {
                let img = &self.images[*i];
                vec![
                    ("Image".into(), sanitize(&img.repo_tag)),
                    ("ID".into(), sanitize(&img.id)),
                    ("Size".into(), sanitize(&img.size)),
                    ("Created".into(), sanitize(&img.created)),
                ]
            }
            Some(Row::Volume(i)) => {
                let v = &self.volumes[*i];
                vec![
                    ("Volume".into(), sanitize(&v.name)),
                    ("Driver".into(), sanitize(&v.driver)),
                    ("Mountpoint".into(), sanitize(&v.mountpoint)),
                ]
            }
            _ => vec![],
        }
    }

    /// The expensive facts: restart policy, mounts, health, from `docker inspect`.
    fn extra_details(&self, idx: usize) -> Vec<(String, String)> {
        let Some(c) = self.container(idx) else {
            return vec![];
        };
        let fmt = "Restart\t{{.HostConfig.RestartPolicy.Name}}\n\
                   Created\t{{.Created}}\n\
                   Started\t{{.State.StartedAt}}\n\
                   {{if .State.Health}}Health\t{{.State.Health.Status}}\n{{end}}\
                   {{range .Mounts}}Mount\t{{.Source}} → {{.Destination}}\n{{end}}";
        let text = docker(&["inspect", "-f", fmt, &c.name]).unwrap_or_default();
        text.lines()
            .filter_map(|l| l.split_once('\t'))
            .map(|(k, v)| (k.to_string(), sanitize(v)))
            .collect()
    }

    fn marked_summary(&self, keys: &std::collections::HashSet<String>) -> Option<String> {
        let mut total_bytes = 0u64;
        let mut img_count = 0usize;
        for img in &self.images {
            let k = format!("img:{}:{}", img.id, img.repo_tag);
            if keys.contains(&k) {
                img_count += 1;
                if let Some(b) = parse_docker_size_bytes(&img.size) {
                    total_bytes += b;
                }
            }
        }
        (img_count > 0 && total_bytes > 0).then(|| crate::jobs::human_bytes(total_bytes))
    }

    fn configure(&mut self, config: &crate::config::Config) -> bool {
        self.editor = config.resolved_editor().0;
        false
    }

    fn refresh_every(&self) -> Option<Duration> {
        Some(Duration::from_secs(3))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PS: &str = "aaa111\twhisper\tghcr.io/speaches:cuda\trunning\tUp 41 seconds (healthy)\t127.0.0.1:8010->8000/tcp\tstackchan\twhisper\t/home/d/deploy\t/home/d/deploy/compose.yml\n\
bbb222\tespeak\tstackchan-espeak\texited\tExited (1) 2 hours ago\t\tstackchan\tespeak\t/home/d/deploy\t/home/d/deploy/compose.yml\n\
ccc333\tlonely\tnginx\trunning\tUp 3 hours\t0.0.0.0:80->80/tcp, [::]:80->80/tcp, 443/tcp\t\t\t\t\n";

    #[test]
    fn ps_lines_parse_with_compose_labels() {
        let c = parse_ps(PS);
        assert_eq!(c.len(), 3);
        assert_eq!(c[0].project, "stackchan");
        assert_eq!(c[0].state_label(), "running ✓");
        assert_eq!(c[1].state_label(), "exited (1)");
        assert_eq!(c[1].kind(), ItemKind::Bad, "a non-zero exit is a fault");
        let stopped = |code: &str| Container {
            status: format!("Exited ({code}) 1 minute ago"),
            ..c[1].clone()
        };
        assert_eq!(
            stopped("143").kind(),
            ItemKind::Dim,
            "docker stop is not a fault"
        );
        assert_eq!(
            stopped("137").kind(),
            ItemKind::Warn,
            "killed: timeout or OOM"
        );
        assert_eq!(c[2].project, "");
        assert_eq!(short_ports(&c[2].ports), "80, 443");
    }

    #[test]
    fn stats_keep_the_used_half_of_memory() {
        let s = parse_stats("aaa111\t1.50%\t140.5MiB / 30.92GiB\n");
        assert_eq!(s["aaa111"].cpu, "1.50%");
        assert_eq!(s["aaa111"].mem, "140.5MiB");
    }

    fn st(running: bool, started: &str) -> (bool, String) {
        (running, started.to_string())
    }

    #[test]
    fn a_restart_counts_only_if_it_started_anew() {
        let names = vec!["x".to_string()];
        let before = HashMap::from([("x".to_string(), st(true, "T1"))]);
        let same = HashMap::from([("x".to_string(), st(true, "T1"))]);
        let moved = HashMap::from([("x".to_string(), st(true, "T2"))]);
        assert!(
            judge("restart", &names, &before, &same).is_err(),
            "running is not proof"
        );
        assert!(judge("restart", &names, &before, &moved).is_ok());
        assert!(judge("rm", &names, &before, &HashMap::new()).is_ok());
        assert!(judge("rm", &names, &before, &same).is_err());
        let stopped = HashMap::from([("x".to_string(), st(false, "T1"))]);
        assert!(judge("stop", &names, &before, &stopped).is_ok());
        assert!(judge("start", &names, &before, &stopped).is_err());
    }

    fn offline(ps: &str) -> ContainersProvider {
        let mut p = ContainersProvider {
            all: parse_ps(ps),
            images: parse_images("nginx\tlatest\tabc1234567890\t187MB\t2 days ago\n"),
            volumes: parse_volumes("pgdata\tlocal\t/var/lib/docker/volumes/pgdata/_data\n"),
            view: ContainerView::Top,
            rows: vec![],
            items: vec![],
            usage: Arc::default(),
            stats_busy: Arc::default(),
            stats_at: None,
            pending: None,
            loaded: true,
            last_error: None,
            editor: "vi".into(),
        };
        p.all.sort_by(|a, b| a.name.cmp(&b.name));
        p.build();
        p
    }

    #[test]
    fn projects_are_folders_and_keys_follow_the_row() {
        let mut p = offline(PS);
        let names: Vec<&str> = p.items.iter().map(|i| i.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "░▒▓ Compose ▓▒░",
                "stackchan/",
                "░▒▓ Containers ▓▒░",
                "lonely",
                "░▒▓ Storage ▓▒░",
                "images/",
                "volumes/",
            ]
        );
        assert_eq!(p.items[1].cols[0], "1/2 up");
        assert!(
            p.action(8, 1).unwrap().withheld.is_some(),
            "no rm on a project"
        );
        assert!(
            p.action(8, 3).unwrap().withheld.is_some(),
            "no rm while running"
        );
        assert!(
            p.action(5, 3).unwrap().withheld.is_some(),
            "no start when running"
        );
        // Into the project.
        assert!(matches!(p.activate(1).unwrap(), Nav::Moved(1)));
        let names: Vec<&str> = p.items.iter().map(|i| i.name.as_str()).collect();
        assert_eq!(names, ["..", "espeak", "whisper"]);
        assert!(
            p.action(4, 1).unwrap().withheld.is_some(),
            "no shell in a stopped one"
        );
        assert!(
            p.action(8, 1).unwrap().withheld.is_none(),
            "rm a stopped one"
        );
        assert_eq!(p.action(4, 2).unwrap().label, "Shell");
        // Back lands on the project row.
        assert!(matches!(p.back().unwrap(), Nav::Moved(1)));

        // Enter images/ -> lists images, F7 Prune and F8 Remove are destructive, Back returns.
        assert!(matches!(p.activate(5).unwrap(), Nav::Moved(1)));
        assert_eq!(p.items[1].name, "nginx:latest");
        assert_eq!(p.action(7, 1).unwrap().verb, crate::provider::Verb::Destructive);
        assert_eq!(p.action(8, 1).unwrap().verb, crate::provider::Verb::Destructive);
        assert!(matches!(p.back().unwrap(), Nav::Moved(5)));

        // Enter volumes/ -> lists volumes, Back returns.
        assert!(matches!(p.activate(6).unwrap(), Nav::Moved(1)));
        assert_eq!(p.items[1].name, "pgdata");
        assert_eq!(p.action(7, 1).unwrap().verb, crate::provider::Verb::Destructive);
        assert!(matches!(p.back().unwrap(), Nav::Moved(6)));
    }

    #[test]
    fn json_ps_resists_newline_tab_label_injection_and_validates_compose_file() {
        let dir = tempfile::tempdir().unwrap();
        let good_yml = dir.path().join("docker-compose.yml");
        std::fs::write(&good_yml, "services: {}\n").unwrap();
        let link_yml = dir.path().join("link.yml");
        std::os::unix::fs::symlink(&good_yml, &link_yml).unwrap();

        let row = serde_json::json!({
            "id": "aaa",
            "name": "web",
            "image": "nginx",
            "state": "running",
            "status": "Up 1m",
            "ports": "",
            "project": "evil\tproject\ninjected",
            "service": "web",
            "workdir": dir.path().display().to_string(),
            "config_files": format!("/etc/passwd,relative.yml,{},{}", link_yml.display(), good_yml.display()),
        });
        let parsed = parse_ps(&row.to_string());
        assert_eq!(parsed.len(), 1, "embedded newline/tab must not forge a 2nd row");
        assert_eq!(parsed[0].compose_file(), Some(good_yml.to_str().unwrap()));
    }

    #[test]
    fn parses_docker_sizes_and_summarizes_image_folders_and_marks() {
        assert_eq!(parse_docker_size_bytes("512B"), Some(512));
        assert_eq!(parse_docker_size_bytes("1.5GB"), Some(1_500_000_000));
        assert_eq!(parse_docker_size_bytes("2GiB"), Some(2 * 1024 * 1024 * 1024));
        assert_eq!(parse_docker_size_bytes("nope"), None);

        let mut p = ContainersProvider::new().unwrap();
        p.images = vec![
            DockerImage {
                repo_tag: "nginx:latest".into(),
                id: "111".into(),
                size: "1GB".into(),
                created: "2d ago".into(),
            },
            DockerImage {
                repo_tag: "<none>:<none>".into(),
                id: "222".into(),
                size: "500MB".into(),
                created: "5d ago".into(),
            },
        ];
        p.volumes = vec![DockerVolume {
            name: "pgdata".into(),
            driver: "local".into(),
            mountpoint: "/var/lib/docker/volumes/pgdata/_data".into(),
        }];
        p.rows = vec![Row::ImagesFolder, Row::VolumesFolder];

        let img_details = p.details(0);
        assert!(img_details.iter().any(|(k, v)| k == "Images" && v == "2"));
        assert!(img_details.iter().any(|(k, v)| k == "Dangling" && v == "1"));
        assert!(
            img_details
                .iter()
                .any(|(k, v)| k == "Total size" && v == &crate::jobs::human_bytes(1_500_000_000))
        );

        let vol_details = p.details(1);
        assert!(vol_details.iter().any(|(k, v)| k == "Volumes" && v == "1"));
        assert!(vol_details.iter().any(|(k, v)| k == "Drivers" && v == "local (1)"));

        let mut keys = std::collections::HashSet::new();
        keys.insert("img:111:nginx:latest".to_string());
        keys.insert("img:222:<none>:<none>".to_string());
        assert_eq!(
            p.marked_summary(&keys),
            Some(crate::jobs::human_bytes(1_500_000_000))
        );

        // Verify Images view groups into Local & Hub, Registry, and Dangling headers.
        p.images.push(DockerImage {
            repo_tag: "ghcr.io/org/app:v1".into(),
            id: "333".into(),
            size: "250MB".into(),
            created: "1d ago".into(),
        });
        p.view = ContainerView::Images;
        p.build();
        let headers: Vec<&str> = p
            .items
            .iter()
            .filter(|i| i.kind == ItemKind::Header)
            .map(|i| i.name.as_str())
            .collect();
        assert_eq!(headers.len(), 3, "{headers:?}");
        assert!(headers[0].contains("Local & Hub"), "{headers:?}");
        assert!(headers[1].contains("Registry"), "{headers:?}");
        assert!(headers[2].contains("Dangling"), "{headers:?}");
    }
}
