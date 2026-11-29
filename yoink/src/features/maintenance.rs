//! `yoink maintenance on|off|status`: put routed services in
//! maintenance, so that the proxy answers their requests with a 503
//! page instead of the upstream, and take them out again.
//!
//! The state is a file on the `yoink_caddy_config` volume of each proxy
//! host, see [`crate::proxy::maintenance`]. Each Caddy push reads it, so
//! a `yoink up` keeps the page, and the proxy keeps it over a restart.
//!
//! Per host, `on` and `off` take the deploy lock, write the state, push
//! the Caddy config, and release the lock. When the push fails, yoink
//! writes the old state back and pushes again, because a failed push
//! can still apply. Then the state and the routes agree. Each host has
//! its own lock and its own result.

use std::collections::BTreeSet;
use std::sync::Arc;

use thiserror::Error;

use crate::base::bundle::SecretsBundle;
use crate::base::host::Host;
use crate::config::{Config, ConfigError, PROXY_SERVICE_NAME, ServiceConfig};
use crate::deploy::lock;
use crate::docker_ops::DockerOps;
use crate::features::audit::{self, AuditEventKind, AuditSink, RunContext};
use crate::proxy::maintenance::{self as state, MaintenanceState};

/// The services and the host that the operator selected.
#[derive(Debug, Clone, Default)]
pub struct MaintenanceRequest {
    /// `--service`. Empty: every routed service.
    pub services: Vec<String>,
    /// `--host`. `None`: every host of the proxy.
    pub host: Option<String>,
}

/// What `on` and `off` do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Change {
    /// `on`, with `--message`.
    On {
        message: Option<String>,
    },
    Off,
    /// `off --reset`: write the empty state, also over a state file
    /// that yoink cannot read. Every service on the host leaves
    /// maintenance.
    Reset,
}

impl Change {
    /// The command, for the audit log and the output.
    fn command(&self) -> &'static str {
        match self {
            Change::On { .. } => "maintenance on",
            Change::Off => "maintenance off",
            Change::Reset => "maintenance off --reset",
        }
    }
}

#[derive(Debug, Error)]
pub enum MaintenanceError {
    #[error(
        "`proxy.enabled: false` turns the proxy off, so no route can show a maintenance page. \
         Remove it, and run `yoink up` to start the proxy"
    )]
    ProxyDisabled,
    #[error("no service has `domain:`, so the proxy routes nothing to put in maintenance")]
    NoRoutedServices,
    #[error("--service {name:?} is not a routed service (a service with `domain:`); routed: {}", routed.join(", "))]
    NotRouted { name: String, routed: Vec<String> },
    #[error("the proxy does not run on --host {host:?} (see the `hosts:` of the routed services)")]
    NotProxyHost { host: String },
    #[error("--reset replaces the state of every service on the host, so it takes no --service")]
    ResetWithService,
    #[error(transparent)]
    Config(#[from] ConfigError),
}

/// The audit sinks and the run context of one `on` or `off`.
pub struct MaintenanceAudit {
    ctx: RunContext,
    /// Lock and maintenance events of each host.
    host: Arc<dyn AuditSink>,
    /// `RunStarted` and `RunFinished`.
    operator: Arc<dyn AuditSink>,
}

impl MaintenanceAudit {
    #[must_use]
    pub fn new(ctx: RunContext, host: Arc<dyn AuditSink>, operator: Arc<dyn AuditSink>) -> Self {
        Self {
            ctx,
            host,
            operator,
        }
    }
}

/// What `on` or `off` did on one host.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HostReport {
    pub host: String,
    /// The services that the change applied to.
    pub services: Vec<String>,
    /// Set when the host failed. Then the state and the routes are as
    /// before, unless the error says otherwise.
    pub error: Option<String>,
}

struct Selection<'a> {
    unscoped: bool,
    services: Vec<&'a ServiceConfig>,
    hosts: Vec<Host>,
}

impl Selection<'_> {
    fn names(&self) -> Vec<String> {
        self.services.iter().map(|s| s.name.clone()).collect()
    }
}

