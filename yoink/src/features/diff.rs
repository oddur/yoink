//! Static diff between configured services and what's running on each
//! host. Powers `yoink up --dry-run` and the PR-comment dry-run path
//! that CI workflows post into pull requests before merge.
//!
//! The diff is purely informational — `compute` never mutates the
//! host. It reuses the same spec-hash logic the reconcile loop uses
//! for its skip-if-already-at-spec optimization, so what `compute`
//! reports lines up exactly with what `yoink up` would (or wouldn't)
//! actually do.

use std::collections::{BTreeMap, BTreeSet};

use serde::Serialize;
use thiserror::Error;

use crate::base::bundle::SecretsBundle;
use crate::base::host::Host;
use crate::base::image;
use crate::config::{Config, HookSpec, ServiceConfig};
use crate::deploy::{self, DeployError, HookPhase, build_desired_spec};
use crate::docker;
use crate::docker_ops::{ContainerInfo, DockerError, DockerOps};

#[derive(Debug, Error)]
pub enum DiffError {
    #[error("docker error on {host}: {error}")]
    Docker { host: String, error: DockerError },
    #[error(transparent)]
    Deploy(#[from] DeployError),
}

/// Aggregate result. One row per (service, host) pair, plus a list of
/// yoink-managed containers no declared service owns.
#[derive(Debug, Clone, Serialize)]
pub struct DiffReport {
    pub services: Vec<ServiceDiff>,
    pub orphans: Vec<OrphanContainer>,
    /// The hooks that `yoink up` would run, in run order. Left out of
    /// the JSON when empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hooks: Vec<PlannedHook>,
}

/// One hook in the plan of `yoink up`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PlannedHook {
    /// `pre_deploy` or `post_deploy`.
    pub phase: &'static str,
    /// The service of a service hook. `None` for a top-level hook.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub service: Option<String>,
    pub name: String,
    pub kind: HookKind,
    /// The host of a container hook. `None` for a subprocess hook,
    /// which runs on the computer that runs yoink, and for a container
    /// hook with no host to run on: that hook fails.
    pub host: Option<String>,
}

/// The flavor of a hook: in a container on a host, or as a subprocess
/// on the computer that runs yoink.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HookKind {
    Container,
    Subprocess,
}

#[derive(Debug, Clone, Serialize)]
pub struct ServiceDiff {
    pub service: String,
    pub host: String,
    /// Resolved tag (from --tag override, then service.tag).
    pub tag: String,
    pub desired_hash: String,
    pub change: ChangeKind,
}

// The `Update` variant is large because `FieldDiff` carries several
// `Vec<String>` and `Option<String>` fields to hold per-field diff
// data. Most of that data lives on the heap (strings in Vecs), so the
// actual in-memory footprint at runtime is small — the on-stack size
// is wide but sparse. Boxing `FieldDiff` would require touching every
// match arm in the codebase without a meaningful runtime win for a
// type that is constructed once and read a handful of times.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum ChangeKind {
    /// No matching container with the same `yoink.service` label.
    Create { desired_image: String },
    /// Existing container has the service label but a different
    /// `spec_hash`. `fields` is empty when we couldn't inspect the
    /// running container (transient docker error) — the hash drift
    /// is still authoritative; only the per-field breakdown is
    /// best-effort.
    Update {
        current_hash: String,
        current_image: String,
        desired_image: String,
        #[serde(default, skip_serializing_if = "FieldDiff::is_empty")]
        fields: FieldDiff,
    },
    /// Spec hash matches and every expected replica runs, but extra
    /// containers of the service are still running (an old generation
    /// left by an interrupted deploy, or surplus replicas after
    /// scaling down). `yoink up` stops the containers in `stop` and
    /// does nothing else: no image pull, no hooks, no new container.
    Cleanup {
        current_hash: String,
        stop: Vec<String>,
    },
    /// Spec hash matches — nothing for `yoink up` to do.
    NoOp { current_hash: String },
}

/// Per-field diff between a running container and its desired spec.
/// Keys only — values may carry secret material in env, and hashes
/// hide it for labels too. Operators get "what changed" without
/// risking a sealed secret leaking into a PR comment.
#[derive(Debug, Clone, Default, Serialize)]
pub struct FieldDiff {
    pub env_added: Vec<String>,
    pub env_removed: Vec<String>,
    pub env_changed: Vec<String>,
    pub labels_added: Vec<String>,
    pub labels_removed: Vec<String>,
    pub labels_changed: Vec<String>,
    /// Bind/volume mounts added in the desired spec (shown as host
    /// paths or named-volume names, not full bind strings).
    pub mounts_added: Vec<String>,
    /// Bind/volume mounts removed from the desired spec.
    pub mounts_removed: Vec<String>,
    /// `host_port:container_port/proto` publish entries added.
    pub publish_added: Vec<String>,
    /// `host_port:container_port/proto` publish entries removed.
    pub publish_removed: Vec<String>,
    /// Human-readable description of the memory limit change, or
    /// `None` when the limit is unchanged. Format: `"old → new"`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_changed: Option<String>,
    /// Replica count change. `None` when unchanged.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub replicas_changed: Option<String>,
}

impl FieldDiff {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.env_added.is_empty()
            && self.env_removed.is_empty()
            && self.env_changed.is_empty()
            && self.labels_added.is_empty()
            && self.labels_removed.is_empty()
            && self.labels_changed.is_empty()
            && self.mounts_added.is_empty()
            && self.mounts_removed.is_empty()
            && self.publish_added.is_empty()
            && self.publish_removed.is_empty()
            && self.memory_changed.is_none()
            && self.replicas_changed.is_none()
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct OrphanContainer {
    pub host: String,
    pub name: String,
    /// `yoink.service` label, if any. `None` for ancient containers
    /// from before the label existed.
    pub service: Option<String>,
}

/// `(create, update, cleanup, noop, orphans)` rollup, useful for the
/// PR-comment "Plan: …" line and exit-code logic in CI.
#[derive(Debug, Clone, Copy, Serialize)]
pub struct Summary {
    pub create: usize,
    pub update: usize,
    /// Services at spec that have extra containers to stop.
    pub cleanup: usize,
    pub noop: usize,
    pub orphans: usize,
}

impl DiffReport {
    #[must_use]
    pub fn summary(&self) -> Summary {
        let mut s = Summary {
            create: 0,
            update: 0,
            cleanup: 0,
            noop: 0,
            orphans: self.orphans.len(),
        };
        for d in &self.services {
            match d.change {
                ChangeKind::Create { .. } => s.create += 1,
                ChangeKind::Update { .. } => s.update += 1,
                ChangeKind::Cleanup { .. } => s.cleanup += 1,
                ChangeKind::NoOp { .. } => s.noop += 1,
            }
        }
        s
    }

