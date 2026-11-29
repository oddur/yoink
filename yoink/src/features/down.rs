//! `yoink down`: take a project off its hosts. The opposite of
//! `yoink up`, where `yoink prune` only removes what the config no
//! longer describes.
//!
//! Without `--service`, a down removes on each host every container of
//! each declared service that runs there (the service's `hosts:`), the
//! proxy, the admin relay, and the helper containers of yoink (probes,
//! stopped sidecars; a running sidecar stays, a command uses it). Then it removes each network of `deploy.networks` that no
//! container uses any more. With `--service`, it removes only those
//! services. A down of `yoink-proxy` also removes the relay. A down of a
//! routed service first pushes a Caddy config without its routes, so
//! that its domains stop routing to an upstream that goes away.
//!
//! When the host also runs yoink services that the config does not
//! declare (another config shares the host, or leftovers of a rename),
//! an unscoped down keeps the proxy, the relay, the helpers and the
//! proxy volumes: they can belong to the other config. A scoped down
//! of a routed service refuses such a host: the Caddy push renders the
//! routes of this config only, so it removes the routes of the other
//! config.
//!
//! Volumes stay, unless `--volumes` is set: then the named volumes of
//! the removed services go too. A bind mount is never touched.
//!
//! Per host, the order is: the lock, the Caddy push, the proxy and the
//! relay, the services in reverse dependency order, the helpers, the
//! networks, the volumes, and the release of the lock. Each host has its
//! own lock and its own result: a failure on one host does not stop the
//! others.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use thiserror::Error;

use crate::base::bundle::SecretsBundle;
use crate::base::host::Host;
use crate::config::{Config, ConfigError, PROXY_SERVICE_NAME, ServiceConfig, ServiceKind};
use crate::deploy::lock;
use crate::docker_ops::{ContainerInfo, ContainerState, DockerError, DockerOps, is_probe};
use crate::features::audit::{self, AuditEventKind, AuditSink, RunContext};
use crate::proxy::relay::is_relay;

/// The networks that Docker makes itself. Docker refuses to remove them.
const PREDEFINED_NETWORKS: [&str; 3] = ["bridge", "host", "none"];

/// What the operator asked for.
#[derive(Debug, Clone, Default)]
pub struct DownRequest {
    /// `--service`. Empty: every service.
    pub services: Vec<String>,
    /// `--host`. `None`: every host.
    pub host: Option<String>,
    /// `--volumes`.
    pub volumes: bool,
}

impl DownRequest {
    fn unscoped(&self) -> bool {
        self.services.is_empty()
    }
}

#[derive(Debug, Error)]
pub enum DownError {
    #[error("unknown --service {name:?}; known: {}", known.join(", "))]
    UnknownService { name: String, known: Vec<String> },
    #[error(transparent)]
    Config(#[from] ConfigError),
    #[error("no selected service runs on --host {host:?}")]
    NotOnHost { host: String },
}

/// Why a container is in the plan.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    Proxy,
    Relay,
    Service,
    /// A probe or a sidecar of yoink.
    Helper,
}

/// One container to remove.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedContainer {
    pub name: String,
    pub service: Option<String>,
    pub role: Role,
    /// yoink stops it with `drain` before the remove.
    pub stop: bool,
    pub drain: Duration,
}

/// One network that an unscoped down looked at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedNetwork {
    pub name: String,
    /// Containers on the network that the down does not remove. The
    /// network stays when this is not empty.
    pub blockers: Vec<String>,
}

/// What a down does on one host.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HostPlan {
    /// The routed services whose routes the Caddy push takes out.
    /// Empty: no push.
    pub caddy_push: Vec<String>,
    /// In removal order.
    pub containers: Vec<PlannedContainer>,
    pub networks: Vec<PlannedNetwork>,
    pub volumes: Vec<String>,
    /// Lines for the operator about what stays.
    pub notes: Vec<String>,
    /// Set when yoink does not take the services off this host, with
    /// the reason. Then the plan changes nothing.
    pub refused: Option<String>,
}

impl HostPlan {
    /// True when the down changes nothing on the host.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.refused.is_none()
            && self.caddy_push.is_empty()
            && self.containers.is_empty()
            && self.volumes.is_empty()
            && self.networks.iter().all(|n| !n.blockers.is_empty())
    }
}

/// The plan of one host, or the error that kept yoink from reading it.
#[derive(Debug)]
pub struct HostPlanResult {
    pub host: Host,
    pub plan: Result<HostPlan, DockerError>,
}

/// What a down did on one host. `error` is set when the host failed:
/// the other fields hold what yoink did before the failure.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HostReport {
    pub host: String,
    pub caddy_pushed: bool,
    pub removed_containers: Vec<String>,
    pub removed_networks: Vec<String>,
    /// `(network, containers that are still on it)`.
    pub kept_networks: Vec<(String, Vec<String>)>,
    pub removed_volumes: Vec<String>,
    /// Volumes that Docker refused to remove because a container uses
    /// them.
    pub kept_volumes: Vec<String>,
    pub warnings: Vec<String>,
    pub error: Option<String>,
}

#[derive(Debug, Default)]
pub struct DownReport {
    pub hosts: Vec<HostReport>,
}

impl DownReport {
    /// The hosts that failed.
    pub fn failed(&self) -> impl Iterator<Item = &HostReport> {
        self.hosts.iter().filter(|h| h.error.is_some())
    }
}

/// The audit sinks and the run context of one down.
pub struct DownAudit {
    pub ctx: RunContext,
    /// Per-host events: lock, removals.
    pub host: Arc<dyn AuditSink>,
    /// `RunStarted` and `RunFinished`.
    pub operator: Arc<dyn AuditSink>,
}

/// The selected services and the hosts that the down touches.
struct Selection<'a> {
    unscoped: bool,
    services: Vec<&'a ServiceConfig>,
    hosts: Vec<Host>,
    /// The hosts that get a Caddy push without the selected routes.
    push_hosts: Vec<Host>,
}

impl Selection<'_> {
    fn proxy_selected(&self) -> bool {
        self.services.iter().any(|s| is_proxy(s))
    }

    /// The selected services that run on `host`, in config order.
    fn on_host(&self, config: &Config, host: &Host) -> Vec<&ServiceConfig> {
        self.services
            .iter()
            .copied()
            .filter(|s| config.fleet_for(s).contains(host))
            .collect()
    }
}

fn is_proxy(s: &ServiceConfig) -> bool {
    s.kind == Some(ServiceKind::Proxy)
}

/// Check the flags against the config, and find the hosts. An unknown
/// `--service` or `--host` is an error, so a typo does not turn the
/// down into a no-op.
fn select<'a>(config: &'a Config, req: &DownRequest) -> Result<Selection<'a>, DownError> {
    config.require_hosts()?;
    let fleet = config.require_fleet_matching(req.host.as_deref())?;
    if let Some(name) = req.services.iter().find(|n| config.service(n).is_none()) {
        return Err(DownError::UnknownService {
            name: name.clone(),
            known: config.service_names().map(str::to_string).collect(),
        });
    }
    let unscoped = req.unscoped();
    // The config order is the dependency order, not the order of the
    // flags. Each service is in the list once.
    let services = config
        .selected_services(None)
        .filter(|s| unscoped || req.services.contains(&s.name))
        .collect();
    let mut selection = Selection {
        unscoped,
        services,
        hosts: Vec::new(),
        push_hosts: Vec::new(),
    };
    let routed_selected = selection.services.iter().any(|s| s.is_proxied());
    if !unscoped
        && !selection.proxy_selected()
        && routed_selected
        && config.proxy_enabled()
        && let Some(proxy) = config.service(PROXY_SERVICE_NAME)
    {
        let proxy_hosts = config.fleet_for(proxy);
        selection.push_hosts = fleet
            .iter()
            .filter(|h| proxy_hosts.contains(h))
            .cloned()
            .collect();
    }
    selection.hosts = fleet
        .into_iter()
        .filter(|h| {
            unscoped || !selection.on_host(config, h).is_empty() || selection.push_hosts.contains(h)
        })
        .collect();
    if selection.hosts.is_empty() {
        return Err(DownError::NotOnHost {
            host: req.host.clone().unwrap_or_default(),
        });
    }
    Ok(selection)
}

