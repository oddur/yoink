//! Prune yoink-managed containers that the current config no longer
//! describes — renamed services, removed services, or stale exited
//! containers from a previous deploy. Run as `yoink prune` (or
//! `yoink prune --dry-run` to see what would go).
//!
//! Prune keeps the newest stopped generations of each service on each
//! host as rollback targets (`deploy.keep_generations`, or `yoink prune
//! --keep`). A kept generation keeps all of its replicas. The
//! generations are the ones `yoink rollback` can redeploy, one for each
//! tag other than the running tag, see
//! [`crate::features::rollback::retained_generations`].
//!
//! A prune that removes containers holds the deploy lock on every host,
//! as `yoink up` does. A stop-first deploy stops the old container
//! before the new one is healthy, and starts it again when the deploy
//! fails. Without the lock, a prune could remove that stopped container
//! in this window.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use thiserror::Error;

use crate::config::Config;
use crate::deploy::lock::{self, LockError};
use crate::docker_ops::{ContainerInfo, DockerError, DockerOps};
use crate::features::rollback::{Generation, retained_generations, stopped_current_generation};

#[derive(Debug, Error)]
pub enum PruneError {
    #[error("docker error on {host}: {error}")]
    Docker { host: String, error: DockerError },
    #[error(
        "could not get the deploy lock on {host}: {error}. A `yoink up` can be in \
         progress. Run `yoink prune` again when it is complete."
    )]
    Lock { host: String, error: LockError },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PruneReason {
    /// `yoink.service` label refers to a service no longer in config
    /// (renamed or deleted).
    ServiceNotInConfig,
    /// Container exited or dead, of a service in the config. Old
    /// containers from a previous reconcile that are not in a kept
    /// generation.
    StaleExited,
    /// Container that never started (`created`), of a service in the
    /// config: the replica of a run that died between create and start.
    StaleCreated,
}