    /// Are there real changes (not counting orphans, which `yoink up`
    /// won't touch)?
    #[must_use]
    pub fn has_changes(&self) -> bool {
        let s = self.summary();
        s.create + s.update + s.cleanup > 0
    }
}

impl Summary {
    /// The counts of the "Plan:" line, joined with `sep`. The cleanup
    /// count only shows when there is something to clean up, so the
    /// line keeps its usual shape otherwise.
    fn plan_counts(&self, sep: &str) -> String {
        let mut parts = vec![
            format!("{} to create", self.create),
            format!("{} to update", self.update),
        ];
        if self.cleanup > 0 {
            parts.push(format!("{} to clean up", self.cleanup));
        }
        parts.push(format!("{} unchanged", self.noop));
        parts.push(format!("{} orphan", self.orphans));
        parts.join(sep)
    }
}

#[allow(clippy::too_many_lines)] // single-pass diff over services × hosts; splitting hides the data flow
pub async fn compute(
    ops: &dyn DockerOps,
    config: &Config,
    tag_overrides: &BTreeMap<String, String>,
    services_filter: Option<&[String]>,
    secrets: Option<&SecretsBundle>,
    force: bool,
) -> Result<DiffReport, DiffError> {
    // Snapshot every host's yoink-managed containers in parallel —
    // for an N-host fleet this is one round-trip instead of N. Same
    // fan-out shape `deploy::reconcile` and the prune path use.
    let snapshot: BTreeMap<String, Vec<ContainerInfo>> = {
        let futs = config.fleet().into_iter().map(|host| async move {
            let containers = ops
                .list_containers_by_label(&host, "yoink.managed=true")
                .await
                .map_err(|source| DiffError::Docker {
                    host: host.address.clone(),
                    error: source,
                })?;
            Ok::<_, DiffError>((host.address, containers))
        });
        futures_util::future::try_join_all(futs)
            .await?
            .into_iter()
            .collect()
    };

    let selected: BTreeSet<&str> = match services_filter {
        Some(f) => f.iter().map(String::as_str).collect(),
        None => config.service_names().collect(),
    };

    let mut services = Vec::new();
    // Track which containers we've claimed. Anything left at the end
    // becomes an orphan.
    let mut owned: BTreeSet<(String, String)> = BTreeSet::new();

    for svc in &config.services {
        if !selected.contains(svc.name.as_str()) {
            continue;
        }
        let tag = tag_overrides
            .get(&svc.name)
            .cloned()
            .or_else(|| svc.tag.clone())
            .ok_or(DeployError::TagMissing {
                service: svc.name.clone(),
            })?;
        let desired_spec = build_desired_spec(config, svc, &tag, secrets)?;
        let desired_hash = docker::compute_spec_hash(&desired_spec);
        let desired_image = image::image_reference(&svc.image, &tag);

        for target in config.fleet_for(svc) {
            let host = target.address.clone();
            let containers = snapshot.get(&host).map_or(&[][..], Vec::as_slice);

            // Same classification the reconcile skip uses
            // (`deploy::host_spec_state`), so the dry-run reports what
            // `yoink up` will do. Claim every desired-spec replica
            // that's already running with the matching spec_hash.
            let state = deploy::host_spec_state(containers, svc, &desired_hash);
            for name in &state.present {
                owned.insert((host.clone(), name.clone()));
            }

            let change = if state.all_present() && state.extras.is_empty() {
                ChangeKind::NoOp {
                    current_hash: desired_hash.clone(),
                }
            } else if state.all_present() {
                // `yoink up` stops these, so they are part of the
                // plan and not orphans.
                for name in &state.extras {
                    owned.insert((host.clone(), name.clone()));
                }
                ChangeKind::Cleanup {
                    current_hash: desired_hash.clone(),
                    stop: state.extras,
                }
            } else {
                // CREATE vs UPDATE: is there *any* running container
                // labeled for this service? If yes, `yoink up` swaps
                // them all. Claim each one, not only the first: with
                // `replicas: 2` the other old replica was an orphan.
                let running: Vec<&ContainerInfo> = containers
                    .iter()
                    .filter(|c| {
                        c.yoink_service.as_deref() == Some(svc.name.as_str()) && c.is_running()
                    })
                    .collect();
                for c in &running {
                    owned.insert((host.clone(), c.name.clone()));
                }
                match running.first() {
                    None => ChangeKind::Create {
                        desired_image: desired_image.clone(),
                    },
                    Some(c) => {
                        let fields = inspect_field_diff(
                            ops,
                            &target,
                            &c.name,
                            svc,
                            &tag,
                            &desired_hash,
                            secrets,
                        )
                        .await
                        .unwrap_or_default();
                        ChangeKind::Update {
                            current_hash: c.yoink_spec_hash.clone().unwrap_or_default(),
                            current_image: c.image.clone(),
                            desired_image: desired_image.clone(),
                            fields,
                        }
                    }
                }
            };
            services.push(ServiceDiff {
                service: svc.name.clone(),
                host,
                tag: tag.clone(),
                desired_hash: desired_hash.clone(),
                change,
            });
        }
    }

    let hooks = planned_hooks(config, &services, force);

    services.extend(relay_diffs(
        config,
        tag_overrides,
        services_filter,
        &snapshot,
    ));

    // With `--service`, the plan covers only the selected services, so
    // only their containers can be orphans. The containers of the other
    // services are outside the plan, not orphans.
    // The admin relay belongs to the proxy, see `prune::classify`.
    let proxy_enabled = config.proxy_enabled();
    // A probe is not an orphan: a running probe belongs to a deploy,
    // and `yoink prune` removes a leaked one.
    let in_scope = |c: &ContainerInfo| {
        if crate::docker_ops::is_probe(c) {
            return false;
        }
        if crate::proxy::relay::is_relay(c) {
            return services_filter.is_none() && !proxy_enabled;
        }
        services_filter.is_none()
            || c.yoink_service
                .as_deref()
                .is_some_and(|s| selected.contains(s))
    };
    let mut orphans = Vec::new();
    for (host, containers) in &snapshot {
        for c in containers {
            if in_scope(c) && !owned.contains(&(host.clone(), c.name.clone())) {
                orphans.push(OrphanContainer {
                    host: host.clone(),
                    name: c.name.clone(),
                    service: c.yoink_service.clone(),
                });
            }
        }
    }

    Ok(DiffReport {
        services,
        orphans,
        hooks,
    })
}

/// The hooks that `yoink up` runs for the plan in `rows`, in run order.
/// The top-level hooks run on each run. The hooks of a service run only
/// when it gets new replicas: a row of it is a create or an update. A
/// cleanup or a no-op runs no service hooks, the same as in
/// `deploy::reconcile`. With `force` (`yoink up --force`), each service
/// with a row deploys again, so its hooks run.
fn planned_hooks(config: &Config, rows: &[ServiceDiff], force: bool) -> Vec<PlannedHook> {
    let plan = |phase: HookPhase, service: Option<&ServiceConfig>, hooks: &[HookSpec]| {
        hooks
            .iter()
            .map(|hook| {
                let (kind, host) = if hook.is_subprocess() {
                    (HookKind::Subprocess, None)
                } else {
                    let host = deploy::hook_target(config, service).map(|(host, _)| host.address);
                    (HookKind::Container, host)
                };
                PlannedHook {
                    phase: phase.key(),
                    service: service.map(|s| s.name.clone()),
                    name: hook.name.clone(),
                    kind,
                    host,
                }
            })
            .collect::<Vec<_>>()
    };
    let changed = |svc: &ServiceConfig| {
        rows.iter().any(|d| {
            d.service == svc.name
                && (force
                    || matches!(
                        d.change,
                        ChangeKind::Create { .. } | ChangeKind::Update { .. }
                    ))
        })
    };
    let mut out = plan(HookPhase::PreDeploy, None, &config.hooks.pre_deploy);
    for svc in config.services.iter().filter(|s| changed(s)) {
        out.extend(plan(HookPhase::PreDeploy, Some(svc), &svc.pre_deploy));
        out.extend(plan(HookPhase::PostDeploy, Some(svc), &svc.post_deploy));
    }
    out.extend(plan(HookPhase::PostDeploy, None, &config.hooks.post_deploy));
    out
}

/// One row per proxy host where `yoink up` creates or replaces the
/// admin relay: it is missing, it does not run, or its spec hash is not
/// [`relay_spec_hash`] for the relay image. Each reconcile with the
/// proxy on, scoped or not, does this (see `crate::deploy`). The relay
/// image is the image of the running proxy, or the configured image
/// when no proxy runs. A run that does not deploy the proxy keeps a
/// running relay at any spec. A relay that stays gets no row.
fn relay_diffs(
    config: &Config,
    tag_overrides: &BTreeMap<String, String>,
    services_filter: Option<&[String]>,
    snapshot: &BTreeMap<String, Vec<ContainerInfo>>,
) -> Vec<ServiceDiff> {
    use crate::proxy::relay::{
        RELAY_NAME, RelayImage, is_relay, relay_spec_hash, run_selects_proxy,
    };
    let Some(configured) = RelayImage::of(config, tag_overrides) else {
        return Vec::new();
    };
    let Some(proxy) = config.service(crate::config::PROXY_SERVICE_NAME) else {
        return Vec::new();
    };
    let selects_proxy = run_selects_proxy(services_filter);
    let mut out = Vec::new();
    for target in config.fleet_for(proxy) {
        let containers = snapshot.get(&target.address).map_or(&[][..], Vec::as_slice);
        let relay = containers.iter().find(|c| is_relay(c));
        if !selects_proxy && relay.is_some_and(ContainerInfo::is_running) {
            continue;
        }
        let running_proxy = containers.iter().find(|c| {
            c.yoink_service.as_deref() == Some(crate::config::PROXY_SERVICE_NAME)
                && c.is_running()
                && !c.image.is_empty()
        });
        let relay_image =
            running_proxy.map_or_else(|| configured.clone(), |p| RelayImage::parse(&p.image));
        let desired_hash = relay_spec_hash(&relay_image);
        let desired_image = relay_image.reference();
        let change = match relay {
            None => ChangeKind::Create {
                desired_image: desired_image.clone(),
            },
            Some(c) if c.is_running() && c.yoink_spec_hash.as_deref() == Some(&desired_hash) => {
                continue;
            }
            Some(c) => ChangeKind::Update {
                current_hash: c.yoink_spec_hash.clone().unwrap_or_default(),
                current_image: c.image.clone(),
                desired_image: desired_image.clone(),
                fields: FieldDiff::default(),
            },
        };
        out.push(ServiceDiff {
            service: RELAY_NAME.to_string(),
            host: target.address.clone(),
            tag: relay_image.tag.clone(),
            desired_hash: desired_hash.clone(),
            change,
        });
    }
    out
}

/// Inspect the running container and return a key-only diff against the
/// desired spec. Errors are swallowed (`Default::default()` returned) —
/// the dry-run is informational and the hash drift is still authoritative.
async fn inspect_field_diff(
    ops: &dyn DockerOps,
    host: &Host,
    container: &str,
    service: &crate::config::ServiceConfig,
    tag: &str,
    desired_hash: &str,
    secrets: Option<&SecretsBundle>,
) -> Result<FieldDiff, DockerError> {
    let detail = ops.inspect_container(host, container).await?;
    let desired_env = deploy::build_env(service, secrets);
    let desired_labels = deploy::build_labels(service, tag, desired_hash);
    let mut diff = field_diff_scoped(
        service,
        &detail.env_map(),
        &detail.labels,
        &desired_env,
        &desired_labels,
    );

    // Mounts: extract the "source" part from each side and compare as sets.
    // Running container: mounts are "src → dst [mode]" strings; take the
    // prefix before " → " as the source key.
    // Desired spec: `service.run.binds` are "src:dst[:mode]"; take the first
    // colon-separated field. `service.run.volumes` are "name:dst"; take the name.
    let current_mounts: BTreeSet<String> = detail
        .mounts
        .iter()
        .filter_map(|m| m.split_once(" → ").map(|(src, _)| src.to_string()))
        .collect();
    let desired_mounts: BTreeSet<String> = service
        .run
        .binds
        .iter()
        .map(|b| {
            // Take only the host-path prefix (before the first `:`)
            // so we can compare mounts as plain source paths.
            b.split_once(':')
                .map_or(b.as_str(), |(src, _)| src)
                .to_string()
        })
        .chain(service.run.volumes.iter().map(|v| {
            v.split_once(':')
                .map_or(v.as_str(), |(name, _)| name)
                .to_string()
        }))
        .collect();
    diff.mounts_added = desired_mounts
        .difference(&current_mounts)
        .cloned()
        .collect();
    diff.mounts_removed = current_mounts
        .difference(&desired_mounts)
        .cloned()
        .collect();

    (diff.publish_added, diff.publish_removed) = publish_drift(&detail.ports, &service.run.publish);

    diff.memory_changed = memory_change(service.run.options.memory.as_deref(), detail.memory_bytes);

    Ok(diff)
}

/// The `run.publish` entries the running container lacks, and the
/// published ports it has that `run.publish` lacks. `running` is
/// `ContainerDetail.ports`: `[ip:]host_port:container_port/proto`, no
/// wildcard ip, IPv6 in brackets. `normalize_publish` puts `desired`
/// in the same form, so a publish pinned to a host ip does not drift.
fn publish_drift(running: &[String], desired: &[String]) -> (Vec<String>, Vec<String>) {
    let running: BTreeSet<String> = running
        .iter()
        .filter(|p| !p.starts_with("(unpublished)"))
        .cloned()
        .collect();
    let desired: BTreeSet<String> = desired
        .iter()
        .map(|p| crate::base::run_args::normalize_publish(p))
        .collect();
    (
        desired.difference(&running).cloned().collect(),
        running.difference(&desired).cloned().collect(),
    )
}

/// The memory limit drift as `"running → desired"`, or `None`. Docker
/// reports no limit as `0`, and `memory: "0"` also means no limit, so
/// both sides treat a limit of `0` as none.
fn memory_change(desired: Option<&str>, running: Option<i64>) -> Option<String> {
    let desired = desired
        .and_then(|m| crate::base::run_args::parse_memory(m).ok())
        .filter(|&b| b > 0);
    let running = running.filter(|&b| b > 0);
    if desired == running {
        return None;
    }
    let fmt_mem = |b: Option<i64>| match b {
        None => "unlimited".to_string(),
        Some(n) => crate::features::output::format_bytes(n),
    };
    Some(format!("{} → {}", fmt_mem(running), fmt_mem(desired)))
}

/// Pure-function part of `inspect_field_diff`: given current vs desired
/// env+labels (already loaded), produce the operator-facing field diff,
/// filtered down to keys yoink would actually set.
///
/// The scoping matters because the running container's env always
/// carries image-inherited entries (`PATH`, `SSL_CERT_FILE`, locale
/// vars, …) and the running container's labels carry image-baked OCI
/// annotations (`LABEL service=foo` from a Dockerfile, `org.openconta-
/// iners.image.*`). yoink doesn't manage any of those, so they
/// shouldn't show as drift — they'd flood the modal with permanent
/// red `-` lines. The contract is "yoink reports drift on what it
/// sets": for env that's `service.env` + declared `secrets:` + LHS
/// of `env_from_secrets:`; for labels that's anything starting with
/// `yoink.` or anything the operator declared in `service.labels`.
fn field_diff_scoped(
    service: &crate::config::ServiceConfig,
    current_env: &BTreeMap<String, String>,
    current_labels: &BTreeMap<String, String>,
    desired_env: &BTreeMap<String, String>,
    desired_labels: &BTreeMap<String, String>,
) -> FieldDiff {
    let managed_env: BTreeSet<String> = service
        .env
        .keys()
        .cloned()
        .chain(service.secrets.iter().cloned())
        .chain(service.env_from_secrets.keys().cloned())
        .collect();
    let (mut env_added, mut env_removed, mut env_changed) = diff_kv(current_env, desired_env);
    env_added.retain(|k| managed_env.contains(k));
    env_removed.retain(|k| managed_env.contains(k));
    env_changed.retain(|k| managed_env.contains(k));

    let user_labels: BTreeSet<String> = service.labels.keys().cloned().collect();
    let label_in_scope = |k: &String| {
        (k.starts_with("yoink.") || user_labels.contains(k)) && !is_yoink_internal_label(k)
    };
    let (mut labels_added, mut labels_removed, mut labels_changed) =
        diff_kv(current_labels, desired_labels);
    labels_added.retain(&label_in_scope);
    labels_removed.retain(&label_in_scope);
    labels_changed.retain(&label_in_scope);

    FieldDiff {
        env_added,
        env_removed,
        env_changed,
        labels_added,
        labels_removed,
        labels_changed,
        // Mounts, ports, memory, and replicas are populated by the
        // async `inspect_field_diff` caller that has the full RunSpec;
        // `field_diff_scoped` is the pure env+label subset.
        mounts_added: Vec::new(),
        mounts_removed: Vec::new(),
        publish_added: Vec::new(),
        publish_removed: Vec::new(),
        memory_changed: None,
        replicas_changed: None,
    }
}

/// Yoink-internal labels suppressed from the field diff. These are
/// either represented by other parts of the diff (`yoink.version`,
/// `yoink.spec_hash` ↔ the tag and `spec_hash` columns) or by design
/// absent from `build_labels` (`yoink.deployed-*` audit labels — see
/// `deploy::audit_labels`).
fn is_yoink_internal_label(k: &str) -> bool {
    matches!(k, "yoink.version" | "yoink.spec_hash") || k.starts_with("yoink.deployed-")
}

fn diff_kv(
    current: &BTreeMap<String, String>,
    desired: &BTreeMap<String, String>,
) -> (Vec<String>, Vec<String>, Vec<String>) {
    let mut added = Vec::new();
    let mut changed = Vec::new();
    for (k, v) in desired {
        match current.get(k) {
            None => added.push(k.clone()),
            Some(cv) if cv != v => changed.push(k.clone()),
            _ => {}
        }
    }
    let removed: Vec<String> = current
        .keys()
        .filter(|k| !desired.contains_key(*k))
        .cloned()
        .collect();
    (added, removed, changed)
}

// ---------------------------------------------------------------------
// Rendering — three formats (text default, markdown for PR comments,
// json for machine consumers).
// ---------------------------------------------------------------------

#[derive(Debug, Clone, Copy, Default)]
pub enum Format {
    #[default]
    Text,
    Markdown,
    Json,
}

impl DiffReport {
    /// Render in the requested format. JSON serialization can't fail
    /// for our types, but if it ever did we surface the error inline
    /// rather than panicking.
    #[must_use]
    pub fn render(&self, format: Format) -> String {
        match format {
            Format::Text => self.render_text(),
            Format::Markdown => self.render_markdown(),
            Format::Json => serde_json::to_string_pretty(self)
                .unwrap_or_else(|e| format!("{{\"error\":\"{e}\"}}")),
        }
    }