/// True when the down can push a Caddy config to a host, so that it
/// needs the secrets bundle to render it (`proxy.tls`, `tls: cert`,
/// `client_auth`). The plan under the lock can push where the plan
/// before the lock did not, for example when the proxy started in
/// between, so this does not read the hosts.
pub fn may_push_caddy(config: &Config, req: &DownRequest) -> Result<bool, DownError> {
    Ok(!select(config, req)?.push_hosts.is_empty())
}

/// Read each host and make its plan. Changes nothing and takes no
/// lock: `yoink down --dry-run` prints this.
pub async fn plan(
    ops: &dyn DockerOps,
    config: &Config,
    req: &DownRequest,
) -> Result<Vec<HostPlanResult>, DownError> {
    let selection = select(config, req)?;
    let plans = selection.hosts.iter().map(|host| {
        let selection = &selection;
        async move {
            HostPlanResult {
                host: host.clone(),
                plan: plan_host(ops, config, req, selection, host).await,
            }
        }
    });
    Ok(futures_util::future::join_all(plans).await)
}

async fn plan_host(
    ops: &dyn DockerOps,
    config: &Config,
    req: &DownRequest,
    selection: &Selection<'_>,
    host: &Host,
) -> Result<HostPlan, DockerError> {
    let managed = ops
        .list_containers_by_label(host, "yoink.managed=true")
        .await?;
    let on_host = selection.on_host(config, host);
    let mut plan = HostPlan::default();

    let proxy_runs = managed
        .iter()
        .any(|c| c.yoink_service.as_deref() == Some(PROXY_SERVICE_NAME) && c.is_running());
    // Another config can share the host, with the proxy, see the
    // staging-alongside-prod how-to.
    let undeclared: BTreeSet<&str> = managed
        .iter()
        .filter_map(|c| c.yoink_service.as_deref())
        .filter(|s| config.service(s).is_none())
        .collect();
    if selection.push_hosts.contains(host) {
        if proxy_runs && !undeclared.is_empty() {
            plan.refused = Some(shared_push_refusal(selection, &undeclared));
            return Ok(plan);
        }
        if proxy_runs {
            plan.caddy_push = selection
                .services
                .iter()
                .filter(|s| s.is_proxied())
                .map(|s| s.name.clone())
                .collect();
        } else {
            plan.notes
                .push("no Caddy push: the proxy does not run on this host".into());
        }
    }

    // An unscoped down keeps what the projects share.
    let shared = selection.unscoped && !undeclared.is_empty();
    if shared {
        plan.notes.push(format!(
            "keep the proxy, the admin relay, the helper containers and the proxy volumes: \
             services that this config does not declare are on the host ({}). If they are \
             leftovers, run `yoink prune` first. To remove the proxy, run `yoink down --service \
             {PROXY_SERVICE_NAME}`",
            undeclared.into_iter().collect::<Vec<_>>().join(", ")
        ));
    }
    plan_containers(&managed, config, selection, &on_host, shared, &mut plan);

    if selection.unscoped {
        let removed: BTreeSet<&str> = plan.containers.iter().map(|c| c.name.as_str()).collect();
        for name in config.networks() {
            if PREDEFINED_NETWORKS.contains(&name.as_str()) {
                continue;
            }
            let Some(on_network) = containers_on_network(ops, host, name).await? else {
                continue;
            };
            plan.networks.push(PlannedNetwork {
                name: name.clone(),
                blockers: on_network
                    .into_iter()
                    .filter(|c| !removed.contains(c.as_str()))
                    .collect(),
            });
        }
    }

    if req.volumes {
        // Only the volumes that exist: a second down has nothing to
        // remove.
        let present: BTreeSet<String> = ops
            .list_volumes(host)
            .await?
            .into_iter()
            .map(|v| v.name)
            .collect();
        plan.volumes = volumes_to_remove(config, selection, host, &on_host, shared)
            .into_iter()
            .filter(|v| present.contains(v))
            .collect();
        if !selection.unscoped && selection.proxy_selected() {
            plan.notes.push(
                "keep the volumes of the proxy (certificates): only a down without --service \
                 removes them"
                    .into(),
            );
        }
    }
    Ok(plan)
}

/// Why a scoped down of a routed service does not run on a host where
/// the proxy also routes services that the config does not declare.
/// The Caddy push renders the routes of this config only, so it removes
/// the routes of the other config.
fn shared_push_refusal(selection: &Selection<'_>, undeclared: &BTreeSet<&str>) -> String {
    let routed: Vec<&str> = selection
        .services
        .iter()
        .filter(|s| s.is_proxied())
        .map(|s| s.name.as_str())
        .collect();
    format!(
        "refuse: the proxy on this host can also route services that this config does not \
         declare ({}). The Caddy push of this config removes their routes. If they are \
         leftovers, run `yoink prune` first. Otherwise, remove `domain:` from {} and run \
         `yoink up`, then run `yoink up` from the other config to push its routes again. \
         Then run this `yoink down` again",
        undeclared.iter().copied().collect::<Vec<_>>().join(", "),
        routed.join(", ")
    )
}

/// The containers of `managed` that the down removes, in removal
/// order, and a note for each container of a service that stays.
fn plan_containers(
    managed: &[ContainerInfo],
    config: &Config,
    selection: &Selection<'_>,
    on_host: &[&ServiceConfig],
    shared: bool,
    plan: &mut HostPlan,
) {
    // The edge first: the proxy drains its requests while the services
    // behind it still run. Then the services, the dependents before
    // their dependencies (the config lists the services in dependency
    // order).
    let mut ordered: Vec<&ServiceConfig> =
        on_host.iter().copied().filter(|s| is_proxy(s)).collect();
    ordered.extend(on_host.iter().rev().copied().filter(|s| !is_proxy(s)));
    for svc in ordered.into_iter().filter(|s| !(shared && is_proxy(s))) {
        let mut of_service: Vec<&ContainerInfo> = managed
            .iter()
            .filter(|c| c.yoink_service.as_deref() == Some(svc.name.as_str()))
            .collect();
        of_service.sort_by(|a, b| a.name.cmp(&b.name));
        for c in of_service {
            plan.containers.push(PlannedContainer {
                name: c.name.clone(),
                service: Some(svc.name.clone()),
                role: if is_proxy(svc) {
                    Role::Proxy
                } else {
                    Role::Service
                },
                stop: needs_stop(c.state),
                drain: svc.run.drain_timeout,
            });
        }
        if is_proxy(svc) {
            plan.containers.extend(relays(managed));
        }
    }
    if selection.unscoped && !shared {
        // A relay of a proxy that is off now, or of a host that is not
        // in the proxy's `hosts:` any more.
        if !plan.containers.iter().any(|c| c.role == Role::Relay) {
            plan.containers.extend(relays(managed));
        }
        for c in managed
            .iter()
            .filter(|c| c.yoink_service.is_none() && !is_relay(c))
        {
            if let Some(user) = helper_in_use(c) {
                plan.notes
                    .push(format!("keep {} (in use: {user} uses it)", c.name));
                continue;
            }
            plan.containers.push(PlannedContainer {
                name: c.name.clone(),
                service: None,
                role: Role::Helper,
                stop: false,
                drain: Duration::ZERO,
            });
        }
    }
    for c in managed
        .iter()
        .filter(|c| c.yoink_service.is_some() && !plan.containers.iter().any(|p| p.name == c.name))
    {
        let svc = c.yoink_service.as_deref().unwrap_or_default();
        if selection.unscoped && config.service(svc).is_none() {
            plan.notes.push(format!(
                "keep {} (service {svc:?} is not in the config, `yoink prune` removes it)",
                c.name
            ));
        } else if selection.unscoped {
            plan.notes.push(format!(
                "keep {} (the `hosts:` of service {svc:?} do not include this host)",
                c.name
            ));
        }
    }
}

/// Name prefixes of the sidecars that a session or a deploy uses while
/// they run, and what uses them.
const SIDECAR_USERS: [(&str, &str); 4] = [
    ("yoink-unregistry-", "the image transfer of a `yoink up`"),
    ("yoink-pf-", "a `yoink pf` session"),
    ("yoink-vscode-", "a `yoink vscode` session"),
    ("yoink-debug-", "a debug shell"),
];