/// Check the flags against the config and find the proxy hosts. An
/// unknown `--service` or `--host` is an error, so a typo does not
/// leave a site up.
fn select<'a>(
    config: &'a Config,
    req: &MaintenanceRequest,
) -> Result<Selection<'a>, MaintenanceError> {
    config.require_hosts()?;
    let routed = config.proxied_services();
    if !config.proxy_enabled() && !routed.is_empty() {
        return Err(MaintenanceError::ProxyDisabled);
    }
    let proxy = config
        .service(PROXY_SERVICE_NAME)
        .filter(|_| !routed.is_empty())
        .ok_or(MaintenanceError::NoRoutedServices)?;
    if let Some(name) = req
        .services
        .iter()
        .find(|n| !routed.iter().any(|s| &s.name == *n))
    {
        return Err(MaintenanceError::NotRouted {
            name: name.clone(),
            routed: routed.iter().map(|s| s.name.clone()).collect(),
        });
    }
    let proxy_hosts = config.fleet_for(proxy);
    let hosts: Vec<Host> = config
        .require_fleet_matching(req.host.as_deref())?
        .into_iter()
        .filter(|h| proxy_hosts.contains(h))
        .collect();
    if hosts.is_empty() {
        return Err(MaintenanceError::NotProxyHost {
            host: req.host.clone().unwrap_or_default(),
        });
    }
    let unscoped = req.services.is_empty();
    Ok(Selection {
        unscoped,
        services: routed
            .into_iter()
            .filter(|s| unscoped || req.services.contains(&s.name))
            .collect(),
        hosts,
    })
}

/// Apply `change` on each selected proxy host. Writes `RunStarted` and
/// `RunFinished` to the operator log, and the lock and
/// `MaintenanceOn` / `MaintenanceOff` events to each host log.
pub async fn run(
    ops: &Arc<dyn DockerOps>,
    config: &Config,
    req: &MaintenanceRequest,
    change: &Change,
    secrets: Option<&SecretsBundle>,
    audit: &MaintenanceAudit,
    on_line: &(dyn Fn(String) + Send + Sync),
) -> Result<Vec<HostReport>, MaintenanceError> {
    if *change == Change::Reset && !req.services.is_empty() {
        return Err(MaintenanceError::ResetWithService);
    }
    let selection = select(config, req)?;
    let command = change.command();
    audit::emit_operator(
        &audit.operator,
        &audit.ctx,
        "",
        AuditEventKind::RunStarted {
            command: command.into(),
            services: selection.names(),
        },
    )
    .await;
    let hosts = selection.hosts.iter().map(|host| {
        let selection = &selection;
        async move {
            change_host(
                ops, config, selection, host, change, secrets, audit, on_line,
            )
            .await
        }
    });
    let reports = futures_util::future::join_all(hosts).await;
    let failed: Vec<String> = reports
        .iter()
        .filter_map(|r| Some(format!("{}: {}", r.host, r.error.as_deref()?)))
        .collect();
    audit::emit_operator(
        &audit.operator,
        &audit.ctx,
        "",
        AuditEventKind::RunFinished {
            command: command.into(),
            ok: failed.is_empty(),
            error: (!failed.is_empty()).then(|| failed.join("; ")),
        },
    )
    .await;
    audit.host.flush().await;
    audit.operator.flush().await;
    Ok(reports)
}

#[allow(clippy::too_many_arguments)] // the run context of one host: each argument is used
async fn change_host(
    ops: &Arc<dyn DockerOps>,
    config: &Config,
    selection: &Selection<'_>,
    host: &Host,
    change: &Change,
    secrets: Option<&SecretsBundle>,
    audit: &MaintenanceAudit,
    on_line: &(dyn Fn(String) + Send + Sync),
) -> HostReport {
    let mut report = HostReport {
        host: host.address.clone(),
        ..HostReport::default()
    };
    let locks = match lock::acquire_all(ops, vec![host.clone()], |_, _| {}).await {
        Ok(locks) => locks,
        Err((_, e @ lock::LockError::Held { .. })) => {
            report.error = Some(format!(
                "could not get the deploy lock: {e}. A `yoink up` can be in progress. \
                 Run the command again when it is complete. Nothing changed on this host"
            ));
            return report;
        }
        Err((_, e)) => {
            report.error = Some(format!(
                "could not get the deploy lock: {e}. Nothing changed on this host"
            ));
            return report;
        }
    };
    let emit = |kind| audit::emit(&audit.host, &audit.ctx, &host.address, kind);
    emit(AuditEventKind::LockAcquired).await;
    let result = apply(&**ops, config, selection, host, change, secrets, &audit.ctx).await;
    if let Ok(services) = &result {
        let kind = match change {
            Change::On { message } => AuditEventKind::MaintenanceOn {
                services: services.clone(),
                message: message.clone(),
            },
            Change::Off | Change::Reset => AuditEventKind::MaintenanceOff {
                services: services.clone(),
            },
        };
        emit(kind).await;
    }
    for lock in locks {
        lock.release(&**ops).await;
    }
    emit(AuditEventKind::LockReleased).await;
    match result {
        Ok(services) => {
            let what = change.command();
            on_line(format!("[{}] {what}: {}", host.address, list(&services)));
            report.services = services;
        }
        Err(e) => report.error = Some(e),
    }
    report
}

