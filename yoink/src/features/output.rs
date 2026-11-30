//! Human-readable formatters for the CLI. Two flavors:
//!  - `format_status_table` — one row per (host, container), tabled.
//!  - `format_deploy_event` — one short line per event, suitable for
//!    piping through `task yoink:run -- deploy` or echoing to stderr.

/// Render a byte count as `512 MiB`, `1.5 GiB`, etc. Uses 1024-base
/// units; rounds GiB to one decimal so the most common case is readable.
///
/// `i64`→`f64` is lossy beyond ~9 PiB which we'll never have to worry
/// about for memory or single-container counters.
#[allow(clippy::cast_precision_loss)]
#[must_use]
pub fn format_bytes(bytes: i64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = KIB * 1024.0;
    const GIB: f64 = MIB * 1024.0;
    const TIB: f64 = GIB * 1024.0;
    let b = bytes as f64;
    if b >= TIB {
        format!("{:.1} TiB", b / TIB)
    } else if b >= GIB {
        format!("{:.1} GiB", b / GIB)
    } else if b >= MIB {
        format!("{:.0} MiB", b / MIB)
    } else if b >= KIB {
        format!("{:.0} KiB", b / KIB)
    } else {
        format!("{bytes} B")
    }
}

/// Render a Unix epoch as a compact relative duration ("5s", "12m",
/// "2h", "3d"). Uses the wall clock at call time as the reference,
/// so calling repeatedly on the same value tracks the container
/// aging in the dashboard. Returns "-" for `None` and "0s" for
/// future-dated values (clock skew between operator and host).
#[must_use]
pub fn format_relative_time(epoch_unix: Option<i64>) -> String {
    let Some(then) = epoch_unix else {
        return "-".into();
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX));
    let diff = now.saturating_sub(then).max(0);
    if diff < 60 {
        format!("{diff}s")
    } else if diff < 3600 {
        format!("{}m", diff / 60)
    } else if diff < 86_400 {
        format!("{}h", diff / 3600)
    } else {
        format!("{}d", diff / 86_400)
    }
}

use tabled::Table;
use tabled::Tabled;
use tabled::settings::Style;

use crate::deploy::{DeployEvent, ServiceDeployReport};
use crate::features::status::StatusReport;

#[derive(Tabled)]
struct StatusRow {
    host: String,
    service: String,
    container: String,
    state: String,
    health: String,
    version: String,
    created: String,
}

/// Pretty-print a `StatusReport` as a table. Empty hosts produce a single
/// row with `(none)` placeholders so the user sees them explicitly.
#[must_use]
pub fn format_status_table(report: &StatusReport) -> String {
    let mut rows: Vec<StatusRow> = Vec::new();
    for host in &report.hosts {
        if host.containers.is_empty() {
            rows.push(StatusRow {
                host: host.host.clone(),
                service: "-".into(),
                container: "(none)".into(),
                state: "-".into(),
                health: "-".into(),
                version: "-".into(),
                created: "-".into(),
            });
            continue;
        }
        for c in &host.containers {
            rows.push(StatusRow {
                host: host.host.clone(),
                service: c.yoink_service.clone().unwrap_or_else(|| "-".into()),
                container: c.name.clone(),
                state: c.state.as_str().to_string(),
                health: c
                    .health_hint()
                    .map_or_else(|| "-".to_string(), |h| h.as_str().to_string()),
                version: c.yoink_version.clone().unwrap_or_else(|| "-".into()),
                created: format_relative_time(c.created_unix),
            });
        }
    }
    let mut table = Table::new(rows);
    table.with(Style::psql());
    format!("{table}")
}

/// One-line summary of a `DeployEvent`, suitable for `eprintln!`.
/// `service` is the optional service-context tag the reconcile loop
/// supplies for events emitted while deploying a specific service —
/// used to prefix lines with `[svc]` so concurrent-wave logs stay
/// visually separable. `None` for top-level events (network setup,
/// global hooks, prefetch).
#[must_use]
pub fn format_deploy_event(service: Option<&str>, event: &DeployEvent) -> String {
    let line = format_deploy_event_body(event);
    match service {
        Some(s) => format!("[{s}] {line}"),
        None => line,
    }
}