impl PruneReason {
    /// The reason text of the `yoink prune` output and the TUI.
    #[must_use]
    pub fn label(&self) -> &'static str {
        match self {
            Self::ServiceNotInConfig => "service not in config",
            Self::StaleExited => "stale exited",
            Self::StaleCreated => "stale created",
        }
    }

    /// The reason for a stopped container of a known service (or a
    /// probe). `None` for a container in use.
    fn stale(state: &str) -> Option<Self> {
        match state {
            "exited" | "dead" => Some(Self::StaleExited),
            "created" => Some(Self::StaleCreated),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct PruneCandidate {
    pub host: String,
    pub container: String,
    pub service: Option<String>,
    pub reason: PruneReason,
}

/// A stopped generation that prune keeps as a rollback target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeptGeneration {
    pub host: String,
    pub service: String,
    pub tag: String,
    /// The containers of the generation, newest first.
    pub containers: Vec<String>,
    /// True for the current generation when none of its containers
    /// runs (a manual stop, or a crash with restart policy `no`). It is
    /// not a rollback target.
    pub current: bool,
}

impl KeptGeneration {
    /// The output line of `yoink prune` and the TUI, for example
    /// `[h1] kept api v3 (api-a, api-b, rollback target)`.
    #[must_use]
    pub fn line(&self, dry_run: bool) -> String {
        let verb = if dry_run { "would keep" } else { "kept" };
        let why = if self.current {
            "current generation, stopped"
        } else {
            "rollback target"
        };
        format!(
            "[{}] {verb} {} {} ({}, {why})",
            self.host,
            self.service,
            self.tag,
            self.containers.join(", ")
        )
    }
}

#[derive(Debug, Default)]
pub struct PruneReport {
    pub removed: Vec<PruneCandidate>,
    pub planned: Vec<PruneCandidate>,
    /// The generations that prune kept (or, on a dry run, keeps), in
    /// host order, then service order, newest first.
    pub kept: Vec<KeptGeneration>,
}

/// The number of generations to keep: the `--keep` value when given,
/// else `deploy.keep_generations`.
#[must_use]
pub fn keep_generations(config: &Config, keep: Option<u8>) -> u8 {
    keep.unwrap_or(config.deploy.keep_generations)
}

/// Compute candidates and (unless `dry_run`) actually remove them.
/// Always reports what was found so the caller can print it either way.
/// `keep_generations` is the number of stopped generations to keep for
/// each service on each host. 0 removes all stopped containers.
///
/// Without `dry_run`, the prune first gets the deploy lock on every
/// host of the fleet, and releases the locks when it ends, also on an
/// error. When a lock is held, the prune removes nothing.
pub async fn run(
    ops: &Arc<dyn DockerOps>,
    config: &Config,
    dry_run: bool,
    keep_generations: u8,
) -> Result<PruneReport, PruneError> {
    if dry_run {
        return scan(&**ops, config, true, keep_generations).await;
    }
    let locks = lock::acquire_all(ops, config.fleet(), |host, e| {
        tracing::warn!(host = %host.address, error = %e, "could not get the deploy lock");
    })
    .await
    .map_err(|(host, source)| PruneError::Lock {
        host: host.address,
        error: source,
    })?;
    let result = scan(&**ops, config, false, keep_generations).await;
    for lock in locks {
        lock.release(&**ops).await;
    }
    result
}

/// Find the candidates on each host and, unless `dry_run`, remove them.
async fn scan(
    ops: &dyn DockerOps,
    config: &Config,
    dry_run: bool,
    keep_generations: u8,
) -> Result<PruneReport, PruneError> {
    let known_services: BTreeSet<String> = config.service_names().map(str::to_string).collect();
    let proxy_enabled = config.proxy_enabled();

    let mut report = PruneReport::default();
    for host in config.fleet() {
        let containers = ops
            .list_containers_by_label(&host, "yoink.managed=true")
            .await
            .map_err(|source| PruneError::Docker {
                host: host.address.clone(),
                error: source,
            })?;
        // Only a service that runs on this host keeps its generations
        // here. After a move to other hosts, its stopped containers on
        // this host are stale.
        let services_here: BTreeSet<String> = known_services
            .iter()
            .filter(|name| {
                config
                    .service(name)
                    .is_some_and(|svc| config.runs_on(svc, &host.address))
            })
            .cloned()
            .collect();
        let kept = kept_generations(&host.address, &containers, &services_here, keep_generations);
        let kept_names: BTreeSet<&str> = kept
            .iter()
            .flat_map(|g| g.containers.iter().map(String::as_str))
            .collect();
        for c in &containers {
            let Some(reason) = classify(c, &known_services, proxy_enabled) else {
                continue;
            };
            if reason == PruneReason::StaleExited && kept_names.contains(c.name.as_str()) {
                continue;
            }
            let candidate = PruneCandidate {
                host: host.address.clone(),
                container: c.name.clone(),
                service: c.yoink_service.clone(),
                reason,
            };
            if dry_run {
                report.planned.push(candidate);
            } else {
                if let Err(e) = ops.force_remove_container(&host, &c.name).await {
                    return Err(PruneError::Docker {
                        host: host.address.clone(),
                        error: e,
                    });
                }
                report.removed.push(candidate);
            }
        }
        report.kept.extend(kept);
    }
    Ok(report)
}

/// The newest `keep` rollback generations of each service of `here` in
/// one host's containers. A `created` container, a probe, and the
/// leftover of a failed deploy are never in a generation. When no
/// container of a service runs, its stopped current generation is kept
/// too, so that the prune does not remove the version that served
/// last.
fn kept_generations(
    host: &str,
    containers: &[ContainerInfo],
    here: &BTreeSet<String>,
    keep: u8,
) -> Vec<KeptGeneration> {
    if keep == 0 {
        return Vec::new();
    }
    let mut by_service: BTreeMap<&str, Vec<ContainerInfo>> = BTreeMap::new();
    for c in containers {
        if let Some(svc) = c.yoink_service.as_deref().filter(|s| here.contains(*s)) {
            by_service.entry(svc).or_default().push(c.clone());
        }
    }
    let kept_generation = |service: &str, g: Generation<'_>, current: bool| KeptGeneration {
        host: host.to_string(),
        service: service.to_string(),
        tag: g.tag,
        containers: g.containers.iter().map(|c| c.name.clone()).collect(),
        current,
    };
    let mut kept = Vec::new();
    for (service, group) in by_service {
        if let Some(g) = stopped_current_generation(&group) {
            kept.push(kept_generation(service, g, true));
        }
        kept.extend(
            retained_generations(&group)
                .into_iter()
                .take(usize::from(keep))
                .map(|g| kept_generation(service, g, false)),
        );
    }
    kept
}