/// Under the lock: write the new state, then push. On a failed push,
/// write the old state back. Returns the services that changed state,
/// or for `on` the services that got the (new) page. A reset of a
/// state that yoink cannot read returns each routed service of the
/// config: yoink cannot know which of them were on.
async fn apply(
    ops: &dyn DockerOps,
    config: &Config,
    selection: &Selection<'_>,
    host: &Host,
    change: &Change,
    secrets: Option<&SecretsBundle>,
    ctx: &RunContext,
) -> Result<Vec<String>, String> {
    let proxy = state::running_proxy(ops, host)
        .await
        .map_err(|e| format!("could not find the proxy: {e}"))?
        .ok_or("the proxy does not run on this host. Run `yoink up` first")?;
    // The push renders the routes of this config only.
    let managed = ops
        .list_containers_by_label(host, "yoink.managed=true")
        .await
        .map_err(|e| format!("could not list the containers: {e}"))?;
    let undeclared = crate::features::down::undeclared_services(&managed, config);
    if !undeclared.is_empty() {
        return Err(format!(
            "{}. Otherwise, `yoink maintenance` cannot run on this host. Nothing changed on this \
             host",
            crate::features::down::shared_proxy_refusal(&undeclared)
        ));
    }
    // `None`: a state file that yoink cannot read, which only `--reset`
    // replaces.
    let before = match state::read(ops, host, &proxy).await {
        Ok(before) => Some(before),
        Err(state::StateError::Invalid { .. }) if *change == Change::Reset => None,
        Err(e) => return Err(e.to_string()),
    };
    let mut after = before.clone().unwrap_or_default();
    let services: Vec<String> = match change {
        Change::On { message } => {
            for svc in &selection.services {
                after.turn_on(&svc.name, message.as_deref(), &ctx.actor);
            }
            selection.names()
        }
        Change::Off => {
            // An unscoped `off` also removes the entries of services
            // that are not in the config any more.
            let targets: Vec<String> = if selection.unscoped {
                after.services().map(str::to_string).collect()
            } else {
                selection.names()
            };
            targets.into_iter().filter(|s| after.turn_off(s)).collect()
        }
        Change::Reset => {
            after = MaintenanceState::default();
            before.as_ref().map_or_else(
                || selection.names(),
                |b| b.services().map(str::to_string).collect(),
            )
        }
    };
    state::write(ops, host, &proxy, &after)
        .await
        .map_err(|e| format!("could not write the maintenance state: {e}"))?;
    // The push renders the full config for the new state, as each
    // `yoink up` does.
    let none = BTreeSet::new();
    let push = || crate::deploy::push_caddy_config_without(ops, host, config, secrets, &none);
    let Err(e) = push().await else {
        return Ok(services);
    };
    let Some(before) = before else {
        // The old file was not valid: do not write it back.
        return Err(format!(
            "{e}. yoink keeps the empty state, so the next Caddy push ends maintenance. Run \
             `yoink maintenance off` again to push it"
        ));
    };
    Err(restore(ops, host, &proxy, &before, &e.to_string(), push).await)
}