    fn render_text(&self) -> String {
        use std::fmt::Write;
        let mut out = String::new();
        let _ = writeln!(out, "yoink up — dry run (no changes will be made)\n");

        let by_host = group_by_host(&self.services);
        for (host, rows) in &by_host {
            let _ = writeln!(out, "{host}");
            for d in rows {
                let _ = writeln!(out, "  {}", text_row(d));
            }
            let _ = writeln!(out);
        }

        if !self.hooks.is_empty() {
            let _ = writeln!(out, "hooks that would run:");
            for h in &self.hooks {
                let _ = writeln!(
                    out,
                    "  {:12} {:24} {}",
                    h.phase,
                    hook_label(h),
                    hook_where(h)
                );
            }
            let _ = writeln!(out);
        }

        if !self.orphans.is_empty() {
            let _ = writeln!(out, "orphan containers (run `yoink prune` to remove):");
            for o in &self.orphans {
                let label = match &o.service {
                    Some(s) => format!("{} (service={s})", o.name),
                    None => o.name.clone(),
                };
                let _ = writeln!(out, "  - {}@{label}", o.host);
            }
            let _ = writeln!(out);
        }

        let _ = writeln!(out, "Plan: {}", self.summary().plan_counts(", "));
        out
    }

    fn render_markdown(&self) -> String {
        use std::fmt::Write;
        let mut out = String::new();
        let s = self.summary();
        let _ = writeln!(out, "### yoink dry-run\n");
        let _ = writeln!(out, "**Plan:** {}\n", s.plan_counts(" · "));

        let by_host = group_by_host(&self.services);
        for (host, rows) in &by_host {
            let _ = writeln!(out, "#### `{host}`\n");
            let _ = writeln!(out, "| | service | spec | image |");
            let _ = writeln!(out, "|---|---|---|---|");
            for d in rows {
                let (icon, spec, image) = markdown_cells(d);
                let _ = writeln!(out, "| {icon} | `{}` | {spec} | {image} |", d.service);
            }
            let _ = writeln!(out);
        }

        if !self.hooks.is_empty() {
            let _ = writeln!(out, "**Hooks that would run:**\n");
            for h in &self.hooks {
                let _ = writeln!(out, "- `{}` `{}` {}", h.phase, hook_label(h), hook_where(h));
            }
            let _ = writeln!(out);
        }

        if !self.orphans.is_empty() {
            // Collapse to keep the PR comment scannable when the host
            // has accumulated old generations between prunes.
            let _ = writeln!(
                out,
                "<details><summary>{} orphan container{} (run <code>yoink prune</code> to remove)</summary>\n",
                self.orphans.len(),
                if self.orphans.len() == 1 { "" } else { "s" }
            );
            for o in &self.orphans {
                let svc = o.service.as_deref().unwrap_or("?");
                let _ = writeln!(out, "- `{}@{}` (service: `{svc}`)", o.host, o.name);
            }
            let _ = writeln!(out, "\n</details>\n");
        }

        if !self.has_changes() {
            let _ = writeln!(out, "_No changes._");
        }
        out
    }
}

/// `service/name` for a service hook, `name` for a top-level hook.
fn hook_label(h: &PlannedHook) -> String {
    match &h.service {
        Some(service) => format!("{service}/{}", h.name),
        None => h.name.clone(),
    }
}

/// Where the hook runs: in a container on a host, or as a subprocess
/// on the computer that runs yoink.
fn hook_where(h: &PlannedHook) -> String {
    match (h.kind, &h.host) {
        (HookKind::Container, Some(host)) => format!("(container on {host})"),
        (HookKind::Container, None) => "(error: container hook with no host to run on)".into(),
        (HookKind::Subprocess, _) => "(subprocess on this computer)".to_string(),
    }
}

fn group_by_host(rows: &[ServiceDiff]) -> BTreeMap<&str, Vec<&ServiceDiff>> {
    let mut by: BTreeMap<&str, Vec<&ServiceDiff>> = BTreeMap::new();
    for d in rows {
        by.entry(d.host.as_str()).or_default().push(d);
    }
    by
}

fn short(h: &str) -> &str {
    &h[..h.len().min(7)]
}

fn text_row(d: &ServiceDiff) -> String {
    match &d.change {
        ChangeKind::Create { desired_image } => {
            format!("+ {:18} (new)              {desired_image}", d.service)
        }
        ChangeKind::Update {
            current_hash,
            current_image,
            desired_image,
            fields,
        } => {
            let head = format!(
                "~ {:18} {} → {}",
                d.service,
                short(current_hash),
                short(&d.desired_hash),
            );
            let mut detail_lines = Vec::new();
            // Image line — only when the image reference actually changed.
            if current_image != desired_image {
                detail_lines.push(format!("  image:    {current_image} → {desired_image}"));
            }
            // Per-field detail lines from the inspect diff.
            detail_lines.extend(field_diff_lines(fields));
            if detail_lines.is_empty() {
                head
            } else {
                format!("{head}\n{}", detail_lines.join("\n"))
            }
        }
        ChangeKind::Cleanup { current_hash, stop } => format!(
            "- {:18} {}              (at spec; stop {} extra)\n  stop:     {}",
            d.service,
            short(current_hash),
            stop.len(),
            stop.join(", ")
        ),
        ChangeKind::NoOp { current_hash } => format!(
            "= {:18} {}              (no change)",
            d.service,
            short(current_hash)
        ),
    }
}

/// Render a `FieldDiff` as a compact list of indented detail lines (each
/// prefixed with two spaces so they sit under the `~ service` header).
/// Each entry names the field and uses a short verb — "added", "removed",
/// or "changed" — so the operator can scan the column quickly without
/// parsing `+`/`-` sigils. Returns an empty `Vec` when the diff is empty.
fn field_diff_lines(fields: &FieldDiff) -> Vec<String> {
    if fields.is_empty() {
        return Vec::new();
    }
    let indent = "  ";
    let mut lines = Vec::new();

    // Env: one line listing all changed keys with verb-per-key format.
    let mut env_parts: Vec<String> = Vec::new();
    for k in &fields.env_added {
        env_parts.push(format!("{k} added"));
    }
    for k in &fields.env_removed {
        env_parts.push(format!("{k} removed"));
    }
    for k in &fields.env_changed {
        env_parts.push(format!("{k} changed"));
    }
    if !env_parts.is_empty() {
        lines.push(format!("{indent}env:      {}", env_parts.join(", ")));
    }

    // Mounts: one line for added, one for removed.
    if !fields.mounts_added.is_empty() || !fields.mounts_removed.is_empty() {
        let mut parts: Vec<String> = Vec::new();
        for m in &fields.mounts_added {
            parts.push(format!("+ {m}"));
        }
        for m in &fields.mounts_removed {
            parts.push(format!("- {m}"));
        }
        lines.push(format!("{indent}mounts:   {}", parts.join(", ")));
    }

    // Publish ports.
    if !fields.publish_added.is_empty() || !fields.publish_removed.is_empty() {
        let mut parts: Vec<String> = Vec::new();
        for p in &fields.publish_added {
            parts.push(format!("+ {p}"));
        }
        for p in &fields.publish_removed {
            parts.push(format!("- {p}"));
        }
        lines.push(format!("{indent}ports:    {}", parts.join(", ")));
    }

    // Memory.
    if let Some(mem) = &fields.memory_changed {
        lines.push(format!("{indent}memory:   {mem}"));
    }

    // Replicas.
    if let Some(rep) = &fields.replicas_changed {
        lines.push(format!("{indent}replicas: {rep}"));
    }

    // Labels: keep them compact on a single line since most operators
    // won't have label churn and the keys are usually short.
    let mut label_parts: Vec<String> = Vec::new();
    for k in &fields.labels_added {
        label_parts.push(format!("+ {k}"));
    }
    for k in &fields.labels_removed {
        label_parts.push(format!("- {k}"));
    }
    for k in &fields.labels_changed {
        label_parts.push(format!("~ {k}"));
    }
    if !label_parts.is_empty() {
        lines.push(format!("{indent}labels:   {}", label_parts.join(", ")));
    }

    lines
}

fn markdown_cells(d: &ServiceDiff) -> (&'static str, String, String) {
    match &d.change {
        ChangeKind::Create { desired_image } => ("🟢", "new".into(), format!("`{desired_image}`")),
        ChangeKind::Update {
            current_hash,
            current_image,
            desired_image,
            fields: _,
        } => (
            "🟡",
            format!("`{}` → `{}`", short(current_hash), short(&d.desired_hash)),
            format!("`{current_image}` → `{desired_image}`"),
        ),
        ChangeKind::Cleanup { current_hash, stop } => (
            "🟠",
            format!("`{}` (unchanged)", short(current_hash)),
            format!(
                "stop {}",
                stop.iter()
                    .map(|n| format!("`{n}`"))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        ),
        ChangeKind::NoOp { current_hash } => (
            "⚪",
            format!("`{}` (unchanged)", short(current_hash)),
            "_(unchanged)_".into(),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;

    fn diff_with(services: Vec<ServiceDiff>, orphans: Vec<OrphanContainer>) -> DiffReport {
        DiffReport {
            services,
            orphans,
            hooks: Vec::new(),
        }
    }

    fn create(svc: &str, host: &str, image: &str) -> ServiceDiff {
        ServiceDiff {
            service: svc.into(),
            host: host.into(),
            tag: "v1".into(),
            desired_hash: "abcdef0123".into(),
            change: ChangeKind::Create {
                desired_image: image.into(),
            },
        }
    }

    fn update(svc: &str, host: &str) -> ServiceDiff {
        ServiceDiff {
            service: svc.into(),
            host: host.into(),
            tag: "v2".into(),
            desired_hash: "deadbeef00".into(),
            change: ChangeKind::Update {
                current_hash: "0123456789".into(),
                current_image: "img:v1".into(),
                desired_image: "img:v2".into(),
                fields: FieldDiff::default(),
            },
        }
    }

    fn noop(svc: &str, host: &str) -> ServiceDiff {
        ServiceDiff {
            service: svc.into(),
            host: host.into(),
            tag: "v3".into(),
            desired_hash: "cafef00ddd".into(),
            change: ChangeKind::NoOp {
                current_hash: "cafef00ddd".into(),
            },
        }
    }

    fn cleanup(svc: &str, host: &str, stop: &[&str]) -> ServiceDiff {
        ServiceDiff {
            service: svc.into(),
            host: host.into(),
            tag: "v3".into(),
            desired_hash: "cafef00ddd".into(),
            change: ChangeKind::Cleanup {
                current_hash: "cafef00ddd".into(),
                stop: stop.iter().map(|s| (*s).to_string()).collect(),
            },
        }
    }

    #[test]
    fn cleanup_counts_as_a_change_and_renders_the_containers_to_stop() {
        let r = diff_with(
            vec![
                noop("a", "h1"),
                cleanup("web", "h1", &["web-0ld0ld0", "web-cafef00-2"]),
            ],
            vec![],
        );
        assert_eq!(r.summary().cleanup, 1);
        assert_eq!(r.summary().noop, 1);
        assert!(r.has_changes());

        let t = r.render(Format::Text);
        assert!(t.contains("- web"), "got: {t}");
        assert!(t.contains("stop 2 extra"), "got: {t}");
        assert!(
            t.contains("stop:     web-0ld0ld0, web-cafef00-2"),
            "got: {t}"
        );
        assert!(
            t.contains("Plan: 0 to create, 0 to update, 1 to clean up, 1 unchanged, 0 orphan"),
            "got: {t}"
        );

        let m = r.render(Format::Markdown);
        assert!(m.contains("1 to clean up"), "got: {m}");
        assert!(
            m.contains("| `web` | `cafef00` (unchanged) | stop `web-0ld0ld0`, `web-cafef00-2` |"),
            "got: {m}"
        );
        assert!(!m.contains("_No changes._"), "got: {m}");

        let j: serde_json::Value = serde_json::from_str(&r.render(Format::Json)).unwrap();
        assert_eq!(j["services"][1]["change"]["kind"], "cleanup");
        assert_eq!(j["services"][1]["change"]["stop"][0], "web-0ld0ld0");
    }

    /// `yoink up --service api --dry-run` listed the containers of the
    /// other declared services as orphans, because the plan only claims
    /// the containers of the selected services.
    #[tokio::test]
    async fn compute_with_service_filter_ignores_other_services() {
        let cfg = crate::config::Config::parse_str(
            r"
hosts:
  - { address: host-a, user: deploy }
services:
  - name: api
    image: registry.example.com/api
    tag: latest
    run: {}
  - name: web
    image: registry.example.com/web
    tag: latest
    run: {}
",
        )
        .unwrap();
        let api = &cfg.services[0];
        let hash =
            docker::compute_spec_hash(&build_desired_spec(&cfg, api, "latest", None).unwrap());
        let api_name = deploy::container_name("api", &hash, 0, 1);
        let api_old = deploy::container_name("api", &"b".repeat(64), 0, 1);
        let ops = crate::docker_ops::FakeDockerOps::new();
        ops.push_list_containers(Ok(vec![
            running("api", &api_name, &hash, "running"),
            running("api", &api_old, &"b".repeat(64), "exited"),
            running("web", "web-cafef00", &"c".repeat(64), "running"),
        ]));
        let filter = ["api".to_string()];
        let report = compute(&ops, &cfg, &BTreeMap::new(), Some(&filter), None, false)
            .await
            .unwrap();
        let orphans: Vec<&str> = report.orphans.iter().map(|o| o.name.as_str()).collect();
        assert_eq!(orphans, [api_old.as_str()]);
    }

    /// The admin relay has no `yoink.service`, so the plan claims it for
    /// no service. It belongs to the proxy and is not an orphan while
    /// the proxy is on.
    #[tokio::test]
    async fn admin_relay_is_an_orphan_only_without_the_proxy() {
        use crate::proxy::relay::RELAY_NAME;
        async fn orphans(yaml: &str, relay: ContainerInfo) -> Vec<String> {
            let cfg = crate::config::Config::parse_str(yaml).unwrap();
            let ops = crate::docker_ops::FakeDockerOps::new();
            ops.push_list_containers(Ok(vec![relay]));
            let report = compute(&ops, &cfg, &BTreeMap::new(), None, None, false)
                .await
                .unwrap();
            report.orphans.into_iter().map(|o| o.name).collect()
        }
        let relay = ContainerInfo {
            yoink_service: None,
            ..running("", RELAY_NAME, "r", "running")
        };
        let routed = "hosts:\n  - { address: host-a, user: deploy }\nservices:\n  - name: api\n    \
                      image: img\n    tag: v1\n    domain: api.example.com\n    run: { port: 8080 }\n";
        assert!(orphans(routed, relay.clone()).await.is_empty());
        let plain = "hosts:\n  - { address: host-a, user: deploy }\nservices:\n  - name: api\n    \
                     image: img\n    tag: v1\n    run: {}\n";
        assert_eq!(orphans(plain, relay).await, [RELAY_NAME]);
    }

    /// Probes have `yoink.managed=true` but no `yoink.service`. The
    /// dry-run does not list them as orphans, running or stopped.
    #[tokio::test]
    async fn probes_are_not_orphans() {
        let cfg = crate::config::Config::parse_str(
            "hosts:\n  - { address: host-a, user: deploy }\nservices:\n  - name: api\n    \
             image: img\n    tag: v1\n    run: {}\n",
        )
        .unwrap();
        let probe = |name: &str, state: &str| ContainerInfo {
            yoink_service: None,
            ..running("", name, "p", state)
        };
        let ops = crate::docker_ops::FakeDockerOps::new();
        ops.push_list_containers(Ok(vec![
            probe("yoink-probe-api-1", "running"),
            probe("yoink-tcp-probe-api-2", "exited"),
            running("old", "old-abc", "h", "running"),
        ]));
        let report = compute(&ops, &cfg, &BTreeMap::new(), None, None, false)
            .await
            .unwrap();
        let names: Vec<String> = report.orphans.into_iter().map(|o| o.name).collect();
        assert_eq!(names, ["old-abc"]);
    }

    /// Each `yoink up` with the proxy on creates or replaces the admin
    /// relay when it is missing, stopped or at another spec. The
    /// dry-run must show that. A relay at spec gets no row. A run that
    /// does not deploy the proxy keeps a running relay at another spec.
    #[tokio::test]
    async fn dry_run_plans_the_admin_relay() {
        use crate::proxy::relay::{RELAY_NAME, RelayImage, relay_spec_hash};
        async fn relay_rows(
            filter: Option<&[String]>,
            snapshot: Vec<ContainerInfo>,
        ) -> Vec<ServiceDiff> {
            let yaml = "hosts:\n  - { address: host-a, user: deploy }\nservices:\n  - name: api\n    \
                        image: img\n    tag: v1\n    domain: api.example.com\n    run: { port: 8080 }\n";
            let cfg = crate::config::Config::parse_str(yaml).unwrap();
            let ops = crate::docker_ops::FakeDockerOps::new();
            ops.push_list_containers(Ok(snapshot));
            let report = compute(&ops, &cfg, &BTreeMap::new(), filter, None, false)
                .await
                .unwrap();
            report
                .services
                .into_iter()
                .filter(|d| d.service == RELAY_NAME)
                .collect()
        }
        let relay = |hash: &str, state: &str| ContainerInfo {
            yoink_service: None,
            image: "alpine/socat:1.8.1.3".into(),
            ..running("", RELAY_NAME, hash, state)
        };
        let scoped = ["api".to_string()];

        for filter in [None, Some(&scoped[..])] {
            let rows = relay_rows(filter, Vec::new()).await;
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].host, "host-a");
            assert!(
                matches!(&rows[0].change, ChangeKind::Create { desired_image } if desired_image == "caddy:2"),
                "got: {rows:?}"
            );
        }

        // The relay runs the proxy image. The socat relay of the
        // earlier version has another hash and gets an update row.
        let hash = relay_spec_hash(&RelayImage {
            image: "caddy".into(),
            tag: "2".into(),
        });
        for (filter, container) in [
            (None, relay(&hash, "exited")),
            (None, relay("old", "running")),
            (Some(&scoped[..]), relay(&hash, "exited")),
        ] {
            let rows = relay_rows(filter, vec![container]).await;
            assert_eq!(rows.len(), 1, "got: {rows:?}");
            assert!(
                matches!(&rows[0].change, ChangeKind::Update { .. }),
                "got: {rows:?}"
            );
        }

        assert!(
            relay_rows(None, vec![relay(&hash, "running")])
                .await
                .is_empty()
        );
        assert!(
            relay_rows(Some(&scoped), vec![relay("old", "running")])
                .await
                .is_empty()
        );

        // Each run creates a missing relay with the image of the
        // running proxy, not the configured image. A run that deploys
        // the proxy also replaces a relay at the configured image.
        let proxy = ContainerInfo {
            image: "caddy:2.7".into(),
            ..running(
                crate::config::PROXY_SERVICE_NAME,
                "yoink-proxy-abc",
                "p",
                "running",
            )
        };
        for filter in [None, Some(&scoped[..])] {
            let rows = relay_rows(filter, vec![proxy.clone()]).await;
            assert!(
                matches!(&rows[..], [ServiceDiff { change: ChangeKind::Create { desired_image }, .. }] if desired_image == "caddy:2.7"),
                "got: {rows:?}"
            );
        }
        let rows = relay_rows(None, vec![proxy.clone(), relay(&hash, "running")]).await;
        assert!(
            matches!(&rows[..], [ServiceDiff { change: ChangeKind::Update { desired_image, .. }, .. }] if desired_image == "caddy:2.7"),
            "got: {rows:?}"
        );
        let running_hash = relay_spec_hash(&RelayImage {
            image: "caddy".into(),
            tag: "2.7".into(),
        });
        assert!(
            relay_rows(None, vec![proxy, relay(&running_hash, "running")])
                .await
                .is_empty()
        );
    }

    fn running(service: &str, name: &str, hash: &str, state: &str) -> ContainerInfo {
        ContainerInfo {
            host: "host-a".into(),
            name: name.into(),
            image: String::new(),
            state: state.into(),
            status_text: String::new(),
            created_unix: None,
            yoink_service: Some(service.into()),
            yoink_version: None,
            yoink_spec_hash: Some(hash.into()),
            yoink_deployed_by: None,
            yoink_deployed_at: None,
            networks: Vec::new(),
            other_labels: BTreeMap::new(),
        }
    }

    /// The dry-run lists the hooks that `yoink up` runs, in run order:
    /// the top-level hooks always, the hooks of a service only when it
    /// gets new replicas. `web` is at spec, so its hook is not listed.
    #[tokio::test]
    async fn dry_run_lists_the_hooks_that_would_run() {
        let cfg = crate::config::Config::parse_str(
            r#"
hosts:
  - { address: host-a, user: deploy }
  - { address: host-b, user: deploy }
services:
  - name: api
    image: registry.example.com/api
    tag: v2
    hosts: [host-b]
    run: { port: 8080 }
    pre_deploy:
      - name: migrate
        image: registry.example.com/api
        tag: { service: api }
        cmd: [bin/migrate]
    post_deploy:
      - name: smoke
        cmd: [./smoke.sh]
  - name: web
    image: registry.example.com/web
    tag: v1
    hosts: [host-a]
    run: { port: 3000 }
    post_deploy:
      - name: purge
        cmd: [./purge.sh]
hooks:
  pre_deploy:
    - name: dns
      cmd: [terraform, apply]
  post_deploy:
    - name: notify
      image: registry.example.com/notify
      tag: "1"
      cmd: [notify]
"#,
        )
        .unwrap();
        let web = cfg.service("web").unwrap();
        let hash = docker::compute_spec_hash(&build_desired_spec(&cfg, web, "v1", None).unwrap());
        let web_name = deploy::container_name("web", &hash, 0, 1);
        let ops = crate::docker_ops::FakeDockerOps::new();
        ops.push_list_containers(Ok(vec![running("web", &web_name, &hash, "running")]));
        ops.push_list_containers(Ok(Vec::new()));

        let report = compute(&ops, &cfg, &BTreeMap::new(), None, None, false)
            .await
            .unwrap();
        let hook = |phase, service: Option<&str>, name: &str, host: Option<&str>| PlannedHook {
            phase,
            service: service.map(str::to_string),
            name: name.into(),
            kind: if host.is_some() {
                HookKind::Container
            } else {
                HookKind::Subprocess
            },
            host: host.map(str::to_string),
        };
        assert_eq!(
            report.hooks,
            vec![
                hook("pre_deploy", None, "dns", None),
                hook("pre_deploy", Some("api"), "migrate", Some("host-b")),
                hook("post_deploy", Some("api"), "smoke", None),
                hook("post_deploy", None, "notify", Some("host-a")),
            ]
        );

        let text = report.render(Format::Text);
        assert!(text.contains("hooks that would run:"), "got: {text}");
        assert!(
            text.contains("post_deploy  api/smoke                (subprocess on this computer)"),
            "got: {text}"
        );
        assert!(
            text.contains("pre_deploy   api/migrate              (container on host-b)"),
            "got: {text}"
        );
        assert!(!text.contains("purge"), "got: {text}");
        let md = report.render(Format::Markdown);
        assert!(
            md.contains("- `post_deploy` `notify` (container on host-a)"),
            "got: {md}"
        );
        let json: serde_json::Value = serde_json::from_str(&report.render(Format::Json)).unwrap();
        assert_eq!(json["hooks"][3]["phase"], "post_deploy");
        assert!(json["hooks"][3].get("service").is_none());
    }

    /// `yoink up --force` deploys a service at spec again, so its hooks
    /// run. `--dry-run --force` lists them too.
    #[tokio::test]
    async fn dry_run_with_force_lists_the_hooks_of_a_service_at_spec() {
        let cfg = crate::config::Config::parse_str(
            r"
hosts:
  - { address: host-a, user: deploy }
services:
  - name: web
    image: registry.example.com/web
    tag: v1
    run: { port: 3000 }
    post_deploy:
      - name: purge
        cmd: [./purge.sh]
",
        )
        .unwrap();
        let web = cfg.service("web").unwrap();
        let hash = docker::compute_spec_hash(&build_desired_spec(&cfg, web, "v1", None).unwrap());
        let name = deploy::container_name("web", &hash, 0, 1);
        for (force, expected) in [(false, vec![]), (true, vec!["purge".to_string()])] {
            let ops = crate::docker_ops::FakeDockerOps::new();
            ops.push_list_containers(Ok(vec![running("web", &name, &hash, "running")]));
            let report = compute(&ops, &cfg, &BTreeMap::new(), None, None, force)
                .await
                .unwrap();
            let names: Vec<String> = report.hooks.into_iter().map(|h| h.name).collect();
            assert_eq!(names, expected, "force: {force}");
        }
    }

    /// A container hook with no host to run on fails in `yoink up`. The
    /// plan shows an error, not a subprocess.
    #[test]
    fn container_hook_without_a_host_renders_as_an_error() {
        let mut r = diff_with(vec![], vec![]);
        r.hooks = vec![PlannedHook {
            phase: "post_deploy",
            service: None,
            name: "notify".into(),
            kind: HookKind::Container,
            host: None,
        }];
        let text = r.render(Format::Text);
        assert!(
            text.contains("(error: container hook with no host to run on)"),
            "got: {text}"
        );
        assert!(!text.contains("subprocess"), "got: {text}");
        let json: serde_json::Value = serde_json::from_str(&r.render(Format::Json)).unwrap();
        assert_eq!(json["hooks"][0]["kind"], "container");
    }

    /// Without hooks, the JSON plan has no `hooks` key.
    #[test]
    fn json_leaves_out_an_empty_hook_list() {
        let r = diff_with(vec![noop("a", "h1")], vec![]);
        let json: serde_json::Value = serde_json::from_str(&r.render(Format::Json)).unwrap();
        assert!(json.get("hooks").is_none(), "got: {json}");
        assert!(!r.render(Format::Text).contains("hooks"));
    }

    /// A service at spec with an old generation still running is not a
    /// no-op: `yoink up` stops the old container, so the dry-run must
    /// say so. The container is part of the plan, not an orphan. A
    /// stopped old container changes nothing and stays an orphan.
    #[tokio::test]
    async fn compute_reports_cleanup_for_running_extras() {
        let cfg = crate::config::Config::parse_str(
            r"
hosts:
  - { address: host-a, user: deploy }
services:
  - name: api
    image: registry.example.com/api
    tag: latest
    run: { replicas: 2, port: 8080, healthcheck_path: /health }
",
        )
        .unwrap();
        let svc = &cfg.services[0];
        let hash =
            docker::compute_spec_hash(&build_desired_spec(&cfg, svc, "latest", None).unwrap());
        let stale = "b".repeat(64);
        let r0 = deploy::container_name("api", &hash, 0, 2);
        let r1 = deploy::container_name("api", &hash, 1, 2);
        let surplus = deploy::container_name("api", &hash, 2, 3);
        let old = deploy::container_name("api", &stale, 0, 1);

        let at_spec = vec![
            running("api", &r0, &hash, "running"),
            running("api", &r1, &hash, "running"),
        ];

        // Expected replicas plus a surplus replica and an old generation.
        let ops = crate::docker_ops::FakeDockerOps::new();
        let mut containers = at_spec.clone();
        containers.push(running("api", &surplus, &hash, "running"));
        containers.push(running("api", &old, &stale, "running"));
        ops.push_list_containers(Ok(containers));
        let report = compute(&ops, &cfg, &BTreeMap::new(), None, None, false)
            .await
            .unwrap();
        match &report.services[0].change {
            ChangeKind::Cleanup { current_hash, stop } => {
                assert_eq!(current_hash, &hash);
                assert_eq!(stop, &vec![surplus.clone(), old.clone()]);
            }
            other => panic!("expected Cleanup, got {other:?}"),
        }
        assert!(report.orphans.is_empty(), "got: {:?}", report.orphans);
        assert!(report.has_changes());

        // Same host with the old generation already stopped: no-op,
        // and the stopped container is an orphan as before.
        let ops = crate::docker_ops::FakeDockerOps::new();
        let mut containers = at_spec;
        containers.push(running("api", &old, &stale, "exited"));
        ops.push_list_containers(Ok(containers));
        let report = compute(&ops, &cfg, &BTreeMap::new(), None, None, false)
            .await
            .unwrap();
        assert!(matches!(report.services[0].change, ChangeKind::NoOp { .. }));
        assert_eq!(report.orphans.len(), 1);
        assert_eq!(report.orphans[0].name, old);
        assert!(!report.has_changes());
    }

    /// Real host: `yoink up --dry-run` for a new tag of a service with
    /// `replicas: 2` showed the update and also listed one old replica
    /// as an orphan. The update claimed only the first running old
    /// replica. `yoink up` replaces both, so neither is an orphan.
    #[tokio::test]
    async fn update_claims_every_old_replica() {
        let cfg = crate::config::Config::parse_str(
            r"
hosts:
  - { address: host-a, user: deploy }
services:
  - name: api
    image: registry.example.com/api
    tag: latest
    run: { replicas: 2, port: 8080, healthcheck_path: /health }
",
        )
        .unwrap();
        let stale = "b".repeat(64);
        let old0 = deploy::container_name("api", &stale, 0, 2);
        let old1 = deploy::container_name("api", &stale, 1, 2);
        let ops = crate::docker_ops::FakeDockerOps::new();
        ops.push_list_containers(Ok(vec![
            running("api", &old1, &stale, "running"),
            running("api", &old0, &stale, "running"),
        ]));
        let report = compute(&ops, &cfg, &BTreeMap::new(), None, None, false)
            .await
            .unwrap();
        assert!(
            matches!(report.services[0].change, ChangeKind::Update { .. }),
            "got: {:?}",
            report.services[0].change
        );
        assert!(report.orphans.is_empty(), "got: {:?}", report.orphans);
    }

    #[test]
    fn summary_counts_each_kind_plus_orphans() {
        let r = diff_with(
            vec![
                create("a", "h1", "a:v1"),
                update("b", "h1"),
                update("c", "h1"),
                noop("d", "h1"),
            ],
            vec![OrphanContainer {
                host: "h1".into(),
                name: "old".into(),
                service: Some("legacy".into()),
            }],
        );
        let s = r.summary();
        assert_eq!(s.create, 1);
        assert_eq!(s.update, 2);
        assert_eq!(s.noop, 1);
        assert_eq!(s.orphans, 1);
        assert!(r.has_changes());
    }

    #[test]
    fn has_changes_false_when_all_noop() {
        let r = diff_with(vec![noop("a", "h1"), noop("b", "h1")], vec![]);
        assert!(!r.has_changes());
    }

    #[test]
    fn text_render_includes_each_change_kind() {
        let r = diff_with(
            vec![
                create("a", "h1", "a:v1"),
                update("b", "h1"),
                noop("c", "h1"),
            ],
            vec![],
        );
        let t = r.render(Format::Text);
        assert!(t.contains("+ a"));
        assert!(t.contains("~ b"));
        assert!(t.contains("= c"));
        assert!(t.contains("Plan: 1 to create, 1 to update, 1 unchanged, 0 orphan"));
    }

    #[test]
    fn markdown_render_groups_by_host_and_emits_table() {
        let r = diff_with(
            vec![create("a", "h1", "a:v1"), update("b", "h2")],
            vec![OrphanContainer {
                host: "h1".into(),
                name: "ghost".into(),
                service: None,
            }],
        );
        let m = r.render(Format::Markdown);
        assert!(m.contains("### yoink dry-run"));
        assert!(m.contains("#### `h1`"));
        assert!(m.contains("#### `h2`"));
        assert!(m.contains("| `a` |"));
        assert!(m.contains("| `b` |"));
        assert!(m.contains("<details>"));
        assert!(m.contains("orphan"));
        assert!(m.contains("`h1@ghost`"));
    }

    #[test]
    fn json_render_is_valid_json() {
        let r = diff_with(vec![create("a", "h1", "a:v1")], vec![]);
        let j = r.render(Format::Json);
        let parsed: serde_json::Value = serde_json::from_str(&j).unwrap();
        assert_eq!(parsed["services"][0]["service"], "a");
        assert_eq!(parsed["services"][0]["change"]["kind"], "create");
        assert_eq!(parsed["services"][0]["change"]["desired_image"], "a:v1");
    }

    #[test]
    fn no_changes_markdown_says_so() {
        let r = diff_with(vec![noop("a", "h1")], vec![]);
        let m = r.render(Format::Markdown);
        assert!(m.contains("_No changes._"));
    }

    #[test]
    fn text_render_shows_field_diff_under_update() {
        let mut row = update("api", "h1");
        if let ChangeKind::Update { ref mut fields, .. } = row.change {
            fields.env_added = vec!["DATABASE_POOL_SIZE".into()];
            fields.env_changed = vec!["LOG_LEVEL".into()];
            fields.labels_removed = vec!["yoink.caddy.tls".into()];
        }
        let t = diff_with(vec![row], vec![]).render(Format::Text);
        assert!(t.contains("DATABASE_POOL_SIZE added"), "got: {t}");
        assert!(t.contains("LOG_LEVEL changed"), "got: {t}");
        assert!(t.contains("labels:"), "got: {t}");
        assert!(t.contains("- yoink.caddy.tls"), "got: {t}");
    }

    #[test]
    fn text_render_shows_image_on_own_line_when_changed() {
        let row = update("docs", "h1");
        // `update` already sets current_image: "img:v1", desired_image: "img:v2"
        let t = diff_with(vec![row], vec![]).render(Format::Text);
        assert!(t.contains("image:"), "got: {t}");
        assert!(t.contains("img:v1 → img:v2"), "got: {t}");
    }

    #[test]
    fn text_render_shows_mount_and_port_diff() {
        let mut row = update("api", "h1");
        if let ChangeKind::Update { ref mut fields, .. } = row.change {
            fields.mounts_added = vec!["/data/uploads".into()];
            fields.mounts_removed = vec!["/old/path".into()];
            fields.publish_added = vec!["8080:80/tcp".into()];
        }
        let t = diff_with(vec![row], vec![]).render(Format::Text);
        assert!(t.contains("mounts:"), "got: {t}");
        assert!(t.contains("+ /data/uploads"), "got: {t}");
        assert!(t.contains("- /old/path"), "got: {t}");
        assert!(t.contains("ports:"), "got: {t}");
        assert!(t.contains("+ 8080:80/tcp"), "got: {t}");
    }

    #[test]
    fn text_render_shows_memory_diff() {
        let mut row = update("api", "h1");
        if let ChangeKind::Update { ref mut fields, .. } = row.change {
            fields.memory_changed = Some("512 MiB → 1.0 GiB".into());
        }
        let t = diff_with(vec![row], vec![]).render(Format::Text);
        assert!(t.contains("memory:"), "got: {t}");
        assert!(t.contains("512 MiB → 1.0 GiB"), "got: {t}");
    }

    #[test]
    fn is_yoink_internal_label_recognises_audit_and_spec_keys() {
        assert!(is_yoink_internal_label("yoink.version"));
        assert!(is_yoink_internal_label("yoink.spec_hash"));
        assert!(is_yoink_internal_label("yoink.deployed-by"));
        assert!(is_yoink_internal_label("yoink.deployed-at"));
        // Other yoink labels (caddy, custom user labels under yoink.*)
        // remain visible in the diff.
        assert!(!is_yoink_internal_label("yoink.caddy.domain"));
        assert!(!is_yoink_internal_label("yoink.service"));
        assert!(!is_yoink_internal_label(
            "org.opencontainers.image.description"
        ));
    }

    fn service_with_managed_keys() -> crate::config::ServiceConfig {
        let cfg = crate::config::Config::parse_str(
            r#"
hosts:
  - { address: host-a, user: deploy }
services:
  - name: api
    image: registry.example.com/bt-api
    tag: latest
    env:
      LOG_LEVEL: info
      PORT: "8080"
    secrets:
      - DATABASE_URL
    env_from_secrets:
      OTEL_HEADERS: GRAFANA_AUTH
    labels:
      ops.team: platform
    run:
      port: 8080
      healthcheck_path: /health
      healthcheck_timeout: 60s
      drain_timeout: 10s
      options: { memory: 256Mi }
"#,
        )
        .unwrap();
        cfg.services[0].clone()
    }

    #[test]
    fn field_diff_ignores_image_inherited_env() {
        // Container has image-baked vars (PATH, SSL_CERT_FILE, NODE_ENV)
        // alongside the ones yoink set. Desired only carries the
        // yoink-set ones. The image-inherited shouldn't show as
        // env_removed.
        let svc = service_with_managed_keys();
        let mut current_env = BTreeMap::new();
        current_env.insert("PATH".into(), "/usr/local/bin:/usr/bin".into());
        current_env.insert("SSL_CERT_FILE".into(), "/etc/ssl/cert.pem".into());
        current_env.insert("NODE_ENV".into(), "production".into());
        current_env.insert("LOG_LEVEL".into(), "info".into());
        current_env.insert("PORT".into(), "8080".into());
        current_env.insert("DATABASE_URL".into(), "postgres://…".into());
        current_env.insert("OTEL_HEADERS".into(), "Bearer …".into());
        let mut desired_env = current_env.clone();
        desired_env.remove("PATH");
        desired_env.remove("SSL_CERT_FILE");
        desired_env.remove("NODE_ENV");
        let diff = field_diff_scoped(
            &svc,
            &current_env,
            &BTreeMap::new(),
            &desired_env,
            &BTreeMap::new(),
        );
        assert!(diff.env_removed.is_empty(), "got: {:?}", diff.env_removed);
    }

    #[test]
    fn field_diff_still_reports_dropped_managed_env() {
        // Operator removes a key from service.env: that IS drift —
        // make sure the scoping doesn't over-filter and silently
        // hide it.
        let svc = service_with_managed_keys();
        let mut current_env = BTreeMap::new();
        current_env.insert("LOG_LEVEL".into(), "info".into());
        current_env.insert("PORT".into(), "8080".into()); // gone in desired
        current_env.insert("PATH".into(), "/usr/bin".into()); // image, ignored
        let mut desired_env = BTreeMap::new();
        desired_env.insert("LOG_LEVEL".into(), "info".into());
        let diff = field_diff_scoped(
            &svc,
            &current_env,
            &BTreeMap::new(),
            &desired_env,
            &BTreeMap::new(),
        );
        assert_eq!(diff.env_removed, vec!["PORT".to_string()]);
    }

    #[test]
    fn field_diff_ignores_image_baked_labels() {
        // bt-api's Dockerfile carries `LABEL service=backtrack` plus
        // OCI image annotations. Those shouldn't show as drift;
        // operator can't act on them.
        let svc = service_with_managed_keys();
        let mut current_labels = BTreeMap::new();
        current_labels.insert("service".into(), "backtrack".into());
        current_labels.insert(
            "org.opencontainers.image.source".into(),
            "https://example.com".into(),
        );
        current_labels.insert("yoink.managed".into(), "true".into());
        current_labels.insert("yoink.service".into(), "api".into());
        current_labels.insert("ops.team".into(), "platform".into());
        let mut desired_labels = current_labels.clone();
        desired_labels.remove("service");
        desired_labels.remove("org.opencontainers.image.source");
        let diff = field_diff_scoped(
            &svc,
            &BTreeMap::new(),
            &current_labels,
            &BTreeMap::new(),
            &desired_labels,
        );
        assert!(
            diff.labels_removed.is_empty(),
            "got: {:?}",
            diff.labels_removed
        );
    }

    #[test]
    fn field_diff_reports_user_label_change() {
        // A label declared in service.labels is yoink-managed; an
        // operator-side change should still show as drift.
        let svc = service_with_managed_keys();
        let mut current_labels = BTreeMap::new();
        current_labels.insert("ops.team".into(), "platform".into());
        let mut desired_labels = BTreeMap::new();
        desired_labels.insert("ops.team".into(), "infra".into());
        let diff = field_diff_scoped(
            &svc,
            &BTreeMap::new(),
            &current_labels,
            &BTreeMap::new(),
            &desired_labels,
        );
        assert_eq!(diff.labels_changed, vec!["ops.team".to_string()]);
    }

    /// Regression: inspect dropped the host ip, so a publish pinned to
    /// a host ip always showed as drift (`[::1]:80:80/tcp` against
    /// `80:80/tcp`).
    #[test]
    fn publish_drift_matches_pinned_host_ips() {
        let strs = |v: &[&str]| v.iter().map(ToString::to_string).collect::<Vec<_>>();
        let running = strs(&[
            "127.0.0.1:8080:80/tcp",
            "[::1]:9090:90/tcp",
            "443:443/tcp",
            "(unpublished) 5000/tcp",
        ]);
        let desired = strs(&["127.0.0.1:8080:80", "[::1]:9090:90/tcp", "0.0.0.0:443:443"]);
        assert_eq!(publish_drift(&running, &desired), (vec![], vec![]));

        let desired = strs(&["8080:80", "[::1]:9090:90", "443:443"]);
        assert_eq!(
            publish_drift(&running, &desired),
            (strs(&["8080:80/tcp"]), strs(&["127.0.0.1:8080:80/tcp"]))
        );
    }

    #[test]
    fn diff_kv_classifies_added_removed_changed() {
        let mut current = BTreeMap::new();
        current.insert("KEEP".into(), "same".into());
        current.insert("CHANGE".into(), "old".into());
        current.insert("REMOVE".into(), "gone".into());
        let mut desired = BTreeMap::new();
        desired.insert("KEEP".into(), "same".into());
        desired.insert("CHANGE".into(), "new".into());
        desired.insert("ADD".into(), "fresh".into());
        let (added, removed, changed) = diff_kv(&current, &desired);
        assert_eq!(added, vec!["ADD"]);
        assert_eq!(removed, vec!["REMOVE"]);
        assert_eq!(changed, vec!["CHANGE"]);
    }

    /// Regression: `memory: "0"` (no limit) showed permanent drift. The
    /// desired value was `Some(0)`, and the running `0` was filtered out.
    #[test]
    fn memory_zero_matches_a_container_without_a_limit() {
        assert_eq!(memory_change(Some("0"), Some(0)), None);
        assert_eq!(memory_change(Some("0"), None), None);
        assert_eq!(memory_change(None, Some(0)), None);
        assert!(memory_change(Some("512m"), Some(0)).is_some());
        assert_eq!(memory_change(Some("512m"), Some(512 * 1024 * 1024)), None);
    }
}