fn format_deploy_event_body(event: &DeployEvent) -> String {
    match event {
        DeployEvent::Started { service, tag, host } => {
            format!("[{host}] deploying {service}:{tag}")
        }
        DeployEvent::HookStarted { name, phase } => {
            format!("running {} hook {name}", phase.label())
        }
        DeployEvent::HookFinished { name, .. } => format!("hook {name} complete"),
        DeployEvent::HookOutput { name, line } => format!("hook {name}: {line}"),
        DeployEvent::HealthcheckSkipped { host, container } => {
            format!("[{host}] {container} healthcheck skipped (none configured)")
        }
        DeployEvent::NetworkReady {
            host,
            network,
            created,
        } => {
            let suffix = if *created { "(created)" } else { "(exists)" };
            format!("[{host}] network {network} ready {suffix}")
        }
        DeployEvent::PullStarted { host, image, tag } => {
            format!(
                "[{host}] pulling {}",
                crate::base::image::image_reference(image, tag)
            )
        }
        DeployEvent::PullFinished { host } => format!("[{host}] pull complete"),
        DeployEvent::ContainerStarted { host, container } => {
            format!("[{host}] started {container}")
        }
        DeployEvent::HealthcheckHealthy {
            host,
            container,
            attempts,
            probe,
        } => format!("[{host}] {container} healthy ({probe} probe, {attempts} attempt(s))"),
        DeployEvent::OldContainerStopped { host, container } => {
            format!("[{host}] stopped old {container}")
        }
        DeployEvent::OldContainerRestarted { host, container } => {
            format!("[{host}] started old {container} again after the failed deploy")
        }
        DeployEvent::AlreadyAtSpec { host, container } => {
            format!("[{host}] {container} already at spec — no-op")
        }
        DeployEvent::ContainerLogTail {
            host,
            container,
            lines,
        } => {
            // Multi-line: header + each log line indented so it
            // stands out from the surrounding deploy events.
            let mut out = format!(
                "[{host}] {container} log tail (last {} lines):",
                lines.len()
            );
            for l in lines {
                out.push_str("\n    ");
                out.push_str(l.trim_end_matches('\n'));
            }
            out
        }
        DeployEvent::ContainerLogTailUnavailable {
            host,
            container,
            error,
        } => format!("[{host}] {container} log tail unavailable: {error}"),
        DeployEvent::Done { host, container } => format!("[{host}] done — {container}"),
        DeployEvent::AdminNetworkContainersDisconnected { host, containers } => format!(
            "[{host}] warning: disconnected {} from {}. An earlier yoink version put \
             these containers on it. Only the admin relay stays on it, and a proxy of \
             yoink v0.22 or earlier until a deploy recreates it.",
            containers.join(", "),
            crate::config::ADMIN_NETWORK,
        ),
        DeployEvent::AdminRelayCreated { host } => format!(
            "[{host}] admin relay {} created",
            crate::config::ADMIN_RELAY_NAME
        ),
        DeployEvent::ProxyAdminUpgradePending {
            hosts,
            exposed,
            kept,
            unknown,
        } => format_proxy_admin_upgrade_pending(hosts, exposed, kept, unknown),
        DeployEvent::ProxyAdminMoveFailed { host, error } => format!(
            "[{host}] warning: could not move the admin API of the old proxy to the socket \
             before the stop: {error}. The deploy continues. The new proxy can start without \
             routes. yoink adds them after its healthcheck."
        ),
        DeployEvent::AdminRelaySkipped { host, image } => format!(
            "[{host}] warning: the admin relay {relay} does not run, and the proxy image \
             {image} is not on the host. This run does not deploy the proxy, so yoink does \
             not pull the image and does not create the relay. Run `yoink up --service {proxy}` \
             or an unscoped `yoink up` to create it.",
            relay = crate::config::ADMIN_RELAY_NAME,
            proxy = crate::config::PROXY_SERVICE_NAME,
        ),
    }
}