/// After the push `failed`: write the state `before` back, and push
/// again. A failed push can still apply: Caddy can load the config and
/// then fail the read-back or the route count check, or the tunnel can
/// drop after Caddy got the config. The second push makes Caddy serve
/// the old state again. Returns the error of the host.
async fn restore<F, Fut>(
    ops: &dyn DockerOps,
    host: &Host,
    proxy: &str,
    before: &MaintenanceState,
    failed: &str,
    push: F,
) -> String
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Result<(), crate::deploy::DeployError>>,
{
    if let Err(w) = state::write(ops, host, proxy, before).await {
        return format!(
            "{failed}. yoink could not write the old maintenance state back ({w}). Caddy can \
             serve the old or the new state, and the next Caddy push uses the new state. Run \
             this `yoink maintenance` command again"
        );
    }
    match push().await {
        Ok(()) => format!(
            "{failed}. yoink wrote the old maintenance state back and pushed it again, so \
             nothing changed"
        ),
        Err(second) => format!(
            "{failed}. yoink wrote the old maintenance state back, but the second push, which \
             routes Caddy for the old state, failed too: {second}. Caddy can still serve the \
             new state, so Caddy and the maintenance state can disagree. Run this `yoink \
             maintenance` command again, or run `yoink up` to push the old state"
        ),
    }
}

/// The state on one proxy host for `status`.
#[derive(Debug)]
pub struct HostStatus {
    host: String,
    /// `Ok(None)`: no proxy runs.
    state: Result<Option<MaintenanceState>, String>,
}

/// What `status` read.
#[derive(Debug)]
pub struct Status {
    /// The selected routed services of the config.
    services: Vec<String>,
    /// No `--service`: also show the entries of services that are not
    /// in the config.
    unscoped: bool,
    hosts: Vec<HostStatus>,
}

/// Read the state of each selected proxy host. Takes no lock.
pub async fn status(
    ops: &dyn DockerOps,
    config: &Config,
    req: &MaintenanceRequest,
) -> Result<Status, MaintenanceError> {
    let selection = select(config, req)?;
    let reads = selection.hosts.iter().map(|host| async move {
        HostStatus {
            host: host.address.clone(),
            state: read_host(ops, host).await,
        }
    });
    Ok(Status {
        services: selection.names(),
        unscoped: selection.unscoped,
        hosts: futures_util::future::join_all(reads).await,
    })
}

async fn read_host(ops: &dyn DockerOps, host: &Host) -> Result<Option<MaintenanceState>, String> {
    let Some(proxy) = state::running_proxy(ops, host)
        .await
        .map_err(|e| format!("could not find the proxy: {e}"))?
    else {
        return Ok(None);
    };
    state::read(ops, host, &proxy)
        .await
        .map(Some)
        .map_err(|e| e.to_string())
}