/// What uses the helper `c`, when the down must keep it. A probe and a
/// stopped helper are leftovers. A running sidecar belongs to a
/// command that runs now.
fn helper_in_use(c: &ContainerInfo) -> Option<&'static str> {
    if is_probe(c) || !needs_stop(c.state) {
        return None;
    }
    Some(
        SIDECAR_USERS
            .iter()
            .find(|(prefix, _)| c.name.starts_with(prefix))
            .map_or("a command of yoink", |(_, user)| *user),
    )
}

/// A running, restarting or paused container gets a stop with the
/// drain before the remove. Any other one is removed at once.
fn needs_stop(state: ContainerState) -> bool {
    matches!(
        state,
        ContainerState::Running | ContainerState::Restarting | ContainerState::Paused
    )
}

fn relays(managed: &[ContainerInfo]) -> impl Iterator<Item = PlannedContainer> + '_ {
    managed
        .iter()
        .filter(|c| is_relay(c))
        .map(|c| PlannedContainer {
            name: c.name.clone(),
            service: None,
            role: Role::Relay,
            stop: false,
            drain: Duration::ZERO,
        })
}

/// The names of the containers on `network`: the running ones from the
/// inspect, and the stopped ones that Docker connects again when they
/// start. `None` when the network does not exist.
async fn containers_on_network(
    ops: &dyn DockerOps,
    host: &Host,
    network: &str,
) -> Result<Option<Vec<String>>, DockerError> {
    let Some(detail) = ops.inspect_network(host, network).await? else {
        return Ok(None);
    };
    let mut names = detail.containers;
    for c in ops.list_containers_on_network(host, network).await? {
        if !names.contains(&c.name) {
            names.push(c.name);
        }
    }
    Ok(Some(names))
}

/// The named volumes of the services that the down removes on `host`.
/// A volume that a service which stays on the host declares too is not
/// in the list. The volumes of the proxy are in the list only for an
/// unscoped down on a host that no other config shares (`shared`): they
/// hold the TLS certificates.
fn volumes_to_remove(
    config: &Config,
    selection: &Selection<'_>,
    host: &Host,
    on_host: &[&ServiceConfig],
    shared: bool,
) -> Vec<String> {
    let removed: Vec<&ServiceConfig> = on_host
        .iter()
        .copied()
        .filter(|s| (selection.unscoped && !shared) || !is_proxy(s))
        .collect();
    let staying: BTreeSet<&str> = config
        .selected_services(None)
        .filter(|s| !on_host.iter().any(|r| r.name == s.name))
        .filter(|s| config.fleet_for(s).contains(host))
        .flat_map(|s| s.run.volumes.iter().filter_map(|v| volume_name(v)))
        .collect();
    let mut volumes: Vec<String> = Vec::new();
    for v in removed
        .iter()
        .flat_map(|s| s.run.volumes.iter().filter_map(|v| volume_name(v)))
    {
        if !staying.contains(v) && !volumes.iter().any(|x| x == v) {
            volumes.push(v.to_string());
        }
    }
    volumes
}

/// The volume name of a `run.volumes` entry (`name:/path[:opts]`).
/// `None` for a host path, which is a bind mount.
fn volume_name(entry: &str) -> Option<&str> {
    let source = entry.split_once(':').map_or(entry, |(s, _)| s).trim();
    let is_path = source.starts_with(['/', '.', '~']);
    (!source.is_empty() && !is_path).then_some(source)
}

/// Take the project off the hosts. Per host: the deploy lock, then the
/// plan of [`plan`] (read again under the lock), then the release of the
/// lock, also on a failure. A failure on one host does not stop the
/// others. Writes `RunStarted` and `RunFinished` to the operator log,
/// and the lock and removal events to each host log.
pub async fn run(
    ops: &Arc<dyn DockerOps>,
    config: &Config,
    req: &DownRequest,
    secrets: Option<&SecretsBundle>,
    audit: &DownAudit,
    on_line: &(dyn Fn(String) + Send + Sync),
) -> Result<DownReport, DownError> {
    let selection = select(config, req)?;
    let services: Vec<String> = selection.services.iter().map(|s| s.name.clone()).collect();
    audit::emit_operator(
        &audit.operator,
        &audit.ctx,
        "",
        AuditEventKind::RunStarted {
            command: "down".into(),
            services,
        },
    )
    .await;
    let hosts = selection.hosts.iter().map(|host| {
        let selection = &selection;
        async move { down_host(ops, config, req, selection, host, secrets, audit, on_line).await }
    });
    let report = DownReport {
        hosts: futures_util::future::join_all(hosts).await,
    };
    let failed: Vec<String> = report
        .failed()
        .map(|h| format!("{}: {}", h.host, h.error.as_deref().unwrap_or_default()))
        .collect();
    audit::emit_operator(
        &audit.operator,
        &audit.ctx,
        "",
        AuditEventKind::RunFinished {
            command: "down".into(),
            ok: failed.is_empty(),
            error: (!failed.is_empty()).then(|| failed.join("; ")),
        },
    )
    .await;
    audit.host.flush().await;
    audit.operator.flush().await;
    Ok(report)
}

#[allow(clippy::too_many_arguments)] // the run context of one host: each argument is used
async fn down_host(
    ops: &Arc<dyn DockerOps>,
    config: &Config,
    req: &DownRequest,
    selection: &Selection<'_>,
    host: &Host,
    secrets: Option<&SecretsBundle>,
    audit: &DownAudit,
    on_line: &(dyn Fn(String) + Send + Sync),
) -> HostReport {
    let mut report = HostReport {
        host: host.address.clone(),
        ..HostReport::default()
    };
    let locks = match lock::acquire_all(ops, vec![host.clone()], |_, _| {}).await {
        Ok(locks) => locks,
        Err((_, e)) => {
            report.error = Some(format!(
                "could not get the deploy lock: {e}. A `yoink up` can be in progress. \
                 Run `yoink down` again when it is complete"
            ));
            return report;
        }
    };
    let emit = |kind| audit::emit(&audit.host, &audit.ctx, &host.address, kind);
    emit(AuditEventKind::LockAcquired).await;
    let result = remove_on_host(
        &**ops,
        config,
        req,
        selection,
        host,
        secrets,
        audit,
        on_line,
        &mut report,
    )
    .await;
    for lock in locks {
        lock.release(&**ops).await;
    }
    emit(AuditEventKind::LockReleased).await;
    if let Err(e) = result {
        report.error = Some(e);
    }
    report
}

#[allow(clippy::too_many_arguments)] // see `down_host`
async fn remove_on_host(
    ops: &dyn DockerOps,
    config: &Config,
    req: &DownRequest,
    selection: &Selection<'_>,
    host: &Host,
    secrets: Option<&SecretsBundle>,
    audit: &DownAudit,
    on_line: &(dyn Fn(String) + Send + Sync),
    report: &mut HostReport,
) -> Result<(), String> {
    let addr = &host.address;
    let emit = |kind| audit::emit(&audit.host, &audit.ctx, addr, kind);
    let plan = plan_host(ops, config, req, selection, host)
        .await
        .map_err(|e| format!("could not read the host: {e}"))?;
    if let Some(reason) = &plan.refused {
        return Err(reason.clone());
    }
    for note in &plan.notes {
        on_line(format!("[{addr}] {note}"));
    }

    if !plan.caddy_push.is_empty() {
        let removed: BTreeSet<String> = plan.caddy_push.iter().cloned().collect();
        crate::deploy::push_caddy_config_without(ops, host, config, secrets, &removed)
            .await
            .map_err(|e| {
                format!("{e}. yoink removed nothing on this host, so the routes stay as they were")
            })?;
        report.caddy_pushed = true;
        on_line(format!(
            "[{addr}] pushed the Caddy config without the routes of {}",
            plan.caddy_push.join(", ")
        ));
    }

    for c in &plan.containers {
        if c.stop {
            on_line(format!(
                "[{addr}] stopping {} (drain {}s)",
                c.name,
                c.drain.as_secs()
            ));
            if let Err(e) = ops.stop_container(host, &c.name, c.drain).await {
                let warning = format!(
                    "stop of {} failed, yoink removes it with force: {e}",
                    c.name
                );
                on_line(format!("[{addr}] {warning}"));
                report.warnings.push(warning);
            }
        }
        ops.force_remove_container(host, &c.name)
            .await
            .map_err(|e| format!("could not remove {}: {e}", c.name))?;
        let service = match c.role {
            Role::Relay => PROXY_SERVICE_NAME.to_string(),
            _ => c.service.clone().unwrap_or_default(),
        };
        emit(AuditEventKind::ContainerRemoved {
            service,
            container: c.name.clone(),
        })
        .await;
        on_line(format!("[{addr}] removed {}", c.name));
        report.removed_containers.push(c.name.clone());
    }

    // Read each network again: a container can have joined it since the
    // plan.
    for network in &plan.networks {
        let Some(left) = containers_on_network(ops, host, &network.name)
            .await
            .map_err(|e| format!("could not inspect network {}: {e}", network.name))?
        else {
            continue;
        };
        if !left.is_empty() {
            on_line(format!(
                "[{addr}] keep network {}: containers are still on it ({})",
                network.name,
                left.join(", ")
            ));
            report.kept_networks.push((network.name.clone(), left));
            continue;
        }
        ops.remove_network(host, &network.name)
            .await
            .map_err(|e| format!("could not remove network {}: {e}", network.name))?;
        emit(AuditEventKind::NetworkRemoved {
            network: network.name.clone(),
        })
        .await;
        on_line(format!("[{addr}] removed network {}", network.name));
        report.removed_networks.push(network.name.clone());
    }

    remove_volumes(ops, host, &plan.volumes, audit, on_line, report).await
}