/// The end-of-run warning for a proxy of yoink v0.22 or earlier on
/// `hosts`. On the hosts in `exposed`, the admin API did not move to
/// the socket. On the hosts in `kept`, yoink does not move it, because
/// the Caddy of the proxy is too old. On the hosts in `unknown`, yoink
/// could not ask the relay.
fn format_proxy_admin_upgrade_pending(
    hosts: &[String],
    exposed: &[String],
    kept: &[String],
    unknown: &[String],
) -> String {
    use std::fmt::Write;
    let mut exposed = if exposed.is_empty() {
        String::new()
    } else {
        format!(
            " On {}, the admin API is still on 0.0.0.0:{}, and each container on {} \
             can reach it.",
            exposed.join(", "),
            crate::config::LEGACY_ADMIN_PORT,
            crate::config::INGRESS_NETWORK,
        )
    };
    if !kept.is_empty() {
        write!(
            exposed,
            " On {}, the proxy runs Caddy 2.6.0 or earlier. This Caddy cannot bind the admin \
             socket again after a restart, so yoink keeps the admin API on port {} until \
             `yoink up --service {}` recreates the proxy.",
            kept.join(", "),
            crate::config::LEGACY_ADMIN_PORT,
            crate::config::PROXY_SERVICE_NAME,
        )
        .expect("write to String never fails");
    }
    if !unknown.is_empty() {
        write!(
            exposed,
            " On {}, yoink could not check whether the admin API moved to the socket.",
            unknown.join(", "),
        )
        .expect("write to String never fails");
    }
    format!(
        "warning: the proxy on {} is from yoink v0.22 or earlier.{exposed} Its Docker \
         HEALTHCHECK uses the admin port 2019, so Docker shows the proxy as unhealthy \
         after its admin API moves to the socket. Run `yoink up --service {}` or an \
         unscoped `yoink up` to recreate the proxy.",
        hosts.join(", "),
        crate::config::PROXY_SERVICE_NAME,
    )
}