/// One row for each host and service: `on` or `off`, and for `on` the
/// time, the operator and the message. Without `--service`, also one
/// row for each entry of a service that is not in the config.
#[must_use]
pub fn format_status(status: &Status) -> String {
    let services = &status.services;
    let mut rows: Vec<[String; 6]> =
        vec![["HOST", "SERVICE", "STATE", "SINCE", "BY", "MESSAGE"].map(str::to_string)];
    let on = |host: &str, svc: &str, state: &str, e: &state::Entry| {
        [
            host.to_string(),
            svc.to_string(),
            state.to_string(),
            e.since().into(),
            e.by().into(),
            e.message().unwrap_or_default().into(),
        ]
    };
    for h in &status.hosts {
        let state = match &h.state {
            Ok(Some(state)) => state,
            Ok(None) => {
                rows.push(row(&h.host, "-", "unknown: the proxy does not run"));
                continue;
            }
            Err(e) => {
                rows.push(row(&h.host, "-", &format!("unknown: {e}")));
                continue;
            }
        };
        for svc in services {
            rows.push(match state.entry(svc) {
                Some(e) => on(&h.host, svc, "on", e),
                None => row(&h.host, svc, "off"),
            });
        }
        if status.unscoped {
            for svc in state
                .services()
                .filter(|s| !services.iter().any(|n| n == s))
            {
                if let Some(e) = state.entry(svc) {
                    rows.push(on(&h.host, svc, "on (not in the config)", e));
                }
            }
        }
    }
    let width = |i: usize| rows.iter().map(|r| r[i].chars().count()).max().unwrap_or(0);
    let widths: Vec<usize> = (0..6).map(width).collect();
    rows.iter()
        .map(|r| {
            r.iter()
                .zip(&widths)
                .map(|(cell, w)| format!("{cell:<w$}"))
                .collect::<Vec<_>>()
                .join("  ")
                .trim_end()
                .to_string()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn row(host: &str, service: &str, state: &str) -> [String; 6] {
    [
        host.to_string(),
        service.to_string(),
        state.to_string(),
        String::new(),
        String::new(),
        String::new(),
    ]
}

/// The check that `yoink up` makes under the lock, before it changes a
/// container. Returns one warning for each proxy host with routed
/// services in maintenance: the deploy keeps their 503 page, because
/// each push reads the state. An error when yoink cannot read the state
/// of a proxy host: each Caddy push of that host fails, so the deploy
/// would stop after it replaced containers.
pub async fn up_check(ops: &dyn DockerOps, config: &Config) -> Result<Vec<String>, String> {
    let Ok(selection) = select(config, &MaintenanceRequest::default()) else {
        return Ok(Vec::new());
    };
    let reads = selection
        .hosts
        .iter()
        .map(|host| async move { (host.address.clone(), read_host(ops, host).await) });
    let mut lines = Vec::new();
    let mut errors = Vec::new();
    for (host, result) in futures_util::future::join_all(reads).await {
        match result {
            Ok(Some(state)) => {
                let on: Vec<String> = selection
                    .names()
                    .into_iter()
                    .filter(|s| state.entry(s).is_some())
                    .collect();
                if !on.is_empty() {
                    lines.push(format!(
                        "warning: [{host}] maintenance is on for {}: this deploy keeps the 503 \
                         page. Run `yoink maintenance off` to route requests to the services again",
                        list(&on)
                    ));
                }
            }
            Ok(None) => {}
            Err(e) => errors.push(format!(
                "[{host}] could not read the maintenance state: {e}"
            )),
        }
    }
    if errors.is_empty() {
        Ok(lines)
    } else {
        Err(format!(
            "{}. Each Caddy push of the host fails until yoink can read the state, so `yoink up` \
             stops before it changes a container",
            errors.join("; ")
        ))
    }
}

fn list(services: &[String]) -> String {
    if services.is_empty() {
        "no service changed".to_string()
    } else {
        services.join(", ")
    }
}

/// `yoink maintenance on|off`: run the change and print one line for
/// each host. An error when a host failed.
pub async fn cmd_change(
    ops: Arc<dyn DockerOps>,
    config: &Config,
    req: &MaintenanceRequest,
    change: &Change,
) -> anyhow::Result<()> {
    if let Change::On { message: Some(_) } = change {
        let selection = select(config, req)?;
        for svc in selection
            .services
            .iter()
            .filter(|s| s.maintenance_page.is_some())
        {
            eprintln!(
                "note: {} has `maintenance_page:`, so its page does not show --message",
                svc.name
            );
        }
    }
    let secrets = crate::secrets::load_bundle(config).await?;
    let audit = MaintenanceAudit::new(
        RunContext::new("maintenance"),
        crate::features::down::host_audit_sink(&*ops, config).await,
        Arc::new(audit::OperatorAuditSink::new()),
    );
    let reports = run(
        &ops,
        config,
        req,
        change,
        secrets.as_ref(),
        &audit,
        &|line| {
            eprintln!("{line}");
        },
    )
    .await?;
    let failed: Vec<&HostReport> = reports.iter().filter(|r| r.error.is_some()).collect();
    for r in &failed {
        eprintln!(
            "[{}] FAILED: {}",
            r.host,
            r.error.as_deref().unwrap_or_default()
        );
    }
    if failed.is_empty() {
        return Ok(());
    }
    anyhow::bail!(
        "maintenance failed on {} of {} host(s): {}",
        failed.len(),
        reports.len(),
        failed
            .iter()
            .map(|r| r.host.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    )
}

/// `yoink maintenance status`: print the state of each proxy host.
pub async fn cmd_status(
    ops: &dyn DockerOps,
    config: &Config,
    req: &MaintenanceRequest,
) -> anyhow::Result<()> {
    println!("{}", format_status(&status(ops, config, req).await?));
    Ok(())
}

#[cfg(test)]
mod tests;