fn classify(c: &ContainerInfo, known: &BTreeSet<String>, proxy: bool) -> Option<PruneReason> {
    // The admin relay belongs to the proxy: it goes when the proxy is
    // off. `yoink up` recreates a relay that does not run.
    if crate::proxy::relay::is_relay(c) {
        return (!proxy).then_some(PruneReason::ServiceNotInConfig);
    }
    // A probe that leaked (Ctrl-C, a failed remove). A running probe
    // belongs to a deploy that removes it when the probe ends. A
    // `created` probe is a leftover, for the same reason as a `created`
    // container of a service below.
    if crate::docker_ops::is_probe(c) {
        return PruneReason::stale(c.state.as_str());
    }
    let svc = c.yoink_service.as_deref();
    match svc {
        Some(name) if !known.contains(name) => Some(PruneReason::ServiceNotInConfig),
        // A container of a declared service: the state decides. An
        // `exited` or `dead` one is stale. A `created` one is stale
        // too: a run that died between create and start left it. A
        // prune that removes containers holds the deploy lock on the
        // host, so no deploy that could start it is in flight. A
        // running, paused, or restarting one is in use: keep.
        Some(_) => PruneReason::stale(c.state.as_str()),
        // Container with no `yoink.service` label but managed=true:
        // shouldn't happen (every yoink-created container gets the
        // label) — leave it alone rather than blow it away on a
        // partial-state machine.
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::docker_ops::FakeDockerOps;
    use std::collections::BTreeMap;

    fn cfg(services: &[&str]) -> Config {
        use std::fmt::Write as _;
        let mut services_yaml = String::new();
        for n in services {
            writeln!(
                services_yaml,
                "  - name: {n}\n    image: img\n    tag: v1\n    run: {{}}"
            )
            .unwrap();
        }
        Config::parse_str(&format!(
            "hosts:\n  - {{ address: h1, user: root }}\nservices:\n{services_yaml}"
        ))
        .unwrap()
    }

    fn container(name: &str, service: &str, running: bool) -> ContainerInfo {
        ContainerInfo {
            host: "h1".into(),
            name: name.into(),
            image: String::new(),
            state: if running { "running" } else { "exited" }.into(),
            status_text: String::new(),
            created_unix: None,
            yoink_service: Some(service.into()),
            yoink_version: Some("v1".into()),
            yoink_spec_hash: None,
            yoink_deployed_by: None,
            yoink_deployed_at: None,
            networks: Vec::new(),
            other_labels: BTreeMap::new(),
        }
    }

    #[tokio::test]
    async fn prune_lists_renamed_services_and_stale_exited() {
        let ops = FakeDockerOps::new();
        ops.push_list_containers(Ok(vec![
            container("api-aaa", "api", true),
            container("api-bbb", "api", false), // stale exited
            container("yoink-old-ccc", "yoink-old", true), // renamed away
            container("web-ddd", "web", true),
        ]));
        let report = scan(&ops, &cfg(&["api", "web"]), true, 1).await.unwrap();
        assert_eq!(report.removed.len(), 0);
        let names: Vec<&str> = report
            .planned
            .iter()
            .map(|p| p.container.as_str())
            .collect();
        assert!(names.contains(&"api-bbb"));
        assert!(names.contains(&"yoink-old-ccc"));
        assert!(!names.contains(&"api-aaa"));
        assert!(!names.contains(&"web-ddd"));
    }

    #[tokio::test]
    async fn prune_removes_created_but_keeps_paused_and_restarting_containers() {
        let ops = FakeDockerOps::new();
        let with_state = |name: &str, state: &str| ContainerInfo {
            state: state.into(),
            ..container(name, "api", false)
        };
        ops.push_list_containers(Ok(vec![
            with_state("api-paused", "paused"),
            with_state("api-restarting", "restarting"),
            with_state("api-created", "created"),
            with_state("api-dead", "dead"),
            with_state("api-exited", "exited"),
        ]));
        let report = scan(&ops, &cfg(&["api"]), true, 1).await.unwrap();
        let names: Vec<&str> = report
            .planned
            .iter()
            .map(|p| p.container.as_str())
            .collect();
        // `api-created`: a run killed between create and start left it.
        // Prune holds the deploy lock, so no deploy is about to start it.
        assert_eq!(names, ["api-created", "api-dead", "api-exited"]);
        // The output said "stale exited" for a `created` container,
        // which never ran.
        let labels: Vec<&str> = report.planned.iter().map(|p| p.reason.label()).collect();
        assert_eq!(labels, ["stale created", "stale exited", "stale exited"]);
    }

    /// The admin relay has no `yoink.service`. It stays while the proxy
    /// is on, and goes with the proxy.
    #[tokio::test]
    async fn prune_keeps_the_admin_relay_only_while_the_proxy_is_on() {
        use crate::proxy::relay::RELAY_NAME;
        let relay = ContainerInfo {
            yoink_service: None,
            ..container(RELAY_NAME, "", true)
        };
        let routed = Config::parse_str(
            "hosts:\n  - { address: h1, user: root }\nservices:\n  - name: api\n    \
             image: img\n    tag: v1\n    domain: api.example.com\n    run: { port: 8080 }\n",
        )
        .unwrap();
        let ops = FakeDockerOps::new();
        ops.push_list_containers(Ok(vec![relay.clone()]));
        assert!(
            scan(&ops, &routed, true, 1)
                .await
                .unwrap()
                .planned
                .is_empty()
        );

        ops.push_list_containers(Ok(vec![relay]));
        let report = scan(&ops, &cfg(&["api"]), true, 1).await.unwrap();
        assert_eq!(report.planned.len(), 1);
        assert_eq!(report.planned[0].container, RELAY_NAME);
        assert_eq!(report.planned[0].reason, PruneReason::ServiceNotInConfig);
    }

    /// A leaked probe has no `yoink.service`. A stopped or `created`
    /// one goes, a running one stays.
    #[tokio::test]
    async fn prune_removes_only_a_stopped_probe() {
        let probe = |name: &str, running: bool| ContainerInfo {
            yoink_service: None,
            ..container(name, "", running)
        };
        let created = ContainerInfo {
            state: "created".into(),
            ..probe("yoink-probe-api-3", false)
        };
        let ops = FakeDockerOps::new();
        ops.push_list_containers(Ok(vec![
            probe("yoink-probe-api-1", false),
            probe("yoink-tcp-probe-api-2", true),
            created,
        ]));
        let report = scan(&ops, &cfg(&["api"]), true, 1).await.unwrap();
        let names: Vec<&str> = report
            .planned
            .iter()
            .map(|p| p.container.as_str())
            .collect();
        assert_eq!(names, ["yoink-probe-api-1", "yoink-probe-api-3"]);
        let reasons: Vec<&PruneReason> = report.planned.iter().map(|p| &p.reason).collect();
        assert_eq!(
            reasons,
            [&PruneReason::StaleExited, &PruneReason::StaleCreated]
        );
    }

    fn generation(name: &str, state: &str, hash: &str, created: i64) -> ContainerInfo {
        ContainerInfo {
            state: state.into(),
            created_unix: Some(created),
            yoink_version: Some(format!("tag-{hash}")),
            yoink_spec_hash: Some(hash.into()),
            ..container(name, "api", false)
        }
    }

    /// Five generations of `api` with two replicas each on one host: g5
    /// runs, g4 to g1 are stopped. A failed g6 deploy left a stopped
    /// container newer than g5, a killed run left a `created` one, and a
    /// probe leaked.
    fn five_generations() -> Vec<ContainerInfo> {
        let mut out = Vec::new();
        for (i, hash) in ["g1", "g2", "g3", "g4"].into_iter().enumerate() {
            let t = 100 * (i64::try_from(i).unwrap() + 1);
            out.push(generation(&format!("api-{hash}-0"), "exited", hash, t));
            out.push(generation(&format!("api-{hash}-1"), "exited", hash, t + 1));
        }
        out.push(generation("api-g5-0", "running", "g5", 500));
        out.push(generation("api-g5-1", "running", "g5", 501));
        out.push(generation("api-g6-0", "exited", "g6", 600));
        out.push(generation("api-g7-0", "created", "g7", 700));
        out.push(ContainerInfo {
            yoink_service: None,
            ..container("yoink-probe-api-1", "", false)
        });
        out
    }

    fn planned(report: &PruneReport) -> Vec<&str> {
        report
            .planned
            .iter()
            .map(|p| p.container.as_str())
            .collect()
    }

    /// `keep = 2` keeps both replicas of g4 and g3, the two newest
    /// stopped generations. The older generations, the failed deploy,
    /// the `created` container and the probe go.
    #[tokio::test]
    async fn prune_keeps_the_newest_generations_with_all_replicas() {
        let ops = FakeDockerOps::new();
        ops.push_list_containers(Ok(five_generations()));
        let report = scan(&ops, &cfg(&["api"]), true, 2).await.unwrap();
        assert_eq!(
            planned(&report),
            [
                "api-g1-0",
                "api-g1-1",
                "api-g2-0",
                "api-g2-1",
                "api-g6-0",
                "api-g7-0",
                "yoink-probe-api-1"
            ]
        );
        let kept: Vec<(&str, Vec<&str>)> = report
            .kept
            .iter()
            .map(|g| {
                (
                    g.tag.as_str(),
                    g.containers.iter().map(String::as_str).collect(),
                )
            })
            .collect();
        assert_eq!(
            kept,
            [
                ("tag-g4", vec!["api-g4-1", "api-g4-0"]),
                ("tag-g3", vec!["api-g3-1", "api-g3-0"]),
            ]
        );
    }

    /// The default (1) keeps the one-step rollback target, g4.
    #[tokio::test]
    async fn prune_default_keeps_the_rollback_target() {
        let config = cfg(&["api"]);
        assert_eq!(keep_generations(&config, None), 1);
        let ops = FakeDockerOps::new();
        ops.push_list_containers(Ok(five_generations()));
        let report = scan(&ops, &config, true, keep_generations(&config, None))
            .await
            .unwrap();
        let names = planned(&report);
        assert!(!names.contains(&"api-g4-0") && !names.contains(&"api-g4-1"));
        assert!(names.contains(&"api-g3-0") && names.contains(&"api-g3-1"));
        assert_eq!(report.kept.len(), 1);
    }

    /// Regression: after a config-only redeploy of g2 (same tag, new
    /// `spec_hash`), prune kept the stopped g2 generation and removed
    /// g1, the last real rollback target. `keep` counts tags: g1 stays,
    /// the stopped same-tag generation goes.
    #[tokio::test]
    async fn prune_after_a_config_only_redeploy_keeps_the_previous_tag() {
        let same_tag = |name: &str, state: &str, hash: &str, created: i64| ContainerInfo {
            yoink_version: Some("tag-g2".into()),
            ..generation(name, state, hash, created)
        };
        let ops = FakeDockerOps::new();
        ops.push_list_containers(Ok(vec![
            generation("api-g1-0", "exited", "g1", 100),
            generation("api-g1-1", "exited", "g1", 101),
            same_tag("api-g2-0", "exited", "g2", 200),
            same_tag("api-g2-1", "exited", "g2", 201),
            same_tag("api-g2b-0", "running", "g2b", 300),
            same_tag("api-g2b-1", "running", "g2b", 301),
        ]));
        let report = scan(&ops, &cfg(&["api"]), true, 1).await.unwrap();
        assert_eq!(planned(&report), ["api-g2-0", "api-g2-1"]);
        let kept: Vec<(&str, Vec<&str>)> = report
            .kept
            .iter()
            .map(|g| {
                (
                    g.tag.as_str(),
                    g.containers.iter().map(String::as_str).collect(),
                )
            })
            .collect();
        assert_eq!(kept, [("tag-g1", vec!["api-g1-1", "api-g1-0"])]);
    }

    /// Regression: with no container of `api` running (g3 stopped by
    /// hand), prune kept g3 as the newest target and removed g2, the
    /// real previous generation. Now g3 stays as the stopped current
    /// generation and g2 stays as the rollback target.
    #[tokio::test]
    async fn prune_with_nothing_running_keeps_the_current_and_the_previous() {
        let ops = FakeDockerOps::new();
        ops.push_list_containers(Ok(vec![
            generation("api-g1-0", "exited", "g1", 100),
            generation("api-g2-0", "exited", "g2", 200),
            generation("api-g3-0", "exited", "g3", 300),
            generation("api-g3-1", "exited", "g3", 301),
        ]));
        let report = scan(&ops, &cfg(&["api"]), true, 1).await.unwrap();
        assert_eq!(planned(&report), ["api-g1-0"]);
        let kept: Vec<(&str, bool, Vec<&str>)> = report
            .kept
            .iter()
            .map(|g| {
                (
                    g.tag.as_str(),
                    g.current,
                    g.containers.iter().map(String::as_str).collect(),
                )
            })
            .collect();
        assert_eq!(
            kept,
            [
                ("tag-g3", true, vec!["api-g3-1", "api-g3-0"]),
                ("tag-g2", false, vec!["api-g2-0"]),
            ]
        );
    }

    /// `keep_generations: 0` is the old prune: every stopped container
    /// of a declared service goes.
    #[tokio::test]
    async fn prune_keep_zero_removes_every_stopped_generation() {
        let ops = FakeDockerOps::new();
        ops.push_list_containers(Ok(five_generations()));
        let report = scan(&ops, &cfg(&["api"]), true, 0).await.unwrap();
        assert_eq!(report.planned.len(), 11);
        assert!(report.kept.is_empty());
        assert!(!planned(&report).iter().any(|n| n.starts_with("api-g5")));
    }

    /// `--keep` wins over `deploy.keep_generations`.
    #[test]
    fn keep_flag_overrides_config() {
        let config = Config::parse_str(
            "deploy:\n  keep_generations: 5\nhosts:\n  - { address: h1, user: root }\n\
             services:\n  - name: api\n    image: img\n    tag: v1\n    run: {}\n",
        )
        .unwrap();
        assert_eq!(keep_generations(&config, None), 5);
        assert_eq!(keep_generations(&config, Some(0)), 0);
        assert_eq!(keep_generations(&config, Some(3)), 3);
    }

    /// Retention is per host: each host keeps its own newest
    /// generations.
    #[tokio::test]
    async fn prune_keeps_generations_per_host() {
        let two_hosts = Config::parse_str(
            "hosts:\n  - { address: h1, user: root }\n  - { address: h2, user: root }\n\
             services:\n  - name: api\n    image: img\n    tag: v1\n    run: {}\n",
        )
        .unwrap();
        let ops = FakeDockerOps::new();
        ops.push_list_containers(Ok(five_generations()));
        ops.push_list_containers(Ok(vec![
            generation("api-g1-0", "exited", "g1", 100),
            generation("api-g2-0", "running", "g2", 200),
        ]));
        let report = scan(&ops, &two_hosts, true, 1).await.unwrap();
        let kept: Vec<(&str, &str)> = report
            .kept
            .iter()
            .map(|g| (g.host.as_str(), g.tag.as_str()))
            .collect();
        assert_eq!(kept, [("h1", "tag-g4"), ("h2", "tag-g1")]);
        assert!(!report.planned.iter().any(|p| p.host == "h2"));
    }

    /// Regression: `api` moved from h1 to h2, but prune kept its newest
    /// stopped generation on h1 as a rollback target. `yoink up` does
    /// not deploy to h1, so all its stopped containers there go.
    #[tokio::test]
    async fn prune_keeps_no_generation_on_a_host_the_service_left() {
        let moved = Config::parse_str(
            "hosts:\n  - { address: h1, user: root }\n  - { address: h2, user: root }\n\
             services:\n  - name: api\n    image: img\n    tag: v1\n    hosts: [h2]\n    \
             run: {}\n",
        )
        .unwrap();
        let ops = FakeDockerOps::new();
        ops.push_list_containers(Ok(vec![
            generation("api-g1-0", "exited", "g1", 100),
            generation("api-g2-0", "exited", "g2", 200),
        ]));
        ops.push_list_containers(Ok(vec![
            generation("api-g1-0", "exited", "g1", 300),
            generation("api-g3-0", "running", "g3", 400),
        ]));
        let report = scan(&ops, &moved, true, 1).await.unwrap();
        let planned: Vec<(&str, &str)> = report
            .planned
            .iter()
            .map(|p| (p.host.as_str(), p.container.as_str()))
            .collect();
        assert_eq!(planned, [("h1", "api-g1-0"), ("h1", "api-g2-0")]);
        let kept: Vec<(&str, &str)> = report
            .kept
            .iter()
            .map(|g| (g.host.as_str(), g.tag.as_str()))
            .collect();
        assert_eq!(kept, [("h2", "tag-g1")]);
    }

    fn lock_free(ops: &FakeDockerOps) {
        ops.mark_image_present("alpine", "3.20");
        ops.push_create_container(Ok("lock-id".into()));
        ops.push_start_container(Ok(()));
    }

    #[tokio::test]
    async fn prune_actually_removes_when_not_dry_run() {
        use crate::docker_ops::RecordedCall;
        let ops = Arc::new(FakeDockerOps::new());
        lock_free(&ops);
        ops.push_list_containers(Ok(vec![
            container("api-aaa", "api", true),
            container("yoink-old-ccc", "yoink-old", true),
        ]));
        ops.push_force_remove(Ok(()));
        ops.push_force_remove(Ok(()));
        let dyn_ops: Arc<dyn DockerOps> = ops.clone();
        let report = run(&dyn_ops, &cfg(&["api"]), false, 1).await.unwrap();
        assert_eq!(report.removed.len(), 1);
        assert_eq!(report.removed[0].container, "yoink-old-ccc");
        assert!(report.planned.is_empty());
        // Lock, list, remove, release the lock by id.
        let calls = ops.calls();
        let h1 = cfg(&["api"]).fleet().remove(0);
        assert_eq!(
            calls.first(),
            Some(&RecordedCall::CreateContainer(
                h1.clone(),
                lock::LOCK_NAME.into()
            ))
        );
        assert_eq!(
            calls.last(),
            Some(&RecordedCall::ForceRemoveContainer(h1, "lock-id".into()))
        );
    }

    /// Regression: prune took no lock. During the healthcheck of a
    /// stop-first deploy, it removed the stopped old container, so the
    /// deploy could not start it again. With a deploy in progress, the
    /// prune now removes nothing.
    #[tokio::test]
    async fn prune_removes_nothing_while_a_deploy_holds_the_lock() {
        use crate::docker_ops::RecordedCall;
        let ops = Arc::new(FakeDockerOps::new());
        ops.mark_image_present("alpine", "3.20");
        ops.push_create_container(Err(DockerError::Bollard {
            host: "h1".into(),
            error: bollard::errors::Error::DockerResponseServerError {
                status_code: 409,
                message: "name in use".into(),
            },
        }));
        let sentinel = ContainerInfo {
            yoink_service: None,
            ..container(lock::LOCK_NAME, "", true)
        };
        ops.push_list_containers(Ok(vec![sentinel]));
        let dyn_ops: Arc<dyn DockerOps> = ops.clone();
        let err = run(&dyn_ops, &cfg(&["api"]), false, 1).await.unwrap_err();
        assert!(
            matches!(err, PruneError::Lock { ref host, .. } if host == "h1"),
            "got: {err}"
        );
        assert!(err.to_string().contains("`yoink up`"), "got: {err}");
        assert!(
            !ops.calls().iter().any(|c| matches!(
                c,
                RecordedCall::ListContainersByLabel(..) | RecordedCall::ForceRemoveContainer(..)
            )),
            "got: {:?}",
            ops.calls()
        );
    }

    /// A dry run takes no lock: it removes nothing.
    #[tokio::test]
    async fn prune_dry_run_takes_no_lock() {
        let ops = Arc::new(FakeDockerOps::new());
        ops.push_list_containers(Ok(Vec::new()));
        let dyn_ops: Arc<dyn DockerOps> = ops.clone();
        run(&dyn_ops, &cfg(&["api"]), true, 1).await.unwrap();
        assert_eq!(
            ops.calls(),
            [crate::docker_ops::RecordedCall::ListContainersByLabel(
                cfg(&["api"]).fleet().remove(0),
                "yoink.managed=true".into()
            )]
        );
    }
}