/// Remove `volumes` on `host`. A volume that a container uses stays.
async fn remove_volumes(
    ops: &dyn DockerOps,
    host: &Host,
    volumes: &[String],
    audit: &DownAudit,
    on_line: &(dyn Fn(String) + Send + Sync),
    report: &mut HostReport,
) -> Result<(), String> {
    let addr = &host.address;
    for volume in volumes {
        // No force: Docker refuses a volume that a container uses.
        match ops.remove_volume(host, volume, false).await {
            Ok(false) => on_line(format!("[{addr}] volume {volume} is already gone")),
            Ok(true) => {
                let kind = AuditEventKind::VolumeRemoved {
                    volume: volume.clone(),
                };
                audit::emit(&audit.host, &audit.ctx, addr, kind).await;
                on_line(format!("[{addr}] removed volume {volume}"));
                report.removed_volumes.push(volume.clone());
            }
            Err(e) if is_in_use(&e) => {
                on_line(format!(
                    "[{addr}] keep volume {volume}: a container uses it"
                ));
                report.kept_volumes.push(volume.clone());
            }
            Err(e) => return Err(format!("could not remove volume {volume}: {e}")),
        }
    }
    Ok(())
}

/// The daemon's 409 on a volume remove: a container uses the volume.
fn is_in_use(e: &DockerError) -> bool {
    matches!(
        e,
        DockerError::Bollard {
            error: bollard::errors::Error::DockerResponseServerError {
                status_code: 409,
                ..
            },
            ..
        }
    )
}

/// The plan as text, one line for each action, for the dry run and the
/// confirmation prompt.
#[must_use]
pub fn format_plan(plans: &[HostPlanResult]) -> String {
    let mut lines = Vec::new();
    for HostPlanResult { host, plan } in plans {
        let addr = &host.address;
        let plan = match plan {
            Ok(plan) => plan,
            Err(e) => {
                lines.push(format!("[{addr}] could not read the host: {e}"));
                continue;
            }
        };
        if let Some(reason) = &plan.refused {
            lines.push(format!("[{addr}] {reason}"));
            continue;
        }
        if plan.is_empty() {
            lines.push(format!("[{addr}] nothing to remove"));
        }
        if !plan.caddy_push.is_empty() {
            lines.push(format!(
                "[{addr}] push the Caddy config without the routes of {}",
                plan.caddy_push.join(", ")
            ));
        }
        for c in &plan.containers {
            let what = match (c.role, c.service.as_deref()) {
                (Role::Relay, _) => "admin relay".to_string(),
                (Role::Helper, _) => "helper".to_string(),
                (_, Some(s)) => format!("service {s}"),
                (_, None) => String::new(),
            };
            let line = if c.stop {
                format!(
                    "[{addr}] stop (drain {}s) and remove {} ({what})",
                    c.drain.as_secs(),
                    c.name
                )
            } else {
                format!("[{addr}] remove {} ({what})", c.name)
            };
            lines.push(line);
        }
        for n in &plan.networks {
            if n.blockers.is_empty() {
                lines.push(format!("[{addr}] remove network {}", n.name));
            } else {
                lines.push(format!(
                    "[{addr}] keep network {}: other containers are on it ({})",
                    n.name,
                    n.blockers.join(", ")
                ));
            }
        }
        for v in &plan.volumes {
            lines.push(format!("[{addr}] remove volume {v} and its data"));
        }
        for note in &plan.notes {
            lines.push(format!("[{addr}] {note}"));
        }
    }
    lines.join("\n")
}

/// One summary line for each host.
#[must_use]
pub fn format_report(report: &DownReport) -> String {
    let mut lines = Vec::new();
    for h in &report.hosts {
        let done = format!(
            "{} container(s), {} network(s), {} volume(s) removed",
            h.removed_containers.len(),
            h.removed_networks.len(),
            h.removed_volumes.len()
        );
        match &h.error {
            None => lines.push(format!("[{}] done: {done}", h.host)),
            Some(e) => lines.push(format!("[{}] FAILED after {done}: {e}", h.host)),
        }
    }
    let failed = report.failed().count();
    if failed > 0 && report.hosts.len() > failed {
        lines.push(
            "yoink continued on the other hosts after the failure. Fix the cause and run \
             `yoink down` again: it removes what is left on the failed host(s)."
                .to_string(),
        );
    }
    lines.join("\n")
}

/// A host audit sink with every host of `config` registered.
pub async fn host_audit_sink(ops: &dyn DockerOps, config: &Config) -> Arc<dyn AuditSink> {
    let sink = Arc::new(audit::HostAuditSink::new());
    for host in config.fleet() {
        let keyfile = ops.ssh_keyfile(&host);
        sink.register(host, keyfile).await;
    }
    sink
}

/// `yoink down`: print the plan, then (unless `dry_run`) ask, run, and
/// print the result of each host. An error when a host failed.
pub async fn cmd_down(
    ops: Arc<dyn DockerOps>,
    config: &Config,
    req: &DownRequest,
    yes: bool,
    dry_run: bool,
) -> anyhow::Result<()> {
    use crate::base::prompt::{ConfirmKind, confirm};
    let plans = plan(&*ops, config, req).await?;
    println!("{}", format_plan(&plans));
    if dry_run {
        return Ok(());
    }
    let has_work = |p: &HostPlanResult| {
        p.plan
            .as_ref()
            .is_ok_and(|p| p.refused.is_none() && !p.is_empty())
    };
    if !plans.iter().any(has_work) {
        if plans
            .iter()
            .all(|p| p.plan.as_ref().is_ok_and(HostPlan::is_empty))
        {
            eprintln!("nothing to remove");
            return Ok(());
        }
        anyhow::bail!("yoink cannot do the down on any host. See the lines above");
    }
    if !confirm(
        "Remove the containers above?",
        ConfirmKind::Destructive,
        yes,
    )? {
        anyhow::bail!("aborted");
    }
    if req.volumes
        && !confirm(
            "--volumes also removes the volumes above, with their data. This cannot be undone. \
             Continue?",
            ConfirmKind::Destructive,
            yes,
        )?
    {
        anyhow::bail!("aborted");
    }
    let secrets = if may_push_caddy(config, req)? {
        crate::secrets::load_bundle(config).await?
    } else {
        None
    };
    let audit = DownAudit {
        ctx: RunContext::new("down"),
        host: host_audit_sink(&*ops, config).await,
        operator: Arc::new(audit::OperatorAuditSink::new()),
    };
    let report = run(&ops, config, req, secrets.as_ref(), &audit, &|line| {
        eprintln!("{line}");
    })
    .await?;
    eprintln!("{}", format_report(&report));
    exit_status(&report)
}

