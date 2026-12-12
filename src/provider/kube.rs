//! Kubernetes provider (`F2 Source` -> `Kubernetes`).
//!
//! 4-level Norton Commander hierarchy (`Enter` drills in, `Backspace` goes back):
//!   Contexts -> Namespaces -> Workloads (Deployments / StatefulSets / DaemonSets) -> Pods
//!
//! Follows the rules in `docs/research.md`:
//! - Uses `kubectl` directly so KUBECONFIG merge order matches kubectl (first file wins).
//! - 5 s timeout on every API call so an unreachable cluster never hangs the TUI.
//! - Uses actual `spec.selector.matchLabels` to find a workload's pods (never guesses `app=<name>`).
//! - Every mutating verb (Scale, Rollout Restart, Delete Pod, Scale 0) verifies the resulting
//!   cluster state afterwards instead of trusting exit code 0.

use std::collections::BTreeMap;
use std::process::Command;
use std::sync::mpsc;
use std::time::Duration;

use anyhow::{Result, bail};
use chrono::{DateTime, Utc};
use ratatui::layout::Constraint;
use serde_json::Value;

use super::{
    ActionCtx, ActionDef, Column, Item, ItemKind, LISTING_CAP, Nav, Outcome, Provider, Source,
    TerminalRun, sanitize, shell_quote,
};
use crate::caps::output_within;
use crate::jobs::{JobEnd, JobSpec};