/// Multi-line summary printed at the end of a successful reconcile.
#[must_use]
pub fn format_deploy_summary(reports: &[ServiceDeployReport]) -> String {
    use std::fmt::Write;
    let mut out = format!("✓ reconciled {} service(s)", reports.len());
    for report in reports {
        write!(out, "\n  {}:{}", report.service, report.tag).expect("write to String never fails");
        for h in &report.hosts {
            write!(
                out,
                "\n    {}: {} (healthy after {} attempt(s); stopped {} old)",
                h.host,
                h.container,
                h.healthcheck_attempts,
                h.stopped_old.len()
            )
            .expect("write to String never fails");
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::docker_ops::ContainerInfo;
    use crate::features::status::{HostStatus, StatusReport};
    use std::collections::BTreeMap;

    #[test]
    fn hook_start_line_names_the_phase() {
        use crate::deploy::HookPhase;
        let line = |phase| {
            format_deploy_event(
                Some("api"),
                &DeployEvent::HookStarted {
                    name: "smoke".into(),
                    phase,
                },
            )
        };
        assert_eq!(
            line(HookPhase::PreDeploy),
            "[api] running pre-deploy hook smoke"
        );
        assert_eq!(
            line(HookPhase::PostDeploy),
            "[api] running post-deploy hook smoke"
        );
    }

    fn sample_report() -> StatusReport {
        StatusReport {
            hosts: vec![
                HostStatus {
                    host: "host-a".into(),
                    containers: vec![ContainerInfo {
                        host: "host-a".into(),
                        name: "app-a-a1b2c3d".into(),
                        image: String::new(),
                        state: "running".into(),
                        status_text: "Up 2 hours (healthy)".into(),
                        created_unix: Some(1_735_128_000),
                        yoink_service: Some("app-a".into()),
                        yoink_version: Some("a1b2c3d".into()),
                        yoink_spec_hash: None,
                        yoink_deployed_by: None,
                        yoink_deployed_at: None,
                        networks: Vec::new(),
                        other_labels: BTreeMap::new(),
                    }],
                },
                HostStatus {
                    host: "host-b".into(),
                    containers: vec![],
                },
            ],
            failed: Vec::new(),
        }
    }

    #[test]
    fn status_table_renders_running_and_empty_host() {
        let s = format_status_table(&sample_report());
        assert!(s.contains("app-a-a1b2c3d"));
        assert!(s.contains("healthy"));
        assert!(s.contains("(none)"));
    }

    #[test]
    fn format_bytes_humanizes_to_kib_mib_gib() {
        assert_eq!(format_bytes(0), "0 B");
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(2 * 1024), "2 KiB");
        assert_eq!(format_bytes(512 * 1024 * 1024), "512 MiB");
        assert_eq!(format_bytes(1024 * 1024 * 1024), "1.0 GiB");
        assert_eq!(format_bytes(32 * 1024 * 1024 * 1024), "32.0 GiB");
    }

    #[test]
    fn deploy_event_format_started() {
        assert_eq!(
            format_deploy_event(
                None,
                &DeployEvent::Started {
                    service: "app-a".into(),
                    tag: "a1b2c3d".into(),
                    host: "host-a".into(),
                }
            ),
            "[host-a] deploying app-a:a1b2c3d"
        );
    }

    /// A run that keeps a v0.22 proxy tells the operator how to
    /// recreate it, and why Docker shows it as unhealthy.
    #[test]
    fn deploy_event_format_proxy_admin_upgrade_pending() {
        let line = format_deploy_event(
            None,
            &DeployEvent::ProxyAdminUpgradePending {
                hosts: vec!["h1".into(), "h2".into()],
                exposed: Vec::new(),
                kept: Vec::new(),
                unknown: Vec::new(),
            },
        );
        assert!(!line.contains("0.0.0.0"), "got: {line}");
        assert!(
            line.starts_with("warning: the proxy on h1, h2 is from yoink v0.22 or earlier."),
            "got: {line}"
        );
        assert!(
            line.contains("`yoink up --service yoink-proxy` or an unscoped `yoink up`"),
            "got: {line}"
        );
        assert!(
            line.contains("Docker shows the proxy as unhealthy"),
            "got: {line}"
        );
    }

    /// An old proxy whose admin API did not move: the warning says that
    /// the admin API is still open to `yoink-ingress`.
    #[test]
    fn deploy_event_format_proxy_admin_still_exposed() {
        let line = format_deploy_event(
            None,
            &DeployEvent::ProxyAdminUpgradePending {
                hosts: vec!["h1".into(), "h2".into()],
                exposed: vec!["h2".into()],
                kept: Vec::new(),
                unknown: Vec::new(),
            },
        );
        assert!(
            line.contains(
                "On h2, the admin API is still on 0.0.0.0:2019, and each container on \
                 yoink-ingress can reach it."
            ),
            "got: {line}"
        );
        assert!(!line.contains("Caddy 2.6.0"), "got: {line}");
    }

    /// yoink could not ask the relay: the warning does not claim either
    /// state.
    #[test]
    fn deploy_event_format_proxy_admin_unknown() {
        let line = format_deploy_event(
            None,
            &DeployEvent::ProxyAdminUpgradePending {
                hosts: vec!["h1".into()],
                exposed: Vec::new(),
                kept: Vec::new(),
                unknown: vec!["h1".into()],
            },
        );
        assert!(
            line.contains(
                "On h1, yoink could not check whether the admin API moved to the socket."
            ),
            "got: {line}"
        );
        assert!(!line.contains("0.0.0.0"), "got: {line}");
    }

    /// An old proxy on Caddy 2.6.0 or earlier: the warning says that
    /// yoink keeps the admin API on port 2019, and how to end that.
    #[test]
    fn deploy_event_format_proxy_admin_kept_on_the_port() {
        let line = format_deploy_event(
            None,
            &DeployEvent::ProxyAdminUpgradePending {
                hosts: vec!["h1".into(), "h2".into()],
                exposed: vec!["h2".into()],
                kept: vec!["h2".into()],
                unknown: Vec::new(),
            },
        );
        assert!(
            line.contains(
                "On h2, the proxy runs Caddy 2.6.0 or earlier. This Caddy cannot bind the \
                 admin socket again after a restart, so yoink keeps the admin API on port \
                 2019 until `yoink up --service yoink-proxy` recreates the proxy."
            ),
            "got: {line}"
        );
    }

    /// A scoped run that cannot create the relay tells the operator
    /// which run creates it.
    #[test]
    fn deploy_event_format_admin_relay_skipped() {
        let line = format_deploy_event(
            None,
            &DeployEvent::AdminRelaySkipped {
                host: "h1".into(),
                image: "caddy:2".into(),
            },
        );
        assert!(line.starts_with("[h1] warning: "), "got: {line}");
        assert!(line.contains("proxy image caddy:2"), "got: {line}");
        assert!(
            line.contains("`yoink up --service yoink-proxy`"),
            "got: {line}"
        );
    }

    /// A failed move of the old admin API tells the operator that the
    /// deploy continues.
    #[test]
    fn deploy_event_format_proxy_admin_move_failed() {
        let line = format_deploy_event(
            Some("yoink-proxy"),
            &DeployEvent::ProxyAdminMoveFailed {
                host: "h1".into(),
                error: "status 400".into(),
            },
        );
        assert!(
            line.starts_with("[yoink-proxy] [h1] warning: could not move the admin API"),
            "got: {line}"
        );
        assert!(line.contains("status 400"), "got: {line}");
        assert!(line.contains("The deploy continues."), "got: {line}");
    }

    #[test]
    fn deploy_event_format_network_created_vs_exists() {
        let created = format_deploy_event(
            None,
            &DeployEvent::NetworkReady {
                host: "h".into(),
                network: "yoink".into(),
                created: true,
            },
        );
        assert!(created.contains("(created)"));
        let existed = format_deploy_event(
            None,
            &DeployEvent::NetworkReady {
                host: "h".into(),
                network: "yoink".into(),
                created: false,
            },
        );
        assert!(existed.contains("(exists)"));
    }

    #[test]
    fn deploy_event_format_healthcheck_healthy() {
        assert_eq!(
            format_deploy_event(
                None,
                &DeployEvent::HealthcheckHealthy {
                    host: "h".into(),
                    container: "c".into(),
                    attempts: 3,
                    probe: crate::deploy::healthcheck::ProbeKind::Command,
                }
            ),
            "[h] c healthy (command probe, 3 attempt(s))"
        );
    }

    #[test]
    fn summary_lists_each_service_and_host() {
        let reports = vec![crate::deploy::ServiceDeployReport {
            service: "app-a".into(),
            tag: "a1b2c3d".into(),
            hosts: vec![crate::deploy::HostDeployResult {
                host: "host-a".into(),
                container: "app-a-a1b2c3d".into(),
                healthcheck_attempts: 2,
                stopped_old: vec!["app-a-9f8e7d6".into()],
            }],
        }];
        let out = format_deploy_summary(&reports);
        assert!(out.contains("✓ reconciled 1 service(s)"));
        assert!(out.contains("app-a:a1b2c3d"));
        assert!(out.contains("host-a: app-a-a1b2c3d"));
        assert!(out.contains("healthy after 2 attempt(s)"));
        assert!(out.contains("stopped 1 old"));
    }
}