/// An error when a host failed, so that the exit status is not 0.
fn exit_status(report: &DownReport) -> anyhow::Result<()> {
    let failed: Vec<&str> = report.failed().map(|h| h.host.as_str()).collect();
    if failed.is_empty() {
        return Ok(());
    }
    anyhow::bail!(
        "down failed on {} of {} host(s): {}",
        failed.len(),
        report.hosts.len(),
        failed.join(", ")
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{ADMIN_NETWORK, ADMIN_RELAY_NAME, CADDY_CONFIG_VOLUME, INGRESS_NETWORK};
    use crate::docker_ops::{FakeDockerOps, NetworkDetail, RecordedCall};
    use crate::features::audit::MemorySink;

    const CONFIG: &str = r#"
hosts:
  - { address: h1, user: root }
proxy: { email: ops@example.com }
services:
  - name: db
    image: postgres
    tag: "16"
    run:
      drain_timeout: 20s
      volumes: ["pgdata:/var/lib/postgresql/data"]
      binds: ["/srv/backup:/backup"]
  - name: api
    image: example/api
    tag: v1
    depends_on: [db]
    domain: api.example.com
    run: { port: 8080 }
  - name: web
    image: example/web
    tag: v1
    domain: web.example.com
    run: { port: 3000 }
"#;

    fn config() -> Config {
        Config::parse_str(CONFIG).expect("config parses")
    }

    fn two_hosts() -> Config {
        Config::parse_str(&CONFIG.replace(
            "  - { address: h1, user: root }\n",
            "  - { address: h1, user: root }\n  - { address: h2, user: root }\n",
        ))
        .expect("config parses")
    }

    fn container(
        name: &str,
        service: Option<&str>,
        state: &str,
        networks: &[&str],
    ) -> ContainerInfo {
        ContainerInfo {
            host: "h1".into(),
            name: name.into(),
            image: String::new(),
            state: state.into(),
            status_text: String::new(),
            created_unix: None,
            yoink_service: service.map(Into::into),
            yoink_version: None,
            yoink_spec_hash: None,
            yoink_deployed_by: None,
            yoink_deployed_at: None,
            networks: networks.iter().map(|n| (*n).to_string()).collect(),
            other_labels: std::collections::BTreeMap::new(),
        }
    }

    /// A host that runs the whole project, with a stopped old `db`
    /// container and a leaked probe.
    fn project() -> Vec<ContainerInfo> {
        vec![
            container(
                "yoink-proxy-abc1234",
                Some(PROXY_SERVICE_NAME),
                "running",
                &[INGRESS_NETWORK],
            ),
            container(ADMIN_RELAY_NAME, None, "running", &[ADMIN_NETWORK]),
            container("db-1111111", Some("db"), "running", &["yoink"]),
            container("db-0000000", Some("db"), "exited", &["yoink"]),
            container(
                "api-2222222",
                Some("api"),
                "running",
                &["yoink", INGRESS_NETWORK],
            ),
            container(
                "web-3333333",
                Some("web"),
                "running",
                &["yoink", INGRESS_NETWORK],
            ),
            container("yoink-probe-api-1", None, "exited", &["yoink"]),
        ]
    }

    /// A fake whose hosts hold `project()`, whose networks exist, and
    /// on which the deploy lock is free.
    fn fake(hosts: &[&str]) -> Arc<FakeDockerOps> {
        let ops = Arc::new(FakeDockerOps::new());
        ops.mark_image_present("alpine", "3.20");
        for h in hosts {
            ops.set_host_containers(h, project());
        }
        for n in ["yoink", INGRESS_NETWORK] {
            ops.set_network(n, NetworkDetail::default());
        }
        for h in hosts {
            ops.set_host_volumes(h, &["pgdata", CADDY_CONFIG_VOLUME, "yoink_caddy_data"]);
        }
        let (k, v) = crate::deploy::network::ADMIN_NETWORK_LABEL;
        ops.set_network(
            ADMIN_NETWORK,
            NetworkDetail {
                labels: [(k.to_string(), v.to_string())].into(),
                ..NetworkDetail::default()
            },
        );
        ops
    }

    struct Audit {
        host: Arc<MemorySink>,
        operator: Arc<MemorySink>,
        down: DownAudit,
    }

    fn audit() -> Audit {
        let host = Arc::new(MemorySink::new());
        let operator = Arc::new(MemorySink::new());
        let down = DownAudit {
            ctx: RunContext::new("down"),
            host: host.clone(),
            operator: operator.clone(),
        };
        Audit {
            host,
            operator,
            down,
        }
    }

    async fn run_down(
        ops: &Arc<FakeDockerOps>,
        config: &Config,
        req: &DownRequest,
    ) -> (DownReport, Audit) {
        let audit = audit();
        let dyn_ops: Arc<dyn DockerOps> = ops.clone();
        let report = run(&dyn_ops, config, req, None, &audit.down, &|_| {})
            .await
            .expect("down runs");
        (report, audit)
    }

    fn position(calls: &[RecordedCall], wanted: &RecordedCall) -> usize {
        calls
            .iter()
            .position(|c| c == wanted)
            .unwrap_or_else(|| panic!("no {wanted:?} in {calls:?}"))
    }

    fn removed_names(calls: &[RecordedCall], host: &str) -> Vec<String> {
        calls
            .iter()
            .filter_map(|c| match c {
                RecordedCall::ForceRemoveContainer(h, name)
                    if h.address == host && name != "yoink-deploy-lock-id" =>
                {
                    Some(name.clone())
                }
                _ => None,
            })
            .collect()
    }

    fn h(address: &str) -> Host {
        Host {
            user: "root".into(),
            address: address.into(),
            port: None,
        }
    }

    #[tokio::test]
    async fn unscoped_down_removes_the_project_and_its_networks() {
        let ops = fake(&["h1"]);
        // Docker lists a container of another project on `yoink`.
        ops.set_network_containers(
            "yoink",
            vec![container("other-app", None, "running", &["yoink"])],
        );
        let (report, _audit) = run_down(&ops, &config(), &DownRequest::default()).await;

        assert_eq!(report.hosts.len(), 1);
        let h1 = &report.hosts[0];
        assert_eq!(h1.error, None);
        assert!(
            !h1.caddy_pushed,
            "an unscoped down removes the proxy, no push"
        );
        assert!(ops.host_containers("h1").is_empty());

        // The edge first, then the dependents before their dependencies,
        // then the helpers.
        let calls = ops.calls();
        let removed = removed_names(&calls, "h1");
        assert_eq!(removed[0], "yoink-proxy-abc1234");
        assert_eq!(removed[1], ADMIN_RELAY_NAME);
        let at = |name: &str| removed.iter().position(|n| n == name).unwrap();
        assert!(at("api-2222222") < at("db-1111111"), "{removed:?}");
        assert_eq!(
            removed.last().map(String::as_str),
            Some("yoink-probe-api-1")
        );
        assert_eq!(removed.len(), 7);

        // A running container stops with its drain. A stopped one and a
        // helper are only removed.
        let stop =
            RecordedCall::StopContainer(h("h1"), "db-1111111".into(), Duration::from_secs(20));
        assert!(
            position(&calls, &stop)
                < position(
                    &calls,
                    &RecordedCall::ForceRemoveContainer(h("h1"), "db-1111111".into())
                )
        );
        let stopped: Vec<&str> = calls
            .iter()
            .filter_map(|c| match c {
                RecordedCall::StopContainer(_, name, _) => Some(name.as_str()),
                _ => None,
            })
            .collect();
        assert!(!stopped.contains(&"db-0000000"), "{stopped:?}");
        assert!(!stopped.contains(&ADMIN_RELAY_NAME), "{stopped:?}");

        // The network with a foreign container stays.
        assert_eq!(h1.removed_networks, [INGRESS_NETWORK, ADMIN_NETWORK]);
        assert_eq!(
            h1.kept_networks,
            [("yoink".to_string(), vec!["other-app".to_string()])]
        );
        assert!(!calls.contains(&RecordedCall::RemoveNetwork(h("h1"), "yoink".into())));
        // No volume without --volumes.
        assert!(
            !calls
                .iter()
                .any(|c| matches!(c, RecordedCall::RemoveVolume(..)))
        );

        // The lock: the first call creates it, the last call removes it.
        assert_eq!(
            calls.first(),
            Some(&RecordedCall::CreateContainer(
                h("h1"),
                lock::LOCK_NAME.into()
            ))
        );
        assert_eq!(
            calls.last(),
            Some(&RecordedCall::ForceRemoveContainer(
                h("h1"),
                "yoink-deploy-lock-id".into()
            ))
        );

        assert!(exit_status(&report).is_ok());
    }

    /// Each removal is a forensic audit event in the host log, inside
    /// the lock events. The run events go to the operator log.
    #[tokio::test]
    async fn unscoped_down_writes_the_audit_events() {
        let ops = fake(&["h1"]);
        let (_report, audit) = run_down(&ops, &config(), &DownRequest::default()).await;
        let host_events: Vec<AuditEventKind> = audit
            .host
            .events()
            .await
            .into_iter()
            .map(|e| e.kind)
            .collect();
        assert_eq!(host_events.first(), Some(&AuditEventKind::LockAcquired));
        assert_eq!(host_events.last(), Some(&AuditEventKind::LockReleased));
        assert!(host_events.contains(&AuditEventKind::ContainerRemoved {
            service: "api".into(),
            container: "api-2222222".into(),
        }));
        assert!(host_events.contains(&AuditEventKind::ContainerRemoved {
            service: PROXY_SERVICE_NAME.into(),
            container: ADMIN_RELAY_NAME.into(),
        }));
        assert!(host_events.contains(&AuditEventKind::NetworkRemoved {
            network: INGRESS_NETWORK.into(),
        }));
        let removals = host_events
            .iter()
            .filter(|k| matches!(k, AuditEventKind::ContainerRemoved { .. }))
            .count();
        assert_eq!(removals, 7);

        let operator: Vec<AuditEventKind> = audit
            .operator
            .events()
            .await
            .into_iter()
            .map(|e| e.kind)
            .collect();
        assert!(matches!(
            &operator[0],
            AuditEventKind::RunStarted { command, services } if command == "down" && services.len() == 4
        ));
        assert_eq!(
            operator[1],
            AuditEventKind::RunFinished {
                command: "down".into(),
                ok: true,
                error: None,
            }
        );
    }

    /// `--service api`: Caddy stops routing `api.example.com` before
    /// the container stops. The proxy, the relay, `web` and the
    /// networks stay.
    #[tokio::test]
    async fn scoped_down_of_a_routed_service_pushes_caddy_without_it() {
        use crate::proxy::admin::fake_caddy::FakeCaddy;
        let caddy = FakeCaddy::start();
        let ops = fake(&["h1"]);
        ops.set_inspect(crate::docker_ops::ContainerDetail {
            name: ADMIN_RELAY_NAME.into(),
            ports: vec!["40000:2020/tcp".into()],
            ..Default::default()
        });
        ops.forward_loopback_to(40000, caddy.port);
        let req = DownRequest {
            services: vec!["api".into()],
            ..DownRequest::default()
        };
        let (report, _audit) = run_down(&ops, &config(), &req).await;
        let h1 = &report.hosts[0];
        assert_eq!(h1.error, None);
        assert!(h1.caddy_pushed);
        assert_eq!(h1.removed_containers, ["api-2222222"]);

        let loads = caddy.loads();
        assert_eq!(loads.len(), 1);
        let pushed = loads[0].to_string();
        assert!(pushed.contains("web.example.com"), "{pushed}");
        assert!(!pushed.contains("api.example.com"), "{pushed}");

        let calls = ops.calls();
        let push = position(&calls, &RecordedCall::ForwardLoopback(h("h1"), 40000));
        let stop = position(
            &calls,
            &RecordedCall::StopContainer(h("h1"), "api-2222222".into(), Duration::from_secs(15)),
        );
        assert!(push < stop, "the push comes before the stop");
        let left: Vec<String> = ops
            .host_containers("h1")
            .into_iter()
            .map(|c| c.name)
            .collect();
        assert!(left.contains(&"yoink-proxy-abc1234".to_string()));
        assert!(left.contains(&ADMIN_RELAY_NAME.to_string()));
        assert!(left.contains(&"web-3333333".to_string()));
        assert!(
            !calls
                .iter()
                .any(|c| matches!(c, RecordedCall::RemoveNetwork(..)))
        );
    }

    /// Another config shares the host (staging alongside prod). An
    /// unscoped down removes its own services, and keeps the shared
    /// proxy, the relay, the helpers and the networks still in use.
    #[tokio::test]
    async fn unscoped_down_keeps_what_another_config_shares() {
        let ops = fake(&["h1"]);
        let mut host = project();
        host.push(container(
            "api-staging-4444444",
            Some("api-staging"),
            "running",
            &[INGRESS_NETWORK],
        ));
        ops.set_host_containers("h1", host);
        let req = DownRequest {
            volumes: true,
            ..DownRequest::default()
        };
        let (report, _audit) = run_down(&ops, &config(), &req).await;
        let h1 = &report.hosts[0];
        assert_eq!(h1.error, None);
        let mut removed = h1.removed_containers.clone();
        removed.sort();
        assert_eq!(
            removed,
            ["api-2222222", "db-0000000", "db-1111111", "web-3333333"]
        );
        // The kept probe, proxy and relay still use every network.
        assert!(h1.removed_networks.is_empty());
        let kept: Vec<&str> = h1.kept_networks.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(kept, ["yoink", INGRESS_NETWORK, ADMIN_NETWORK]);
        assert_eq!(h1.removed_volumes, ["pgdata"]);
        let left: Vec<String> = ops
            .host_containers("h1")
            .into_iter()
            .map(|c| c.name)
            .collect();
        assert!(
            left.contains(&"yoink-proxy-abc1234".to_string()),
            "{left:?}"
        );
        assert!(left.contains(&ADMIN_RELAY_NAME.to_string()), "{left:?}");
        assert!(left.contains(&"yoink-probe-api-1".to_string()), "{left:?}");
    }

    /// The proxy can route the services of another config. A push of
    /// this config drops their routes, so a scoped down of a routed
    /// service refuses the host and changes nothing.
    #[tokio::test]
    async fn scoped_routed_down_refuses_a_host_that_another_config_shares() {
        let ops = fake(&["h1"]);
        let mut host = project();
        host.push(container(
            "api-staging-4444444",
            Some("api-staging"),
            "running",
            &[INGRESS_NETWORK],
        ));
        ops.set_host_containers("h1", host.clone());
        let req = DownRequest {
            services: vec!["api".into()],
            ..DownRequest::default()
        };
        let plans = plan(&*ops, &config(), &req).await.unwrap();
        let text = format_plan(&plans);
        assert!(text.contains("[h1] refuse: "), "{text}");
        assert!(text.contains("(api-staging)"), "{text}");
        assert!(!text.contains("remove api-2222222"), "{text}");

        let (report, _audit) = run_down(&ops, &config(), &req).await;
        let error = report.hosts[0].error.as_deref().expect("the host refuses");
        assert!(error.starts_with("refuse: "), "{error}");
        assert!(
            error.contains("`yoink up` from the other config"),
            "{error}"
        );
        assert!(report.hosts[0].removed_containers.is_empty());
        assert_eq!(ops.host_containers("h1"), host);
        assert!(
            !ops.calls()
                .iter()
                .any(|c| matches!(c, RecordedCall::ForwardLoopback(..)))
        );
        assert!(exit_status(&report).is_err());

        // A service without a route needs no push, so it goes.
        let req = DownRequest {
            services: vec!["db".into()],
            ..DownRequest::default()
        };
        let (report, _audit) = run_down(&ops, &config(), &req).await;
        assert_eq!(report.hosts[0].error, None);
        assert_eq!(
            report.hosts[0].removed_containers,
            ["db-0000000", "db-1111111"]
        );
    }

    /// A running sidecar belongs to a command that runs now: the down
    /// keeps it and says why. Probes and stopped helpers go.
    #[tokio::test]
    async fn unscoped_down_keeps_running_sidecars() {
        let ops = fake(&["h1"]);
        let mut host = project();
        host.extend([
            container("yoink-unregistry-1a2b", None, "running", &[]),
            container("yoink-pf-api-8080-77", None, "running", &["yoink"]),
            container("yoink-vscode-api-88", None, "running", &[]),
            container("yoink-debug-api-1111111-99", None, "running", &[]),
            container("yoink-pf-api-8080-66", None, "exited", &["yoink"]),
            container("yoink-tcp-probe-db-2", None, "running", &["yoink"]),
        ]);
        ops.set_host_containers("h1", host);
        let plans = plan(&*ops, &config(), &DownRequest::default())
            .await
            .unwrap();
        let p = plans[0].plan.as_ref().unwrap();
        let helpers: Vec<&str> = p
            .containers
            .iter()
            .filter(|c| c.role == Role::Helper)
            .map(|c| c.name.as_str())
            .collect();
        assert_eq!(
            helpers,
            [
                "yoink-probe-api-1",
                "yoink-pf-api-8080-66",
                "yoink-tcp-probe-db-2"
            ]
        );
        let text = format_plan(&plans);
        for line in [
            "[h1] keep yoink-unregistry-1a2b (in use: the image transfer of a `yoink up` uses it)",
            "[h1] keep yoink-pf-api-8080-77 (in use: a `yoink pf` session uses it)",
            "[h1] keep yoink-vscode-api-88 (in use: a `yoink vscode` session uses it)",
            "[h1] keep yoink-debug-api-1111111-99 (in use: a debug shell uses it)",
        ] {
            assert!(text.contains(line), "{text}");
        }
        // The kept pf sidecar is on `yoink`, so the network stays.
        let yoink = p.networks.iter().find(|n| n.name == "yoink").unwrap();
        assert_eq!(yoink.blockers, ["yoink-pf-api-8080-77"]);

        let (report, _audit) = run_down(&ops, &config(), &DownRequest::default()).await;
        let mut left: Vec<String> = ops
            .host_containers("h1")
            .into_iter()
            .map(|c| c.name)
            .collect();
        left.sort();
        assert_eq!(
            left,
            [
                "yoink-debug-api-1111111-99",
                "yoink-pf-api-8080-77",
                "yoink-unregistry-1a2b",
                "yoink-vscode-api-88"
            ]
        );
        assert_eq!(report.hosts[0].error, None);
    }

    /// The proxy is stopped when yoink plans, so the plan has no push.
    /// The proxy can start before the lock, and the push under the lock
    /// needs the secrets: the down loads them all the same.
    #[tokio::test]
    async fn secrets_load_also_when_the_first_plan_has_no_push() {
        let ops = fake(&["h1"]);
        let mut host = project();
        host[0].state = ContainerState::Exited;
        ops.set_host_containers("h1", host);
        let req = DownRequest {
            services: vec!["api".into()],
            ..DownRequest::default()
        };
        let plans = plan(&*ops, &config(), &req).await.unwrap();
        assert!(plans[0].plan.as_ref().unwrap().caddy_push.is_empty());
        assert!(may_push_caddy(&config(), &req).unwrap());

        let unrouted = DownRequest {
            services: vec!["db".into()],
            ..DownRequest::default()
        };
        assert!(!may_push_caddy(&config(), &unrouted).unwrap());
        assert!(!may_push_caddy(&config(), &DownRequest::default()).unwrap());
    }

    /// When the Caddy push fails, the routed service stays, so that its
    /// domain keeps its working upstream.
    #[tokio::test]
    async fn failed_caddy_push_removes_nothing() {
        let ops = fake(&["h1"]);
        let req = DownRequest {
            services: vec!["api".into()],
            ..DownRequest::default()
        };
        let (report, _audit) = run_down(&ops, &config(), &req).await;
        let error = report.hosts[0].error.as_deref().expect("the push fails");
        assert!(error.contains("removed nothing"), "{error}");
        assert!(
            ops.host_containers("h1")
                .iter()
                .any(|c| c.name == "api-2222222")
        );
        assert!(exit_status(&report).is_err());
    }

    /// `--service yoink-proxy` removes the proxy and the relay, and
    /// pushes nothing.
    #[tokio::test]
    async fn scoped_down_of_the_proxy_also_removes_the_relay() {
        let ops = fake(&["h1"]);
        let req = DownRequest {
            services: vec![PROXY_SERVICE_NAME.into()],
            volumes: true,
            ..DownRequest::default()
        };
        let (report, _audit) = run_down(&ops, &config(), &req).await;
        let h1 = &report.hosts[0];
        assert_eq!(h1.error, None);
        assert_eq!(
            h1.removed_containers,
            ["yoink-proxy-abc1234", ADMIN_RELAY_NAME]
        );
        assert!(!h1.caddy_pushed);
        // The certificates stay on a scoped down.
        assert!(h1.removed_volumes.is_empty());
        assert!(
            !ops.calls()
                .iter()
                .any(|c| matches!(c, RecordedCall::ForwardLoopback(..)))
        );
    }

    /// `--volumes` removes the named volumes that the removed services
    /// declare, never a bind mount. A volume in use stays.
    #[tokio::test]
    async fn volumes_removes_declared_named_volumes_only() {
        let ops = fake(&["h1"]);
        let req = DownRequest {
            volumes: true,
            ..DownRequest::default()
        };
        let (report, audit) = run_down(&ops, &config(), &req).await;
        let mut removed = report.hosts[0].removed_volumes.clone();
        removed.sort();
        assert_eq!(removed, ["pgdata", CADDY_CONFIG_VOLUME, "yoink_caddy_data"]);
        let calls = ops.calls();
        assert!(calls.contains(&RecordedCall::RemoveVolume(h("h1"), "pgdata".into(), false)));
        assert!(
            !calls
                .iter()
                .any(|c| matches!(c, RecordedCall::RemoveVolume(_, v, _) if v.starts_with('/')))
        );
        assert!(audit.host.events().await.iter().any(|e| e.kind
            == AuditEventKind::VolumeRemoved {
                volume: "pgdata".into()
            }));

        // Scoped: only the volume of `db`.
        let ops = fake(&["h1"]);
        ops.set_volume_in_use("pgdata");
        let req = DownRequest {
            services: vec!["db".into()],
            volumes: true,
            ..DownRequest::default()
        };
        let (report, _audit) = run_down(&ops, &config(), &req).await;
        let h1 = &report.hosts[0];
        assert_eq!(h1.error, None);
        assert!(h1.removed_volumes.is_empty());
        assert_eq!(h1.kept_volumes, ["pgdata"]);
        let volume_calls: Vec<RecordedCall> = ops
            .calls()
            .into_iter()
            .filter(|c| matches!(c, RecordedCall::RemoveVolume(..)))
            .collect();
        assert_eq!(
            volume_calls,
            [RecordedCall::RemoveVolume(h("h1"), "pgdata".into(), false)]
        );
    }

    /// `--volumes` plans only the volumes on the host. A volume that is
    /// gone at the remove is no removal. A second down has nothing to
    /// remove.
    #[tokio::test]
    async fn volumes_that_are_gone_are_not_removed_again() {
        let ops = fake(&["h1"]);
        ops.set_host_volumes("h1", &["pgdata"]);
        let req = DownRequest {
            services: vec!["db".into()],
            volumes: true,
            ..DownRequest::default()
        };
        let (report, audit) = run_down(&ops, &config(), &req).await;
        assert_eq!(report.hosts[0].removed_volumes, ["pgdata"]);
        assert!(ops.host_volumes("h1").is_empty());
        assert_eq!(
            audit
                .host
                .events()
                .await
                .iter()
                .filter(|e| matches!(e.kind, AuditEventKind::VolumeRemoved { .. }))
                .count(),
            1
        );

        let plans = plan(&*ops, &config(), &req).await.unwrap();
        assert!(plans[0].plan.as_ref().unwrap().is_empty());
        assert_eq!(format_plan(&plans), "[h1] nothing to remove");
        let before = ops.calls().len();
        let (report, audit) = run_down(&ops, &config(), &req).await;
        assert!(report.hosts[0].removed_volumes.is_empty());
        assert!(
            !ops.calls()[before..]
                .iter()
                .any(|c| matches!(c, RecordedCall::RemoveVolume(..)))
        );
        assert!(
            !audit
                .host
                .events()
                .await
                .iter()
                .any(|e| matches!(e.kind, AuditEventKind::VolumeRemoved { .. }))
        );
    }

    /// A volume that another process removes between the plan and the
    /// remove is no removal and no audit event.
    #[tokio::test]
    async fn volume_that_goes_before_the_remove_is_not_counted() {
        let ops = FakeDockerOps::new();
        ops.set_host_volumes("h1", &[]);
        let audit = audit();
        let mut report = HostReport::default();
        let lines = std::sync::Mutex::new(Vec::new());
        remove_volumes(
            &ops,
            &h("h1"),
            &["pgdata".to_string()],
            &audit.down,
            &|l| lines.lock().unwrap().push(l),
            &mut report,
        )
        .await
        .unwrap();
        assert!(report.removed_volumes.is_empty());
        assert!(audit.host.events().await.is_empty());
        assert_eq!(
            *lines.lock().unwrap(),
            ["[h1] volume pgdata is already gone"]
        );
    }

    /// A volume that a service which stays on the host declares too is
    /// not removed.
    #[test]
    fn shared_volume_of_a_staying_service_is_kept() {
        let cfg = Config::parse_str(&CONFIG.replace(
            "domain: web.example.com\n    run: { port: 3000 }",
            "domain: web.example.com\n    run: { port: 3000, volumes: [\"pgdata:/d\"] }",
        ))
        .unwrap();
        let req = DownRequest {
            services: vec!["db".into()],
            volumes: true,
            ..DownRequest::default()
        };
        let selection = select(&cfg, &req).unwrap();
        let host = h("h1");
        let on_host = selection.on_host(&cfg, &host);
        assert!(volumes_to_remove(&cfg, &selection, &host, &on_host, false).is_empty());
        assert_eq!(volume_name("./data:/d"), None);
        assert_eq!(volume_name("/srv:/d"), None);
        assert_eq!(volume_name("cache:/d:ro"), Some("cache"));
    }

    /// `-s api -s db -s api`: `api` depends on `db`, so `api` stops
    /// first, and `api` is in the plan once.
    #[tokio::test]
    async fn scoped_down_stops_in_dependency_order() {
        let ops = fake(&["h1"]);
        let req = DownRequest {
            services: vec!["api".into(), "db".into(), "api".into()],
            ..DownRequest::default()
        };
        let plans = plan(&*ops, &config(), &req).await.unwrap();
        let p = plans[0].plan.as_ref().unwrap();
        let names: Vec<&str> = p.containers.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["api-2222222", "db-0000000", "db-1111111"]);
    }

    #[tokio::test]
    async fn dry_run_plan_changes_nothing_and_takes_no_lock() {
        let ops = fake(&["h1"]);
        let req = DownRequest {
            volumes: true,
            ..DownRequest::default()
        };
        let plans = plan(&*ops, &config(), &req).await.unwrap();
        let p = plans[0].plan.as_ref().unwrap();
        assert_eq!(p.containers.len(), 7);
        assert_eq!(p.networks.len(), 3);
        assert!(p.networks.iter().all(|n| n.blockers.is_empty()));
        for call in ops.calls() {
            assert!(
                matches!(
                    call,
                    RecordedCall::ListContainersByLabel(..)
                        | RecordedCall::ListContainersOnNetwork(..)
                ),
                "a dry run only reads: {call:?}"
            );
        }
        assert_eq!(ops.host_containers("h1"), project());

        let text = format_plan(&plans);
        assert!(
            text.contains("[h1] stop (drain 20s) and remove db-1111111 (service db)"),
            "{text}"
        );
        assert!(
            text.contains("[h1] remove db-0000000 (service db)"),
            "{text}"
        );
        assert!(
            text.contains(&format!("[h1] remove {ADMIN_RELAY_NAME} (admin relay)")),
            "{text}"
        );
        assert!(text.contains("[h1] remove network yoink-ingress"), "{text}");
        assert!(
            text.contains("[h1] remove volume pgdata and its data"),
            "{text}"
        );
    }

    /// A host that fails does not stop the others, and the run is an
    /// error.
    #[tokio::test]
    async fn failing_host_does_not_stop_the_others() {
        let ops = fake(&["h1", "h2"]);
        ops.fail_host("h2");
        let (report, audit) = run_down(&ops, &two_hosts(), &DownRequest::default()).await;
        assert_eq!(report.hosts.len(), 2);
        assert_eq!(report.hosts[0].error, None);
        assert!(ops.host_containers("h1").is_empty());
        let h2 = &report.hosts[1];
        assert!(
            h2.error.as_deref().unwrap().contains("deploy lock"),
            "{h2:?}"
        );
        assert_eq!(ops.host_containers("h2"), project());

        let text = format_report(&report);
        assert!(
            text.contains("[h1] done: 7 container(s), 3 network(s), 0 volume(s) removed"),
            "{text}"
        );
        assert!(text.contains("[h2] FAILED"), "{text}");
        assert!(text.contains("continued on the other hosts"), "{text}");
        let err = exit_status(&report).unwrap_err().to_string();
        assert_eq!(err, "down failed on 1 of 2 host(s): h2");
        let operator = audit.operator.events().await;
        assert!(matches!(
            &operator[1].kind,
            AuditEventKind::RunFinished { ok: false, error: Some(e), .. } if e.starts_with("h2: ")
        ));
    }

    /// While another run holds the lock, the host fails and keeps
    /// everything. The lock of the other run stays.
    #[tokio::test]
    async fn held_lock_removes_nothing() {
        let ops = fake(&["h1"]);
        ops.push_create_container(Err(DockerError::Bollard {
            host: "h1".into(),
            error: bollard::errors::Error::DockerResponseServerError {
                status_code: 409,
                message: "name in use".into(),
            },
        }));
        let mut held = project();
        held.push(container(lock::LOCK_NAME, None, "running", &[]));
        ops.set_host_containers("h1", held.clone());
        let (report, _audit) = run_down(&ops, &config(), &DownRequest::default()).await;
        assert!(
            report.hosts[0]
                .error
                .as_deref()
                .unwrap()
                .contains("`yoink up`")
        );
        assert_eq!(ops.host_containers("h1"), held);
    }

    #[tokio::test]
    async fn unknown_host_or_service_is_an_error() {
        let ops = fake(&["h1"]);
        let bad_service = DownRequest {
            services: vec!["apii".into()],
            ..DownRequest::default()
        };
        let err = plan(&*ops, &config(), &bad_service).await.unwrap_err();
        assert!(matches!(err, DownError::UnknownService { ref name, .. } if name == "apii"));
        assert!(err.to_string().contains("known: "), "{err}");

        let bad_host = DownRequest {
            host: Some("h9".into()),
            ..DownRequest::default()
        };
        let err = plan(&*ops, &config(), &bad_host).await.unwrap_err();
        assert!(err.to_string().contains("unknown --host \"h9\""), "{err}");
        let dyn_ops: Arc<dyn DockerOps> = ops.clone();
        let audit = audit();
        assert!(
            run(&dyn_ops, &config(), &bad_host, None, &audit.down, &|_| {})
                .await
                .is_err()
        );
        assert!(ops.calls().is_empty(), "{:?}", ops.calls());
    }

    /// `--host` keeps the down on that host, and a service that does not
    /// run there is an error.
    #[tokio::test]
    async fn host_filter_respects_the_hosts_of_a_service() {
        let cfg = Config::parse_str(&two_hosts_yaml_with_db_on_h2()).unwrap();
        let only_db_on_h1 = DownRequest {
            services: vec!["db".into()],
            host: Some("h1".into()),
            ..DownRequest::default()
        };
        assert!(matches!(
            select(&cfg, &only_db_on_h1),
            Err(DownError::NotOnHost { .. })
        ));
        let ops = fake(&["h1", "h2"]);
        let plans = plan(&*ops, &cfg, &DownRequest::default()).await.unwrap();
        let h1 = plans[0].plan.as_ref().unwrap();
        assert!(
            !h1.containers
                .iter()
                .any(|c| c.service.as_deref() == Some("db"))
        );
        assert!(
            h1.notes.iter().any(|n| n.contains("db-1111111")),
            "{:?}",
            h1.notes
        );
        let h2 = plans[1].plan.as_ref().unwrap();
        assert!(h2.containers.iter().any(|c| c.name == "db-1111111"));
    }

    fn two_hosts_yaml_with_db_on_h2() -> String {
        CONFIG
            .replace(
                "  - { address: h1, user: root }\n",
                "  - { address: h1, user: root }\n  - { address: h2, user: root }\n",
            )
            .replace("    tag: \"16\"\n", "    tag: \"16\"\n    hosts: [h2]\n")
    }
}