const KUBECTL_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KubeContext {
    pub name: String,
    pub cluster: String,
    pub user: String,
    pub namespace: String,
    pub is_current: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KubeNamespace {
    pub name: String,
    pub status: String,
    pub age: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WorkloadKind {
    Deployment,
    StatefulSet,
    DaemonSet,
}

impl WorkloadKind {
    pub fn kubectl_resource(self) -> &'static str {
        match self {
            Self::Deployment => "deployment",
            Self::StatefulSet => "statefulset",
            Self::DaemonSet => "daemonset",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Deployment => "Deployment",
            Self::StatefulSet => "StatefulSet",
            Self::DaemonSet => "DaemonSet",
        }
    }

    pub fn scalable(self) -> bool {
        matches!(self, Self::Deployment | Self::StatefulSet)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KubeWorkload {
    pub kind: WorkloadKind,
    pub name: String,
    pub namespace: String,
    pub ready: u32,
    pub desired: u32,
    pub updated: u32,
    pub available: u32,
    pub generation: u64,
    pub selector: String,
    pub images: Vec<String>,
    pub strategy: String,
    pub age: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KubePod {
    pub name: String,
    pub namespace: String,
    pub ready: u32,
    pub total: u32,
    pub status: String,
    pub restarts: u32,
    pub node: String,
    pub pod_ip: String,
    pub images: Vec<String>,
    pub requests: String,
    pub limits: String,
    pub age: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KubeEvent {
    pub kind: String,
    pub reason: String,
    pub message: String,
    pub count: u32,
    pub age: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KubeService {
    pub name: String,
    pub namespace: String,
    pub svc_type: String,
    pub cluster_ip: String,
    pub ports: String,
    pub age: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KubeIngress {
    pub name: String,
    pub namespace: String,
    pub hosts: String,
    pub class_name: String,
    pub age: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KubeConfigMap {
    pub name: String,
    pub namespace: String,
    pub data_keys: usize,
    pub age: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KubeCronJob {
    pub name: String,
    pub namespace: String,
    pub schedule: String,
    pub suspend: bool,
    pub active: usize,
    pub age: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum View {
    Contexts,
    Namespaces {
        context: String,
    },
    Workloads {
        context: String,
        namespace: String,
        all_pods: bool,
    },
    Pods {
        context: String,
        namespace: String,
        owner_kind: WorkloadKind,
        owner_name: String,
        selector: String,
    },
}

enum Row {
    Up,
    Header,
    Loading,
    Context(KubeContext),
    Namespace(KubeNamespace),
    Workload(KubeWorkload),
    Pod(KubePod),
    CronJob(KubeCronJob),
    Service(KubeService),
    Ingress(KubeIngress),
    ConfigMap(KubeConfigMap),
}

struct FetchResult {
    generation: u64,
    resolved_view: Option<View>,
    rows: Vec<Row>,
    items: Vec<Item>,
    error: Option<String>,
}

pub struct KubeProvider {
    view: View,
    /// True only while initial `kubectl config current-context` lookup is still in flight.
    booting: bool,
    rows: Vec<Row>,
    items: Vec<Item>,
    last_error: Option<String>,
    /// Incremented on every view change so stale background fetches are discarded.
    generation: u64,
    /// Active background kubectl fetch (generation + channel receiver).
    pending: Option<(u64, mpsc::Receiver<FetchResult>)>,
}

fn kubectl(args: &[&str]) -> Result<String> {
    let mut cmd = Command::new("kubectl");
    cmd.args(args);
    let out = output_within(&mut cmd, KUBECTL_TIMEOUT)?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let first = stderr
            .lines()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("kubectl failed")
            .trim();
        bail!("{}", sanitize(first));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Cluster API call with an explicit `--request-timeout=4s` so unreachable/WSL clusters
/// fail fast inside kubectl before the outer 5 s process kill guard fires.
fn kubectl_api(args: &[&str]) -> Result<String> {
    let mut full = Vec::with_capacity(args.len() + 1);
    full.push("--request-timeout=4s");
    full.extend_from_slice(args);
    kubectl(&full)
}

fn format_age(iso: Option<&str>) -> String {
    let Some(raw) = iso else {
        return "—".into();
    };
    let Ok(ts) = DateTime::parse_from_rfc3339(raw) else {
        return "—".into();
    };
    let secs = (Utc::now() - ts.with_timezone(&Utc)).num_seconds().max(0) as u64;
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m", secs / 60)
    } else if secs < 86_400 {
        format!("{}h", secs / 3600)
    } else {
        format!("{}d", secs / 86_400)
    }
}

/// Format `spec.selector.matchLabels` deterministically as `k1=v1,k2=v2`.
pub fn format_label_selector(val: &Value) -> String {
    let Some(map) = val.as_object() else {
        return String::new();
    };
    let sorted: BTreeMap<&str, &str> = map
        .iter()
        .filter_map(|(k, v)| Some((k.as_str(), v.as_str()?)))
        .collect();
    sorted
        .into_iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join(",")
}

/// Parse `kubectl config view -o json` (exact kubectl merge order).
pub fn parse_contexts_json(text: &str) -> Result<(Vec<KubeContext>, Option<String>)> {
    let v: Value = serde_json::from_str(text)?;
    let current = v
        .get("current-context")
        .and_then(|s| s.as_str())
        .filter(|s| !s.is_empty())
        .map(sanitize);
    let mut out = Vec::new();
    if let Some(arr) = v.get("contexts").and_then(|c| c.as_array()) {
        for entry in arr.iter().take(LISTING_CAP) {
            let Some(name) = entry.get("name").and_then(|s| s.as_str()) else {
                continue;
            };
            let ctx = entry.get("context");
            let cluster = ctx
                .and_then(|c| c.get("cluster"))
                .and_then(|s| s.as_str())
                .unwrap_or("—");
            let user = ctx
                .and_then(|c| c.get("user"))
                .and_then(|s| s.as_str())
                .unwrap_or("—");
            let namespace = ctx
                .and_then(|c| c.get("namespace"))
                .and_then(|s| s.as_str())
                .filter(|s| !s.is_empty())
                .unwrap_or("default");
            let clean_name = sanitize(name);
            let is_current = current.as_deref() == Some(clean_name.as_str());
            out.push(KubeContext {
                name: clean_name,
                cluster: sanitize(cluster),
                user: sanitize(user),
                namespace: sanitize(namespace),
                is_current,
            });
        }
    }
    out.sort_by(|a, b| {
        b.is_current
            .cmp(&a.is_current)
            .then_with(|| a.name.cmp(&b.name))
    });
    Ok((out, current))
}

/// Parse `kubectl get namespaces -o json`.
pub fn parse_namespaces_json(text: &str) -> Result<Vec<KubeNamespace>> {
    let v: Value = serde_json::from_str(text)?;
    let mut out = Vec::new();
    if let Some(arr) = v.get("items").and_then(|i| i.as_array()) {
        for item in arr.iter().take(LISTING_CAP) {
            let Some(name) = item.pointer("/metadata/name").and_then(|s| s.as_str()) else {
                continue;
            };
            let status = item
                .pointer("/status/phase")
                .and_then(|s| s.as_str())
                .unwrap_or("Active");
            let age = format_age(
                item.pointer("/metadata/creationTimestamp")
                    .and_then(|s| s.as_str()),
            );
            out.push(KubeNamespace {
                name: sanitize(name),
                status: sanitize(status),
                age,
            });
        }
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(out)
}

/// Parse a single workload JSON object (`Deployment`, `StatefulSet`, or `DaemonSet`).
fn parse_workload_item(item: &Value, kind: WorkloadKind) -> Option<KubeWorkload> {
    let name = item.pointer("/metadata/name").and_then(|s| s.as_str())?;
    let namespace = item
        .pointer("/metadata/namespace")
        .and_then(|s| s.as_str())
        .unwrap_or("default");
    let generation = item
        .pointer("/metadata/generation")
        .and_then(|n| n.as_u64())
        .unwrap_or(0);
    let age = format_age(
        item.pointer("/metadata/creationTimestamp")
            .and_then(|s| s.as_str()),
    );
    let selector = item
        .pointer("/spec/selector/matchLabels")
        .map(format_label_selector)
        .unwrap_or_default();
    let images: Vec<String> = item
        .pointer("/spec/template/spec/containers")
        .and_then(|c| c.as_array())
        .map(|cs| {
            cs.iter()
                .filter_map(|c| c.get("image").and_then(|s| s.as_str()).map(sanitize))
                .collect()
        })
        .unwrap_or_default();

    let (desired, ready, updated, available, strategy) = match kind {
        WorkloadKind::Deployment => (
            item.pointer("/spec/replicas")
                .and_then(|n| n.as_u64())
                .unwrap_or(1) as u32,
            item.pointer("/status/readyReplicas")
                .and_then(|n| n.as_u64())
                .unwrap_or(0) as u32,
            item.pointer("/status/updatedReplicas")
                .and_then(|n| n.as_u64())
                .unwrap_or(0) as u32,
            item.pointer("/status/availableReplicas")
                .and_then(|n| n.as_u64())
                .unwrap_or(0) as u32,
            item.pointer("/spec/strategy/type")
                .and_then(|s| s.as_str())
                .unwrap_or("RollingUpdate")
                .to_string(),
        ),
        WorkloadKind::StatefulSet => (
            item.pointer("/spec/replicas")
                .and_then(|n| n.as_u64())
                .unwrap_or(1) as u32,
            item.pointer("/status/readyReplicas")
                .and_then(|n| n.as_u64())
                .unwrap_or(0) as u32,
            item.pointer("/status/updatedReplicas")
                .and_then(|n| n.as_u64())
                .unwrap_or(0) as u32,
            item.pointer("/status/availableReplicas")
                .and_then(|n| n.as_u64())
                .unwrap_or(0) as u32,
            item.pointer("/spec/updateStrategy/type")
                .and_then(|s| s.as_str())
                .unwrap_or("RollingUpdate")
                .to_string(),
        ),
        WorkloadKind::DaemonSet => (
            item.pointer("/status/desiredNumberScheduled")
                .and_then(|n| n.as_u64())
                .unwrap_or(0) as u32,
            item.pointer("/status/numberReady")
                .and_then(|n| n.as_u64())
                .unwrap_or(0) as u32,
            item.pointer("/status/updatedNumberScheduled")
                .and_then(|n| n.as_u64())
                .unwrap_or(0) as u32,
            item.pointer("/status/numberAvailable")
                .and_then(|n| n.as_u64())
                .unwrap_or(0) as u32,
            item.pointer("/spec/updateStrategy/type")
                .and_then(|s| s.as_str())
                .unwrap_or("RollingUpdate")
                .to_string(),
        ),
    };
    Some(KubeWorkload {
        kind,
        name: sanitize(name),
        namespace: sanitize(namespace),
        ready,
        desired,
        updated,
        available,
        generation,
        selector,
        images,
        strategy: sanitize(&strategy),
        age,
    })
}

/// Parse `kubectl get deployments|statefulsets|daemonsets -o json`.
pub fn parse_workloads_json(text: &str, kind: WorkloadKind) -> Result<Vec<KubeWorkload>> {
    let v: Value = serde_json::from_str(text)?;
    let mut out = Vec::new();
    if let Some(arr) = v.get("items").and_then(|i| i.as_array()) {
        for item in arr.iter().take(LISTING_CAP) {
            if let Some(w) = parse_workload_item(item, kind) {
                out.push(w);
            }
        }
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(out)
}

/// Parse a combined `kubectl get deployments,statefulsets,daemonsets -o json` response in one call.
fn parse_mixed_workloads_json(
    text: &str,
) -> Result<(Vec<KubeWorkload>, Vec<KubeWorkload>, Vec<KubeWorkload>)> {
    let v: Value = serde_json::from_str(text)?;
    let mut deps = Vec::new();
    let mut sts = Vec::new();
    let mut ds = Vec::new();
    if let Some(arr) = v.get("items").and_then(|i| i.as_array()) {
        for item in arr.iter().take(LISTING_CAP) {
            let kind = match item.get("kind").and_then(|k| k.as_str()) {
                Some("Deployment") => WorkloadKind::Deployment,
                Some("StatefulSet") => WorkloadKind::StatefulSet,
                Some("DaemonSet") => WorkloadKind::DaemonSet,
                _ => continue,
            };
            if let Some(w) = parse_workload_item(item, kind) {
                match kind {
                    WorkloadKind::Deployment => deps.push(w),
                    WorkloadKind::StatefulSet => sts.push(w),
                    WorkloadKind::DaemonSet => ds.push(w),
                }
            }
        }
    }
    deps.sort_by(|a, b| a.name.cmp(&b.name));
    sts.sort_by(|a, b| a.name.cmp(&b.name));
    ds.sort_by(|a, b| a.name.cmp(&b.name));
    Ok((deps, sts, ds))
}

fn summarize_resources(containers: &[Value], field: &str) -> String {
    let mut parts = Vec::new();
    for c in containers {
        let Some(obj) = c
            .pointer(&format!("/resources/{field}"))
            .and_then(|v| v.as_object())
        else {
            continue;
        };
        let cpu = obj.get("cpu").and_then(|v| v.as_str());
        let mem = obj.get("memory").and_then(|v| v.as_str());
        match (cpu, mem) {
            (Some(c), Some(m)) => parts.push(format!("{c} / {m}")),
            (Some(c), None) => parts.push(format!("{c} cpu")),
            (None, Some(m)) => parts.push(format!("{m} mem")),
            (None, None) => {}
        }
    }
    if parts.is_empty() {
        "—".into()
    } else {
        sanitize(&parts.join(", "))
    }
}

/// Parse `kubectl get pods -o json`.
pub fn parse_pods_json(text: &str) -> Result<Vec<KubePod>> {
    let v: Value = serde_json::from_str(text)?;
    let mut out = Vec::new();
    if let Some(arr) = v.get("items").and_then(|i| i.as_array()) {
        for item in arr.iter().take(LISTING_CAP) {
            let Some(name) = item.pointer("/metadata/name").and_then(|s| s.as_str()) else {
                continue;
            };
            let namespace = item
                .pointer("/metadata/namespace")
                .and_then(|s| s.as_str())
                .unwrap_or("default");
            let age = format_age(
                item.pointer("/metadata/creationTimestamp")
                    .and_then(|s| s.as_str()),
            );
            let phase = item
                .pointer("/status/phase")
                .and_then(|s| s.as_str())
                .unwrap_or("Unknown");
            let deleting = item.pointer("/metadata/deletionTimestamp").is_some();
            let node = item
                .pointer("/spec/nodeName")
                .and_then(|s| s.as_str())
                .unwrap_or("—");
            let pod_ip = item
                .pointer("/status/podIP")
                .and_then(|s| s.as_str())
                .unwrap_or("—");
            let containers = item
                .pointer("/spec/containers")
                .and_then(|c| c.as_array())
                .cloned()
                .unwrap_or_default();
            let total = containers.len() as u32;
            let images: Vec<String> = containers
                .iter()
                .filter_map(|c| c.get("image").and_then(|s| s.as_str()).map(sanitize))
                .collect();
            let requests = summarize_resources(&containers, "requests");
            let limits = summarize_resources(&containers, "limits");

            let mut ready = 0u32;
            let mut restarts = 0u32;
            let mut container_reason: Option<String> = None;
            if let Some(statuses) = item
                .pointer("/status/containerStatuses")
                .and_then(|c| c.as_array())
            {
                for cs in statuses {
                    if cs.get("ready").and_then(|b| b.as_bool()).unwrap_or(false) {
                        ready += 1;
                    }
                    restarts = restarts.saturating_add(
                        cs.get("restartCount").and_then(|n| n.as_u64()).unwrap_or(0) as u32,
                    );
                    if let Some(r) = cs.pointer("/state/waiting/reason").and_then(|s| s.as_str()) {
                        container_reason = Some(r.to_string());
                    } else if let Some(r) = cs
                        .pointer("/state/terminated/reason")
                        .and_then(|s| s.as_str())
                        && r != "Completed"
                    {
                        container_reason = Some(r.to_string());
                    }
                }
            }

            let status = if deleting {
                "Terminating".into()
            } else if let Some(reason) = container_reason {
                sanitize(&reason)
            } else {
                sanitize(phase)
            };

            out.push(KubePod {
                name: sanitize(name),
                namespace: sanitize(namespace),
                ready,
                total,
                status,
                restarts,
                node: sanitize(node),
                pod_ip: sanitize(pod_ip),
                images,
                requests,
                limits,
                age,
            });
        }
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(out)
}

/// Parse `kubectl get events -o json` (most recent first).
pub fn parse_events_json(text: &str) -> Result<Vec<KubeEvent>> {
    let v: Value = serde_json::from_str(text)?;
    let mut out = Vec::new();
    if let Some(arr) = v.get("items").and_then(|i| i.as_array()) {
        for item in arr.iter().rev().take(25) {
            let kind = item
                .get("type")
                .and_then(|s| s.as_str())
                .unwrap_or("Normal");
            let reason = item.get("reason").and_then(|s| s.as_str()).unwrap_or("—");
            let message = item.get("message").and_then(|s| s.as_str()).unwrap_or("");
            let count = item.get("count").and_then(|n| n.as_u64()).unwrap_or(1) as u32;
            let age = format_age(
                item.get("lastTimestamp")
                    .or_else(|| item.get("eventTime"))
                    .or_else(|| item.pointer("/metadata/creationTimestamp"))
                    .and_then(|s| s.as_str()),
            );
            out.push(KubeEvent {
                kind: sanitize(kind),
                reason: sanitize(reason),
                message: sanitize(message),
                count,
                age,
            });
        }
    }
    Ok(out)
}

fn short_image(img: &str) -> String {
    img.rsplit('/').next().unwrap_or(img).to_string()
}

fn header_item(key: &str, title: &str) -> Item {
    Item {
        key: format!("hdr:{key}"),
        name: format!("░▒▓ {title} ▓▒░"),
        cols: vec![String::new(), String::new(), String::new()],
        kind: ItemKind::Header,
    }
}

fn up_item(dest: &str) -> Item {
    Item {
        key: "..".into(),
        name: "..".into(),
        cols: vec![format!("↑ {dest}"), String::new(), String::new()],
        kind: ItemKind::Up,
    }
}

fn loading_item(label: &str) -> Item {
    Item {
        key: "loading".into(),
        name: label.into(),
        cols: vec!["fetching…".into(), String::new(), String::new()],
        kind: ItemKind::Dim,
    }
}

/// Fetch all rows and items for `view` on a background worker thread.
fn fetch_view_data(view: &View) -> (Vec<Row>, Vec<Item>, Option<String>) {
    let mut rows = Vec::new();
    let mut items = Vec::new();

    let res: Result<()> = (|| match view {
        View::Contexts => {
            let raw = kubectl(&["config", "view", "-o", "json"])?;
            let (ctxs, _) = parse_contexts_json(&raw)?;
            for c in ctxs {
                let state = if c.is_current { "current" } else { "" };
                let kind = if c.is_current {
                    ItemKind::Ok
                } else {
                    ItemKind::Dir
                };
                items.push(Item {
                    key: format!("ctx:{}", c.name),
                    name: c.name.clone(),
                    cols: vec![c.cluster.clone(), c.namespace.clone(), state.into()],
                    kind,
                });
                rows.push(Row::Context(c));
            }
            Ok(())
        }
        View::Namespaces { context } => {
            rows.push(Row::Up);
            items.push(up_item("contexts"));
            let raw = kubectl_api(&["--context", context, "get", "namespaces", "-o", "json"])?;
            for ns in parse_namespaces_json(&raw)? {
                let kind = if ns.status == "Active" {
                    ItemKind::Dir
                } else {
                    ItemKind::Warn
                };
                items.push(Item {
                    key: format!("ns:{}", ns.name),
                    name: ns.name.clone(),
                    cols: vec![ns.status.clone(), ns.age.clone(), String::new()],
                    kind,
                });
                rows.push(Row::Namespace(ns));
            }
            Ok(())
        }
        View::Workloads {
            context,
            namespace,
            all_pods,
        } => {
            rows.push(Row::Up);
            items.push(up_item("namespaces"));
            if *all_pods {
                let raw = kubectl_api(&[
                    "--context",
                    context,
                    "-n",
                    namespace,
                    "get",
                    "pods",
                    "-o",
                    "json",
                ])?;
                let pods = parse_pods_json(&raw)?;
                if !pods.is_empty() {
                    rows.push(Row::Header);
                    items.push(header_item("pods", "Pods"));
                    KubeProvider::push_pod_rows(&mut rows, &mut items, pods);
                }
            } else {
                // Run primary workloads and secondary RBAC-tolerant resources in parallel
                // so entering a namespace takes 1 round-trip instead of 2.
                let (primary_res, secondary_res) = std::thread::scope(|s| {
                    let h1 = s.spawn(|| {
                        kubectl_api(&[
                            "--context",
                            context,
                            "-n",
                            namespace,
                            "get",
                            "deployments,statefulsets,daemonsets",
                            "-o",
                            "json",
                        ])
                    });
                    let h2 = s.spawn(|| {
                        kubectl_api(&[
                            "--context",
                            context,
                            "-n",
                            namespace,
                            "get",
                            "cronjobs,services,ingresses,configmaps",
                            "-o",
                            "json",
                        ])
                    });
                    (
                        h1.join()
                            .unwrap_or_else(|_| Err(anyhow::anyhow!("kubectl worker panicked"))),
                        h2.join()
                            .unwrap_or_else(|_| Err(anyhow::anyhow!("kubectl worker panicked"))),
                    )
                });
                let raw = primary_res?;
                let (deps, sts, ds) = parse_mixed_workloads_json(&raw)?;
                KubeProvider::push_workload_section(
                    &mut rows,
                    &mut items,
                    "deploy",
                    "Deployments",
                    deps,
                );
                KubeProvider::push_workload_section(&mut rows, &mut items, "sts", "StatefulSets", sts);
                KubeProvider::push_workload_section(&mut rows, &mut items, "ds", "DaemonSets", ds);
                if let Ok(extra_raw) = secondary_res {
                    let (cjs, svcs, ings, cms) = parse_secondary_resources_json(&extra_raw);
                    if !cjs.is_empty() {
                        rows.push(Row::Header);
                        items.push(header_item("cronjobs", "CronJobs"));
                        for cj in cjs {
                            let state = if cj.suspend {
                                "suspended".into()
                            } else {
                                format!("{} act", cj.active)
                            };
                            items.push(Item {
                                key: format!("cj:{}", cj.name),
                                name: cj.name.clone(),
                                cols: vec![state, cj.schedule.clone(), cj.age.clone()],
                                kind: if cj.suspend {
                                    ItemKind::Dim
                                } else {
                                    ItemKind::File
                                },
                            });
                            rows.push(Row::CronJob(cj));
                        }
                    }
                    if !svcs.is_empty() {
                        rows.push(Row::Header);
                        items.push(header_item("services", "Services"));
                        for s in svcs {
                            items.push(Item {
                                key: format!("svc:{}", s.name),
                                name: s.name.clone(),
                                cols: vec![s.svc_type.clone(), s.ports.clone(), s.age.clone()],
                                kind: ItemKind::File,
                            });
                            rows.push(Row::Service(s));
                        }
                    }
                    if !ings.is_empty() {
                        rows.push(Row::Header);
                        items.push(header_item("ingresses", "Ingresses"));
                        for ing in ings {
                            items.push(Item {
                                key: format!("ing:{}", ing.name),
                                name: ing.name.clone(),
                                cols: vec![
                                    ing.class_name.clone(),
                                    ing.hosts.clone(),
                                    ing.age.clone(),
                                ],
                                kind: ItemKind::Link,
                            });
                            rows.push(Row::Ingress(ing));
                        }
                    }
                    if !cms.is_empty() {
                        rows.push(Row::Header);
                        items.push(header_item("configmaps", "ConfigMaps"));
                        for cm in cms {
                            items.push(Item {
                                key: format!("cm:{}", cm.name),
                                name: cm.name.clone(),
                                cols: vec![
                                    format!("{} keys", cm.data_keys),
                                    "ConfigMap".into(),
                                    cm.age.clone(),
                                ],
                                kind: ItemKind::Dim,
                            });
                            rows.push(Row::ConfigMap(cm));
                        }
                    }
                }
            }
            Ok(())
        }
        View::Pods {
            context,
            namespace,
            selector,
            ..
        } => {
            rows.push(Row::Up);
            items.push(up_item("workloads"));
            let raw = if selector.is_empty() {
                kubectl_api(&[
                    "--context",
                    context,
                    "-n",
                    namespace,
                    "get",
                    "pods",
                    "-o",
                    "json",
                ])?
            } else {
                kubectl_api(&[
                    "--context",
                    context,
                    "-n",
                    namespace,
                    "get",
                    "pods",
                    "-l",
                    selector,
                    "-o",
                    "json",
                ])?
            };
            KubeProvider::push_pod_rows(&mut rows, &mut items, parse_pods_json(&raw)?);
            Ok(())
        }
    })();

    let err = res.err().map(|e| e.to_string());
    (rows, items, err)
}

impl KubeProvider {
    pub fn new() -> Result<Self> {
        let mut p = Self {
            view: View::Contexts,
            booting: true,
            rows: vec![Row::Loading],
            items: vec![loading_item("Loading Kubernetes…")],
            last_error: None,
            generation: 1,
            pending: None,
        };
        p.spawn_fetch(true);
        Ok(p)
    }

    #[cfg(test)]
    fn from_mock(view: View, rows: Vec<Row>, items: Vec<Item>) -> Self {
        Self {
            view,
            booting: false,
            rows,
            items,
            last_error: None,
            generation: 1,
            pending: None,
        }
    }

    fn skeleton_for_view(view: &View) -> (Vec<Row>, Vec<Item>) {
        match view {
            View::Contexts => (
                vec![Row::Loading],
                vec![loading_item("Loading contexts…")],
            ),
            View::Namespaces { context } => (
                vec![Row::Up, Row::Loading],
                vec![
                    up_item("contexts"),
                    loading_item(&format!("Loading namespaces ({context})…")),
                ],
            ),
            View::Workloads {
                namespace,
                all_pods,
                ..
            } => (
                vec![Row::Up, Row::Loading],
                vec![
                    up_item("namespaces"),
                    loading_item(&format!(
                        "Loading {} ({namespace})…",
                        if *all_pods { "pods" } else { "workloads" }
                    )),
                ],
            ),
            View::Pods { owner_name, .. } => (
                vec![Row::Up, Row::Loading],
                vec![
                    up_item("workloads"),
                    loading_item(&format!("Loading pods ({owner_name})…")),
                ],
            ),
        }
    }

    fn spawn_fetch(&mut self, resolve_initial: bool) {
        let generation = self.generation;
        let view = self.view.clone();
        let (tx, rx) = mpsc::channel();
        self.pending = Some((generation, rx));
        std::thread::spawn(move || {
            let (target_view, resolved_view) = if resolve_initial {
                let v = match kubectl(&["config", "current-context"]) {
                    Ok(cur) if !cur.trim().is_empty() => View::Namespaces {
                        context: sanitize(cur.trim()),
                    },
                    _ => View::Contexts,
                };
                (v.clone(), Some(v))
            } else {
                (view, None)
            };
            let (rows, items, error) = fetch_view_data(&target_view);
            let _ = tx.send(FetchResult {
                generation,
                resolved_view,
                rows,
                items,
                error,
            });
        });
    }

    fn begin_view_change(&mut self, next: View) {
        self.view = next;
        self.booting = false;
        self.generation = self.generation.wrapping_add(1);
        self.last_error = None;
        let (rows, items) = Self::skeleton_for_view(&self.view);
        self.rows = rows;
        self.items = items;
        self.spawn_fetch(false);
    }

    fn current_context(&self) -> Option<&str> {
        match &self.view {
            View::Contexts => None,
            View::Namespaces { context }
            | View::Workloads { context, .. }
            | View::Pods { context, .. } => Some(context.as_str()),
        }
    }

    fn current_namespace(&self) -> Option<&str> {
        match &self.view {
            View::Contexts | View::Namespaces { .. } => None,
            View::Workloads { namespace, .. } | View::Pods { namespace, .. } => {
                Some(namespace.as_str())
            }
        }
    }

    fn push_workload_section(
        rows: &mut Vec<Row>,
        items: &mut Vec<Item>,
        key: &str,
        title: &str,
        list: Vec<KubeWorkload>,
    ) {
        if list.is_empty() {
            return;
        }
        rows.push(Row::Header);
        items.push(header_item(key, title));
        for w in list {
            let replicas = format!("{}/{}", w.ready, w.desired);
            let kind = if w.desired == 0 {
                ItemKind::Dim
            } else if w.ready == w.desired {
                ItemKind::Ok
            } else if w.ready == 0 {
                ItemKind::Bad
            } else {
                ItemKind::Warn
            };
            let img = w
                .images
                .first()
                .map(|i| short_image(i))
                .unwrap_or_else(|| "—".into());
            items.push(Item {
                key: format!("w:{}:{}", w.kind.kubectl_resource(), w.name),
                name: w.name.clone(),
                cols: vec![replicas, img, w.age.clone()],
                kind,
            });
            rows.push(Row::Workload(w));
        }
    }

    fn push_pod_rows(rows: &mut Vec<Row>, items: &mut Vec<Item>, pods: Vec<KubePod>) {
        for p in pods {
            let ready_col = format!("{}/{}", p.ready, p.total);
            let status_col = if p.restarts > 0 {
                format!("{} ({}↺)", p.status, p.restarts)
            } else {
                p.status.clone()
            };
            let kind = if p.status == "Running" && p.ready == p.total {
                if p.restarts > 0 {
                    ItemKind::Warn
                } else {
                    ItemKind::Ok
                }
            } else if matches!(p.status.as_str(), "Succeeded" | "Completed") {
                ItemKind::Dim
            } else if matches!(
                p.status.as_str(),
                "Pending" | "ContainerCreating" | "Terminating"
            ) {
                ItemKind::Warn
            } else {
                ItemKind::Bad
            };
            items.push(Item {
                key: format!("pod:{}", p.name),
                name: p.name.clone(),
                cols: vec![ready_col, status_col, p.age.clone()],
                kind,
            });
            rows.push(Row::Pod(p));
        }
    }

    fn pod_logs_run(context: &str, namespace: &str, pod: &str, previous: bool) -> TerminalRun {
        let prev = if previous { " --previous" } else { "" };
        let cmd = format!(
            "kubectl --context {} -n {} logs --tail=200{}{} {}",
            shell_quote(context),
            shell_quote(namespace),
            if previous { "" } else { " -f" },
            prev,
            shell_quote(pod),
        );
        TerminalRun::new(cmd, "/").full_screen()
    }
}

impl Provider for KubeProvider {
    fn source(&self) -> Source {
        Source::Kubernetes
    }

    fn title(&self) -> String {
        if self.booting {
            return "Kubernetes · loading…".into();
        }
        match &self.view {
            View::Contexts => "Kubernetes · contexts".into(),
            View::Namespaces { context } => format!("K8s · {context} · namespaces"),
            View::Workloads {
                context,
                namespace,
                all_pods,
            } => format!(
                "K8s · {context} / {namespace}{}",
                if *all_pods { " [pods]" } else { "" }
            ),
            View::Pods {
                context,
                namespace,
                owner_name,
                ..
            } => format!("K8s · {context} / {namespace} / {owner_name}"),
        }
    }

    fn columns(&self) -> Vec<Column> {
        match &self.view {
            View::Contexts => vec![
                Column::new("Context", Constraint::Fill(2)),
                Column::new("Cluster", Constraint::Fill(2)),
                Column::new("Namespace", Constraint::Fill(1)),
                Column::new("State", Constraint::Length(8)),
            ],
            View::Namespaces { .. } => vec![
                Column::new("Namespace", Constraint::Fill(2)),
                Column::new("Status", Constraint::Fill(1)),
                Column::new("Age", Constraint::Length(8)),
                Column::new("", Constraint::Length(1)),
            ],
            View::Workloads {
                all_pods: false, ..
            } => vec![
                Column::new("Workload", Constraint::Fill(2)),
                Column::new("Ready", Constraint::Length(8)),
                Column::new("Image", Constraint::Fill(2)),
                Column::new("Age", Constraint::Length(6)),
            ],
            View::Workloads { all_pods: true, .. } | View::Pods { .. } => vec![
                Column::new("Pod", Constraint::Fill(2)),
                Column::new("Ready", Constraint::Length(7)),
                Column::new("Status", Constraint::Fill(2)),
                Column::new("Age", Constraint::Length(6)),
            ],
        }
    }

    fn items(&self) -> &[Item] {
        &self.items
    }

    fn refresh(&mut self) -> Result<()> {
        // Non-blocking: never stall the TUI thread waiting on kubectl. If a fetch for the
        // current view is already running, let it finish instead of stacking subprocesses.
        if self
            .pending
            .as_ref()
            .is_some_and(|(g, _)| *g == self.generation)
        {
            return Ok(());
        }
        self.spawn_fetch(self.booting);
        Ok(())
    }

    fn poll(&mut self) -> bool {
        let Some((_, rx)) = &self.pending else {
            return false;
        };
        match rx.try_recv() {
            Ok(res) => {
                self.pending = None;
                if res.generation != self.generation {
                    return false;
                }
                self.booting = false;
                if let Some(v) = res.resolved_view {
                    self.view = v;
                }
                self.rows = res.rows;
                self.items = res.items;
                self.last_error = res.error;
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
            return format!("error: {}", sanitize(err));
        }
        match self.rows.get(idx) {
            Some(Row::Loading) => {
                "Loading from kubectl in background… (Tab / Backspace still responsive)".into()
            }
            Some(Row::Up) => "Enter / Backspace goes up one level".into(),
            Some(Row::Context(c)) => format!(
                "context {} (cluster {}, default ns {}) · Enter opens namespaces",
                c.name, c.cluster, c.namespace
            ),
            Some(Row::Namespace(ns)) => format!(
                "namespace {} ({}) · Enter opens workloads · F7 events",
                ns.name, ns.status
            ),
            Some(Row::Workload(w)) => format!(
                "{} {} ({}/{} ready) · Enter pods · F5 scale · F6 restart · F7 events · F8 scale 0",
                w.kind.label(),
                w.name,
                w.ready,
                w.desired
            ),
            Some(Row::Pod(p)) => format!(
                "pod {} ({}, node {}, ip {}) · Enter logs · F4 shell · F7 prev log · F8 delete",
                p.name, p.status, p.node, p.pod_ip
            ),
            Some(Row::CronJob(cj)) => format!(
                "cronjob {} ({}) · F3 YAML",
                cj.name, cj.schedule
            ),
            Some(Row::Service(s)) => format!(
                "service {} ({}, ip {}, ports {}) · F3 YAML",
                s.name, s.svc_type, s.cluster_ip, s.ports
            ),
            Some(Row::Ingress(ing)) => format!(
                "ingress {} (hosts: {}) · F3 YAML",
                ing.name, ing.hosts
            ),
            Some(Row::ConfigMap(cm)) => format!(
                "configmap {} ({} keys) · F3 YAML",
                cm.name, cm.data_keys
            ),
            _ => "Kubernetes · Enter drills in · Backspace goes back".into(),
        }
    }

    fn activate(&mut self, idx: usize) -> Result<Nav> {
        match self.rows.get(idx) {
            Some(Row::Up) => self.back(),
            Some(Row::Context(c)) => {
                self.begin_view_change(View::Namespaces {
                    context: c.name.clone(),
                });
                Ok(Nav::Moved(0))
            }
            Some(Row::Namespace(ns)) => {
                if let Some(ctx) = self.current_context().map(str::to_string) {
                    self.begin_view_change(View::Workloads {
                        context: ctx,
                        namespace: ns.name.clone(),
                        all_pods: false,
                    });
                    Ok(Nav::Moved(0))
                } else {
                    Ok(Nav::Stay)
                }
            }
            Some(Row::Workload(w)) => {
                if let (Some(ctx), Some(ns)) = (
                    self.current_context().map(str::to_string),
                    self.current_namespace().map(str::to_string),
                ) {
                    self.begin_view_change(View::Pods {
                        context: ctx,
                        namespace: ns,
                        owner_kind: w.kind,
                        owner_name: w.name.clone(),
                        selector: w.selector.clone(),
                    });
                    Ok(Nav::Moved(0))
                } else {
                    Ok(Nav::Stay)
                }
            }
            Some(Row::Pod(p)) => {
                let (Some(ctx), Some(ns)) = (self.current_context(), self.current_namespace())
                else {
                    return Ok(Nav::Stay);
                };
                Ok(Nav::Outcome(Outcome::RunInTerminal(Self::pod_logs_run(
                    ctx, ns, &p.name, false,
                ))))
            }
            _ => Ok(Nav::Stay),
        }
    }

    fn back(&mut self) -> Result<Nav> {
        let next = match &self.view {
            View::Contexts if !self.booting => return Ok(Nav::Stay),
            View::Contexts | View::Namespaces { .. } => View::Contexts,
            View::Workloads { context, .. } => View::Namespaces {
                context: context.clone(),
            },
            View::Pods {
                context, namespace, ..
            } => View::Workloads {
                context: context.clone(),
                namespace: namespace.clone(),
                all_pods: false,
            },
        };
        self.begin_view_change(next);
        Ok(Nav::Moved(0))
    }

    fn action(&self, key: u8, idx: usize) -> Option<ActionDef> {
        let row = self.rows.get(idx);
        match key {
            4 => match (&self.view, row) {
                (_, Some(Row::Pod(_))) => Some(ActionDef::new("Shell")),
                (View::Workloads { all_pods, .. }, _) => Some(ActionDef::new(if *all_pods {
                    "Workloads"
                } else {
                    "AllPods"
                })),
                _ => Some(ActionDef::new("Shell").withheld_if(true, "select a pod for Shell")),
            },
            5 => match row {
                Some(Row::Workload(w)) if w.kind.scalable() => {
                    Some(ActionDef::new("Scale").prompt("Scale replicas (0..100): "))
                }
                Some(Row::Workload(_)) => {
                    Some(ActionDef::new("Scale").withheld_if(true, "DaemonSets scale per node"))
                }
                _ => Some(
                    ActionDef::new("Scale").withheld_if(true, "select a Deployment or StatefulSet"),
                ),
            },
            6 => match row {
                Some(Row::Workload(_)) => Some(ActionDef::new("Restart")),
                Some(Row::Pod(_)) => Some(ActionDef::new("Logs")),
                _ => Some(ActionDef::new("Restart").withheld_if(true, "select a workload or pod")),
            },
            7 => match row {
                Some(Row::Pod(p)) => Some(
                    ActionDef::new("PrevLog")
                        .withheld_if(p.restarts == 0, "pod has no previous restarts"),
                ),
                Some(Row::Workload(_) | Row::Namespace(_)) => Some(ActionDef::new("Events")),
                _ => Some(
                    ActionDef::new("Events")
                        .withheld_if(true, "select a workload, pod, or namespace"),
                ),
            },
            8 => match row {
                Some(Row::Pod(_)) => Some(ActionDef::new("Delete").destructive()),
                Some(Row::Workload(w)) if w.kind.scalable() => {
                    Some(ActionDef::new("Scale 0").destructive())
                }
                _ => Some(
                    ActionDef::new("Delete").withheld_if(true, "select a pod or scalable workload"),
                ),
            },
            _ => None,
        }
    }

    fn perform(&mut self, key: u8, idx: usize, ctx: &ActionCtx) -> Result<Outcome> {
        let context = self.current_context().map(str::to_string);
        let namespace = self.current_namespace().map(str::to_string);
        let busy = self.items.get(idx).map(|i| i.key.clone());

        match key {
            4 => match (&mut self.view, self.rows.get(idx)) {
                (_, Some(Row::Pod(p))) => {
                    let (Some(kctx), Some(ns)) = (context, namespace) else {
                        bail!("no active context/namespace");
                    };
                    let cmd = format!(
                        "kubectl --context {} -n {} exec -it {} -- sh -c 'command -v bash >/dev/null && exec bash || exec sh'",
                        shell_quote(&kctx),
                        shell_quote(&ns),
                        shell_quote(&p.name),
                    );
                    Ok(Outcome::RunInTerminal(
                        TerminalRun::new(cmd, "/").full_screen(),
                    ))
                }
                (
                    View::Workloads {
                        context,
                        namespace,
                        all_pods,
                    },
                    _,
                ) => {
                    let next_all = !*all_pods;
                    let next = View::Workloads {
                        context: context.clone(),
                        namespace: namespace.clone(),
                        all_pods: next_all,
                    };
                    self.begin_view_change(next);
                    let msg = if next_all {
                        "Showing all pods in namespace"
                    } else {
                        "Showing workloads in namespace"
                    };
                    Ok(Outcome::Done(msg.into()))
                }
                _ => bail!("F4 requires a pod or workloads view"),
            },
            5 => {
                let Some(Row::Workload(w)) = self.rows.get(idx) else {
                    bail!("select a Deployment or StatefulSet to scale");
                };
                if !w.kind.scalable() {
                    bail!("DaemonSets scale per node");
                }
                let raw = ctx.input.unwrap_or("").trim();
                let n: u32 = raw
                    .parse()
                    .map_err(|_| anyhow::anyhow!("not a replica count: `{}`", sanitize(raw)))?;
                if n > 100 {
                    bail!("replica count {n} exceeds 100 safety cap");
                }
                let (Some(kctx), Some(ns)) = (context, namespace) else {
                    bail!("no active context/namespace");
                };
                let kind_res = w.kind.kubectl_resource().to_string();
                let name = w.name.clone();
                let label = format!("Scale {kind_res}/{name} -> {n}");
                Ok(Outcome::Job(JobSpec::new(label, busy, move |_jctx| {
                    let target = format!("{kind_res}/{name}");
                    let rep_arg = format!("--replicas={n}");
                    kubectl(&["--context", &kctx, "-n", &ns, "scale", &target, &rep_arg])?;
                    // Verify spec.replicas actually equals n afterwards.
                    let after =
                        kubectl(&["--context", &kctx, "-n", &ns, "get", &target, "-o", "json"])?;
                    let v: Value = serde_json::from_str(&after)?;
                    let spec_rep = v
                        .pointer("/spec/replicas")
                        .and_then(|x| x.as_u64())
                        .unwrap_or(u64::MAX);
                    let ready = v
                        .pointer("/status/readyReplicas")
                        .and_then(|x| x.as_u64())
                        .unwrap_or(0);
                    if spec_rep != u64::from(n) {
                        bail!("{target}: expected spec.replicas={n}, got {spec_rep}");
                    }
                    Ok(JobEnd::Done(format!(
                        "Scaled {target} to {n} ({ready}/{n} ready)"
                    )))
                })))
            }
            6 => match self.rows.get(idx) {
                Some(Row::Workload(w)) => {
                    let (Some(kctx), Some(ns)) = (context, namespace) else {
                        bail!("no active context/namespace");
                    };
                    let kind_res = w.kind.kubectl_resource().to_string();
                    let name = w.name.clone();
                    let before_gen = w.generation;
                    let label = format!("Restart {kind_res}/{name}");
                    Ok(Outcome::Job(JobSpec::new(label, busy, move |_jctx| {
                        let target = format!("{kind_res}/{name}");
                        kubectl(&["--context", &kctx, "-n", &ns, "rollout", "restart", &target])?;
                        let after = kubectl(&[
                            "--context",
                            &kctx,
                            "-n",
                            &ns,
                            "get",
                            &target,
                            "-o",
                            "json",
                        ])?;
                        let v: Value = serde_json::from_str(&after)?;
                        let after_gen = v
                            .pointer("/metadata/generation")
                            .and_then(|x| x.as_u64())
                            .unwrap_or(0);
                        if before_gen > 0 && after_gen <= before_gen {
                            bail!("{target}: generation did not advance ({after_gen})");
                        }
                        Ok(JobEnd::Done(format!(
                            "Rollout restart triggered on {target} (gen {before_gen} -> {after_gen})"
                        )))
                    })))
                }
                Some(Row::Pod(p)) => {
                    let (Some(kctx), Some(ns)) = (context, namespace) else {
                        bail!("no active context/namespace");
                    };
                    Ok(Outcome::RunInTerminal(Self::pod_logs_run(
                        &kctx, &ns, &p.name, false,
                    )))
                }
                _ => bail!("select a workload or pod"),
            },
            7 => match self.rows.get(idx) {
                Some(Row::Pod(p)) => {
                    if p.restarts == 0 {
                        bail!("pod {} has no previous restarts", p.name);
                    }
                    let (Some(kctx), Some(ns)) = (context, namespace) else {
                        bail!("no active context/namespace");
                    };
                    Ok(Outcome::RunInTerminal(Self::pod_logs_run(
                        &kctx, &ns, &p.name, true,
                    )))
                }
                Some(Row::Workload(w)) => {
                    let (Some(kctx), Some(ns)) = (context, namespace) else {
                        bail!("no active context/namespace");
                    };
                    let sel = format!("involvedObject.name={}", w.name);
                    let raw = kubectl(&[
                        "--context",
                        &kctx,
                        "-n",
                        &ns,
                        "get",
                        "events",
                        "--field-selector",
                        &sel,
                        "-o",
                        "json",
                    ])?;
                    let evs = parse_events_json(&raw)?;
                    let rows = if evs.is_empty() {
                        vec![("Events".into(), "(none)".into())]
                    } else {
                        evs.into_iter()
                            .map(|e| {
                                (
                                    format!("{} {} ({})", e.age, e.kind, e.reason),
                                    if e.count > 1 {
                                        format!("{} (×{})", e.message, e.count)
                                    } else {
                                        e.message
                                    },
                                )
                            })
                            .collect()
                    };
                    Ok(Outcome::Info {
                        title: format!("Events · {}", w.name),
                        rows,
                    })
                }
                Some(Row::Namespace(ns)) => {
                    let Some(kctx) = context else {
                        bail!("no active context");
                    };
                    let raw = kubectl(&[
                        "--context",
                        &kctx,
                        "-n",
                        &ns.name,
                        "get",
                        "events",
                        "-o",
                        "json",
                    ])?;
                    let evs = parse_events_json(&raw)?;
                    let rows = if evs.is_empty() {
                        vec![("Events".into(), "(none)".into())]
                    } else {
                        evs.into_iter()
                            .map(|e| (format!("{} {} ({})", e.age, e.kind, e.reason), e.message))
                            .collect()
                    };
                    Ok(Outcome::Info {
                        title: format!("Events · ns/{}", ns.name),
                        rows,
                    })
                }
                _ => bail!("F7 requires a workload, pod, or namespace"),
            },
            8 => match self.rows.get(idx) {
                Some(Row::Pod(p)) => {
                    let (Some(kctx), Some(ns)) = (context, namespace) else {
                        bail!("no active context/namespace");
                    };
                    let pod = p.name.clone();
                    let label = format!("Delete pod/{pod}");
                    Ok(Outcome::Job(JobSpec::new(label, busy, move |_jctx| {
                        kubectl(&[
                            "--context",
                            &kctx,
                            "-n",
                            &ns,
                            "delete",
                            "pod",
                            &pod,
                            "--wait=false",
                        ])?;
                        // Verify pod is gone or marked Terminating (`deletionTimestamp` set).
                        match kubectl(&[
                            "--context",
                            &kctx,
                            "-n",
                            &ns,
                            "get",
                            "pod",
                            &pod,
                            "-o",
                            "json",
                        ]) {
                            Err(_) => Ok(JobEnd::Done(format!("Deleted pod/{pod}"))),
                            Ok(after) => {
                                let v: Value = serde_json::from_str(&after)?;
                                if v.pointer("/metadata/deletionTimestamp").is_some() {
                                    Ok(JobEnd::Done(format!("Terminating pod/{pod}")))
                                } else {
                                    bail!("pod/{pod} is still running without deletionTimestamp")
                                }
                            }
                        }
                    })))
                }
                Some(Row::Workload(w)) if w.kind.scalable() => {
                    let (Some(kctx), Some(ns)) = (context, namespace) else {
                        bail!("no active context/namespace");
                    };
                    let kind_res = w.kind.kubectl_resource().to_string();
                    let name = w.name.clone();
                    let label = format!("Scale {kind_res}/{name} -> 0");
                    Ok(Outcome::Job(JobSpec::new(label, busy, move |_jctx| {
                        let target = format!("{kind_res}/{name}");
                        kubectl(&[
                            "--context",
                            &kctx,
                            "-n",
                            &ns,
                            "scale",
                            &target,
                            "--replicas=0",
                        ])?;
                        let after = kubectl(&[
                            "--context",
                            &kctx,
                            "-n",
                            &ns,
                            "get",
                            &target,
                            "-o",
                            "json",
                        ])?;
                        let v: Value = serde_json::from_str(&after)?;
                        let spec_rep = v
                            .pointer("/spec/replicas")
                            .and_then(|x| x.as_u64())
                            .unwrap_or(u64::MAX);
                        if spec_rep != 0 {
                            bail!("{target}: expected spec.replicas=0, got {spec_rep}");
                        }
                        Ok(JobEnd::Done(format!("Scaled {target} down to 0")))
                    })))
                }
                _ => bail!("F8 requires a pod or scalable workload"),
            },
            _ => bail!("F{key} does nothing here"),
        }
    }

    fn details(&self, idx: usize) -> Vec<(String, String)> {
        match self.rows.get(idx) {
            Some(Row::Context(c)) => vec![
                ("Context".into(), c.name.clone()),
                ("Cluster".into(), c.cluster.clone()),
                ("User".into(), c.user.clone()),
                ("Default NS".into(), c.namespace.clone()),
                (
                    "Active".into(),
                    if c.is_current { "yes" } else { "no" }.into(),
                ),
            ],
            Some(Row::Namespace(ns)) => vec![
                ("Namespace".into(), ns.name.clone()),
                ("Status".into(), ns.status.clone()),
                ("Age".into(), ns.age.clone()),
            ],
            Some(Row::Workload(w)) => {
                let mut rows = vec![
                    ("Kind".into(), w.kind.label().into()),
                    ("Name".into(), w.name.clone()),
                    ("Namespace".into(), w.namespace.clone()),
                    (
                        "Replicas".into(),
                        format!(
                            "{}/{} ready · {} updated · {} avail",
                            w.ready, w.desired, w.updated, w.available
                        ),
                    ),
                    ("Strategy".into(), w.strategy.clone()),
                    ("Generation".into(), w.generation.to_string()),
                    ("Age".into(), w.age.clone()),
                ];
                if !w.selector.is_empty() {
                    rows.push(("Selector".into(), w.selector.clone()));
                }
                if !w.images.is_empty() {
                    rows.push(("Images".into(), w.images.join(", ")));
                }
                rows
            }
            Some(Row::Pod(p)) => {
                let mut rows = vec![
                    ("Pod".into(), p.name.clone()),
                    ("Namespace".into(), p.namespace.clone()),
                    ("Status".into(), p.status.clone()),
                    (
                        "Containers".into(),
                        format!("{}/{} ready", p.ready, p.total),
                    ),
                    ("Restarts".into(), p.restarts.to_string()),
                    ("Node".into(), p.node.clone()),
                    ("Pod IP".into(), p.pod_ip.clone()),
                    ("Requests".into(), p.requests.clone()),
                    ("Limits".into(), p.limits.clone()),
                    ("Age".into(), p.age.clone()),
                ];
                if !p.images.is_empty() {
                    rows.push(("Images".into(), p.images.join(", ")));
                }
                rows
            }
            Some(Row::CronJob(cj)) => vec![
                ("Kind".into(), "CronJob".into()),
                ("Name".into(), cj.name.clone()),
                ("Namespace".into(), cj.namespace.clone()),
                ("Schedule".into(), cj.schedule.clone()),
                ("Suspended".into(), if cj.suspend { "yes" } else { "no" }.into()),
                ("Active jobs".into(), cj.active.to_string()),
                ("Age".into(), cj.age.clone()),
            ],
            Some(Row::Service(s)) => vec![
                ("Kind".into(), "Service".into()),
                ("Name".into(), s.name.clone()),
                ("Namespace".into(), s.namespace.clone()),
                ("Type".into(), s.svc_type.clone()),
                ("Cluster IP".into(), s.cluster_ip.clone()),
                ("Ports".into(), s.ports.clone()),
                ("Age".into(), s.age.clone()),
            ],
            Some(Row::Ingress(ing)) => vec![
                ("Kind".into(), "Ingress".into()),
                ("Name".into(), ing.name.clone()),
                ("Namespace".into(), ing.namespace.clone()),
                ("Class".into(), ing.class_name.clone()),
                ("Hosts".into(), ing.hosts.clone()),
                ("Age".into(), ing.age.clone()),
            ],
            Some(Row::ConfigMap(cm)) => vec![
                ("Kind".into(), "ConfigMap".into()),
                ("Name".into(), cm.name.clone()),
                ("Namespace".into(), cm.namespace.clone()),
                ("Data keys".into(), cm.data_keys.to_string()),
                ("Age".into(), cm.age.clone()),
            ],
            _ => vec![],
        }
    }

    /// `F3 Info`: fetch live YAML manifest for the selected resource (bounded to 70 lines).
    fn extra_details(&self, idx: usize) -> Vec<(String, String)> {
        let (Some(kctx), Some(ns)) = (self.current_context(), self.current_namespace()) else {
            return Vec::new();
        };
        let target = match self.rows.get(idx) {
            Some(Row::Workload(w)) => format!("{}/{}", w.kind.kubectl_resource(), w.name),
            Some(Row::Pod(p)) => format!("pod/{}", p.name),
            Some(Row::CronJob(cj)) => format!("cronjob/{}", cj.name),
            Some(Row::Service(s)) => format!("service/{}", s.name),
            Some(Row::Ingress(ing)) => format!("ingress/{}", ing.name),
            Some(Row::ConfigMap(cm)) => format!("configmap/{}", cm.name),
            _ => return Vec::new(),
        };
        let Ok(yaml) = kubectl_api(&["--context", kctx, "-n", ns, "get", &target, "-o", "yaml"])
        else {
            return Vec::new();
        };
        let mut out = vec![("YAML".into(), format!("{target} (first 70 lines)"))];
        for line in yaml.lines().take(70) {
            out.push((String::new(), sanitize(line)));
        }
        out
    }

    fn refresh_every(&self) -> Option<Duration> {
        Some(Duration::from_secs(5))
    }
}

pub fn parse_secondary_resources_json(
    raw: &str,
) -> (
    Vec<KubeCronJob>,
    Vec<KubeService>,
    Vec<KubeIngress>,
    Vec<KubeConfigMap>,
) {
    let mut cjs = Vec::new();
    let mut svcs = Vec::new();
    let mut ings = Vec::new();
    let mut cms = Vec::new();
    let Ok(v) = serde_json::from_str::<Value>(raw) else {
        return (cjs, svcs, ings, cms);
    };
    let Some(items) = v.get("items").and_then(|i| i.as_array()) else {
        return (cjs, svcs, ings, cms);
    };
    for item in items.iter().take(LISTING_CAP) {
        let kind = item.get("kind").and_then(|s| s.as_str()).unwrap_or("");
        let Some(name) = item.pointer("/metadata/name").and_then(|s| s.as_str()) else {
            continue;
        };
        let namespace = item
            .pointer("/metadata/namespace")
            .and_then(|s| s.as_str())
            .unwrap_or("default")
            .to_string();
        let age = format_age(
            item.pointer("/metadata/creationTimestamp")
                .and_then(|s| s.as_str()),
        );
        match kind {
            "CronJob" => {
                let schedule = item
                    .pointer("/spec/schedule")
                    .and_then(|s| s.as_str())
                    .unwrap_or("—")
                    .to_string();
                let suspend = item
                    .pointer("/spec/suspend")
                    .and_then(|b| b.as_bool())
                    .unwrap_or(false);
                let active = item
                    .pointer("/status/active")
                    .and_then(|a| a.as_array())
                    .map_or(0, Vec::len);
                cjs.push(KubeCronJob {
                    name: sanitize(name),
                    namespace,
                    schedule: sanitize(&schedule),
                    suspend,
                    active,
                    age,
                });
            }
            "Service" => {
                let svc_type = item
                    .pointer("/spec/type")
                    .and_then(|s| s.as_str())
                    .unwrap_or("ClusterIP")
                    .to_string();
                let cluster_ip = item
                    .pointer("/spec/clusterIP")
                    .and_then(|s| s.as_str())
                    .unwrap_or("—")
                    .to_string();
                let ports = item
                    .pointer("/spec/ports")
                    .and_then(|a| a.as_array())
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|p| {
                                let port = p.get("port")?.as_u64()?;
                                let proto = p
                                    .get("protocol")
                                    .and_then(|s| s.as_str())
                                    .unwrap_or("TCP");
                                Some(format!("{port}/{proto}"))
                            })
                            .collect::<Vec<_>>()
                            .join(",")
                    })
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "—".into());
                svcs.push(KubeService {
                    name: sanitize(name),
                    namespace,
                    svc_type: sanitize(&svc_type),
                    cluster_ip: sanitize(&cluster_ip),
                    ports: sanitize(&ports),
                    age,
                });
            }
            "Ingress" => {
                let class_name = item
                    .pointer("/spec/ingressClassName")
                    .and_then(|s| s.as_str())
                    .unwrap_or("—")
                    .to_string();
                let hosts = item
                    .pointer("/spec/rules")
                    .and_then(|a| a.as_array())
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|r| r.get("host").and_then(|h| h.as_str()))
                            .collect::<Vec<_>>()
                            .join(",")
                    })
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "*".into());
                ings.push(KubeIngress {
                    name: sanitize(name),
                    namespace,
                    hosts: sanitize(&hosts),
                    class_name: sanitize(&class_name),
                    age,
                });
            }
            "ConfigMap" => {
                let data_keys = item
                    .get("data")
                    .and_then(|d| d.as_object())
                    .map_or(0, serde_json::Map::len);
                cms.push(KubeConfigMap {
                    name: sanitize(name),
                    namespace,
                    data_keys,
                    age,
                });
            }
            _ => {}
        }
    }
    (cjs, svcs, ings, cms)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_contexts_namespaces_workloads_pods_and_events() {
        let cfg = r#"{
            "current-context": "kairos-2u",
            "contexts": [
                {"name": "k3s-dev", "context": {"cluster": "k3s", "user": "dev", "namespace": "apps"}},
                {"name": "kairos-2u", "context": {"cluster": "hadron", "user": "admin"}}
            ]
        }"#;
        let (ctxs, cur) = parse_contexts_json(cfg).unwrap();
        assert_eq!(cur.as_deref(), Some("kairos-2u"));
        assert_eq!(ctxs[0].name, "kairos-2u");
        assert!(ctxs[0].is_current);
        assert_eq!(ctxs[0].namespace, "default");
        assert_eq!(ctxs[1].namespace, "apps");

        let nss = parse_namespaces_json(
            r#"{"items":[{"metadata":{"name":"kube-system"},"status":{"phase":"Active"}}]}"#,
        )
        .unwrap();
        assert_eq!(nss.len(), 1);
        assert_eq!(nss[0].name, "kube-system");

        let deps = parse_workloads_json(
            r#"{"items":[{
                "metadata":{"name":"web","namespace":"prod","generation":4},
                "spec":{
                    "replicas":3,
                    "selector":{"matchLabels":{"tier":"frontend","app":"web"}},
                    "template":{"spec":{"containers":[{"image":"ghcr.io/org/web:1.2"}]}}
                },
                "status":{"readyReplicas":2,"updatedReplicas":3,"availableReplicas":2}
            }]}"#,
            WorkloadKind::Deployment,
        )
        .unwrap();
        assert_eq!(deps.len(), 1);
        assert_eq!(deps[0].ready, 2);
        assert_eq!(deps[0].desired, 3);
        assert_eq!(deps[0].generation, 4);
        assert_eq!(deps[0].selector, "app=web,tier=frontend");

        let pods = parse_pods_json(
            r#"{"items":[{
                "metadata":{"name":"web-abc","namespace":"prod"},
                "spec":{"nodeName":"node1","containers":[{
                    "image":"ghcr.io/org/web:1.2",
                    "resources":{"requests":{"cpu":"100m","memory":"128Mi"},"limits":{"cpu":"500m","memory":"512Mi"}}
                }]},
                "status":{
                    "phase":"Running","podIP":"10.42.0.9",
                    "containerStatuses":[{"ready":false,"restartCount":3,"state":{"waiting":{"reason":"CrashLoopBackOff"}}}]
                }
            }]}"#,
        )
        .unwrap();
        assert_eq!(pods.len(), 1);
        assert_eq!(pods[0].status, "CrashLoopBackOff");
        assert_eq!(pods[0].restarts, 3);
        assert_eq!(pods[0].requests, "100m / 128Mi");

        let evs = parse_events_json(
            r#"{"items":[{"type":"Warning","reason":"BackOff","message":"Back-off restarting","count":5}]}"#,
        )
        .unwrap();
        assert_eq!(evs.len(), 1);
        assert_eq!(evs[0].reason, "BackOff");
        assert_eq!(evs[0].count, 5);

        let (cjs, svcs, ings, cms) = parse_secondary_resources_json(
            r#"{"items":[
                {"kind":"CronJob","metadata":{"name":"nightly","namespace":"ops"},"spec":{"schedule":"0 3 * * *","suspend":false},"status":{"active":[{"name":"nightly-1"}]}},
                {"kind":"Service","metadata":{"name":"api","namespace":"ops"},"spec":{"type":"ClusterIP","clusterIP":"10.96.0.10","ports":[{"port":8080,"protocol":"TCP"}]}},
                {"kind":"Ingress","metadata":{"name":"web","namespace":"ops"},"spec":{"ingressClassName":"nginx","rules":[{"host":"app.example.com"}]}},
                {"kind":"ConfigMap","metadata":{"name":"app-cfg","namespace":"ops"},"data":{"a":"1","b":"2"}}
            ]}"#,
        );
        assert_eq!(cjs.len(), 1);
        assert_eq!(cjs[0].schedule, "0 3 * * *");
        assert_eq!(cjs[0].active, 1);
        assert_eq!(svcs.len(), 1);
        assert_eq!(svcs[0].ports, "8080/TCP");
        assert_eq!(ings.len(), 1);
        assert_eq!(ings[0].hosts, "app.example.com");
        assert_eq!(cms.len(), 1);
        assert_eq!(cms[0].data_keys, 2);
    }

    #[test]
    fn actions_follow_workload_and_pod_rules() {
        let ds = KubeWorkload {
            kind: WorkloadKind::DaemonSet,
            name: "node-exporter".into(),
            namespace: "monitoring".into(),
            ready: 3,
            desired: 3,
            updated: 3,
            available: 3,
            generation: 1,
            selector: "app=node-exporter".into(),
            images: vec!["prom/node-exporter:latest".into()],
            strategy: "RollingUpdate".into(),
            age: "2d".into(),
        };
        let pod_ok = KubePod {
            name: "api-1".into(),
            namespace: "default".into(),
            ready: 1,
            total: 1,
            status: "Running".into(),
            restarts: 0,
            node: "n1".into(),
            pod_ip: "10.42.0.5".into(),
            images: vec!["api:1".into()],
            requests: "—".into(),
            limits: "—".into(),
            age: "1h".into(),
        };
        let mut pod_crashed = pod_ok.clone();
        pod_crashed.name = "api-2".into();
        pod_crashed.restarts = 2;

        let p = KubeProvider::from_mock(
            View::Workloads {
                context: "dev".into(),
                namespace: "default".into(),
                all_pods: false,
            },
            vec![Row::Workload(ds), Row::Pod(pod_ok), Row::Pod(pod_crashed)],
            vec![
                Item {
                    key: "w:ds:node-exporter".into(),
                    name: "node-exporter".into(),
                    cols: vec![],
                    kind: ItemKind::Ok,
                },
                Item {
                    key: "pod:api-1".into(),
                    name: "api-1".into(),
                    cols: vec![],
                    kind: ItemKind::Ok,
                },
                Item {
                    key: "pod:api-2".into(),
                    name: "api-2".into(),
                    cols: vec![],
                    kind: ItemKind::Warn,
                },
            ],
        );

        // DaemonSet cannot be scaled or scaled to 0, but CAN be restarted and show events.
        assert!(p.action(5, 0).unwrap().withheld.is_some());
        assert!(p.action(6, 0).unwrap().withheld.is_none());
        assert!(p.action(7, 0).unwrap().withheld.is_none());
        assert!(p.action(8, 0).unwrap().withheld.is_some());

        // Healthy pod with 0 restarts: Shell, Logs, Delete (destructive) available; PrevLog withheld.
        assert!(p.action(4, 1).unwrap().withheld.is_none());
        assert!(p.action(6, 1).unwrap().withheld.is_none());
        assert!(p.action(7, 1).unwrap().withheld.is_some());
        assert_eq!(
            p.action(8, 1).unwrap().verb,
            super::super::Verb::Destructive
        );

        // Crashed pod with 2 restarts: PrevLog is offered!
        assert!(p.action(7, 2).unwrap().withheld.is_none());
    }

    #[test]
    fn kube_provider_new_is_non_blocking_and_poll_discards_stale_generations() {
        let start = std::time::Instant::now();
        let p = KubeProvider::new().expect("KubeProvider::new");
        assert!(
            start.elapsed() < Duration::from_millis(200),
            "KubeProvider::new() must never block the UI thread"
        );
        assert!(p.loading());
        assert_eq!(p.items()[0].key, "loading");

        // Verify stale-generation FetchResult is ignored and matching generation lands cleanly.
        let mut mock = KubeProvider::from_mock(View::Contexts, vec![Row::Loading], vec![loading_item("Loading…")]);
        mock.generation = 5;
        let (tx, rx) = mpsc::channel();
        mock.pending = Some((5, rx));
        tx.send(FetchResult {
            generation: 4, // stale!
            resolved_view: None,
            rows: vec![],
            items: vec![],
            error: Some("stale timeout".into()),
        })
        .unwrap();
        assert!(!mock.poll(), "stale generation must be ignored");
        assert!(mock.last_error.is_none());

        let (tx2, rx2) = mpsc::channel();
        mock.pending = Some((5, rx2));
        tx2.send(FetchResult {
            generation: 5,
            resolved_view: Some(View::Namespaces {
                context: "wsl-dev".into(),
            }),
            rows: vec![Row::Up],
            items: vec![up_item("contexts")],
            error: None,
        })
        .unwrap();
        assert!(mock.poll(), "matching generation should update panel");
        assert!(!mock.loading());
        assert_eq!(mock.current_context(), Some("wsl-dev"));
        assert_eq!(mock.items()[0].key, "..");
    }

    fn wait_loaded(p: &mut KubeProvider) {
        for _ in 0..200 {
            if p.poll() || !p.loading() {
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    #[test]
    #[ignore = "requires live local k3s/k8s cluster with demo/web deployment"]
    fn live_smoke_against_k3s_cluster() {
        let mut p = KubeProvider::new().expect("KubeProvider::new");
        wait_loaded(&mut p);
        // Starts in Namespaces of current context; confirm `demo` is listed.
        let demo_idx = p
            .items()
            .iter()
            .position(|i| i.name == "demo")
            .expect("demo namespace listed");
        // Go up to Contexts and back into Namespaces.
        p.back().unwrap();
        wait_loaded(&mut p);
        assert!(p.items().iter().any(|i| i.name == "k3s-dev"));
        let ctx_idx = p.items().iter().position(|i| i.name == "k3s-dev").unwrap();
        p.activate(ctx_idx).unwrap();
        wait_loaded(&mut p);
        assert_eq!(p.items()[demo_idx].name, "demo");

        // Enter `demo` -> Workloads -> confirm `web` Deployment.
        p.activate(demo_idx).unwrap();
        wait_loaded(&mut p);
        let web_idx = p
            .items()
            .iter()
            .position(|i| i.name == "web")
            .expect("deployment/web listed");

        // F7 Events on deployment/web.
        let ev_out = p
            .perform(
                7,
                web_idx,
                &ActionCtx {
                    target_dir: None,
                    input: None,
                    dest: None,
                    overwrite: false,
                },
            )
            .unwrap();
        assert!(
            matches!(ev_out, Outcome::Info { .. }),
            "expected Info for events"
        );

        // F5 Scale deployment/web -> 3 and verify job succeeds.
        let scale_out = p
            .perform(
                5,
                web_idx,
                &ActionCtx {
                    target_dir: None,
                    input: Some("3"),
                    dest: None,
                    overwrite: false,
                },
            )
            .unwrap();
        let Outcome::Job(spec) = scale_out else {
            panic!("expected Job for Scale");
        };
        let end = (spec.work)(&crate::jobs::JobCtx::detached(None)).unwrap();
        let JobEnd::Done(msg) = end else {
            panic!("expected Done");
        };
        assert!(msg.contains("Scaled deployment/web to 3"), "{msg}");

        // Refresh and F6 Restart deployment/web -> generation must advance.
        p.refresh().unwrap();
        wait_loaded(&mut p);
        let web_idx = p.items().iter().position(|i| i.name == "web").unwrap();
        let rst_out = p
            .perform(
                6,
                web_idx,
                &ActionCtx {
                    target_dir: None,
                    input: None,
                    dest: None,
                    overwrite: false,
                },
            )
            .unwrap();
        let Outcome::Job(spec) = rst_out else {
            panic!("expected Job for Restart");
        };
        let JobEnd::Done(msg) = (spec.work)(&crate::jobs::JobCtx::detached(None)).unwrap() else {
            panic!("expected Done");
        };
        assert!(msg.contains("Rollout restart triggered"), "{msg}");

        // Drill into Pods for deployment/web and delete one pod via F8.
        p.activate(web_idx).unwrap();
        wait_loaded(&mut p);
        let pod_idx = p
            .items()
            .iter()
            .position(|i| i.name.starts_with("web-"))
            .expect("web pod listed");
        let del_out = p
            .perform(
                8,
                pod_idx,
                &ActionCtx {
                    target_dir: None,
                    input: None,
                    dest: None,
                    overwrite: false,
                },
            )
            .unwrap();
        let Outcome::Job(spec) = del_out else {
            panic!("expected Job for Delete pod");
        };
        let JobEnd::Done(msg) = (spec.work)(&crate::jobs::JobCtx::detached(None)).unwrap() else {
            panic!("expected Done");
        };
        assert!(
            msg.contains("Deleted pod/") || msg.contains("Terminating pod/"),
            "{msg}"
        );

        // Scale back down cleanly to 2 so demo stays tidy.
        p.back().unwrap();
        wait_loaded(&mut p);
        let web_idx = p.items().iter().position(|i| i.name == "web").unwrap();
        if let Outcome::Job(spec) = p
            .perform(
                5,
                web_idx,
                &ActionCtx {
                    target_dir: None,
                    input: Some("2"),
                    dest: None,
                    overwrite: false,
                },
            )
            .unwrap()
        {
            let _ = (spec.work)(&crate::jobs::JobCtx::detached(None)).unwrap();
        }
    }
}
