//! Rollback targets. A generation is the set of containers of one
//! service on one host that share a `yoink.spec_hash`. The stopped
//! generations that served before the current one are the targets of
//! `yoink rollback`, and `yoink prune` keeps the newest of them (see
//! `deploy.keep_generations`).

use std::collections::{BTreeMap, BTreeSet};

use thiserror::Error;

use crate::base::host::Host;
use crate::config::Config;
use crate::docker_ops::{ContainerInfo, ContainerState, DockerError, DockerOps};

#[derive(Debug, Error)]
pub enum RollbackError {
    #[error("list yoink containers on {host}: {error}")]
    Docker { host: String, error: DockerError },
    #[error("{}", not_retained_message(service, tag, retained))]
    TagNotRetained {
        service: String,
        tag: String,
        /// The retained tags of each scanned host, newest first.
        retained: Vec<(String, Vec<String>)>,
    },
    #[error("{}", partial_message(service, tag, hosts))]
    NotOnAllHosts {
        service: String,
        tag: String,
        /// The hosts of the service where `tag` is not the rollback
        /// target, in host order.
        hosts: Vec<(String, Source)>,
    },
}

fn partial_message(service: &str, tag: &str, hosts: &[(String, Source)]) -> String {
    use std::fmt::Write as _;
    let mut out = format!(
        "yoink did not roll back {service}. `yoink up` deploys one tag to all \
         hosts of a service, and on these hosts {tag} is not the rollback target:"
    );
    for (host, source) in hosts {
        let _ = write!(out, "\n  [{host}] {}", source.describe());
    }
    let _ = write!(
        out,
        "\nTo deploy {tag} to all hosts of {service}, add `--all-hosts`. \
         A host without the image pulls it."
    );
    out
}

fn not_retained_message(service: &str, tag: &str, retained: &[(String, Vec<String>)]) -> String {
    use std::fmt::Write as _;
    let mut out = format!(
        "no stopped generation of {service} with tag {tag:?} is on the hosts. \
         The rollback targets, newest first:"
    );
    for (host, tags) in retained {
        let list = if tags.is_empty() {
            "(none)".to_string()
        } else {
            tags.join(", ")
        };
        let _ = write!(out, "\n  [{host}] {list}");
    }
    let _ = write!(
        out,
        "\nTo deploy a tag that the registry or a host has, run \
         `yoink up -s {service} --tag {service}={tag}`."
    );
    out
}

/// What `yoink rollback` redeploys. `--to` picks a tag, else the
/// previous generation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target<'a> {
    Previous,
    Tag(&'a str),
}

/// One host's rollback target for one service.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostTarget {
    pub host: String,
    pub tag: String,
    /// The newest container of the target generation.
    pub container: String,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct RollbackPlan {
    /// Service name to the targets on each host, in host order.
    pub services: BTreeMap<String, Vec<HostTarget>>,
    /// `(host, service)` pairs with containers but no target.
    pub skipped: Vec<(String, String)>,
}

/// Find the rollback target of each service (or only `service`) on
/// each of `hosts`. With [`Target::Tag`], the target on a host is the
/// newest retained generation with that tag. When no host has one, the
/// error lists the retained tags of each host.
///
/// Only a declared service on a host of its [`Config::fleet_for`] has
/// a target. The containers of a service on a host that it moved away
/// from are not rollback targets: `yoink up` does not deploy there.
pub async fn plan(
    ops: &dyn DockerOps,
    config: &Config,
    hosts: &[Host],
    service: Option<&str>,
    target: Target<'_>,
) -> Result<RollbackPlan, RollbackError> {
    let mut plan = RollbackPlan::default();
    let mut retained: Vec<(String, Vec<String>)> = Vec::new();
    for host in hosts {
        // The label filter returns running and stopped containers.
        let all = ops
            .list_containers_by_label(host, "yoink.managed=true")
            .await
            .map_err(|error| RollbackError::Docker {
                host: host.address.clone(),
                error,
            })?;
        let mut by_service: BTreeMap<String, Vec<ContainerInfo>> = BTreeMap::new();
        for c in all {
            let Some(name) = c.yoink_service.clone() else {
                continue;
            };
            if service.is_some_and(|f| name != f)
                || !config
                    .service(&name)
                    .is_some_and(|svc| config.runs_on(svc, &host.address))
            {
                continue;
            }
            by_service.entry(name).or_default().push(c);
        }
        // With `--service`, list only the hosts of the service.
        let listed = service.is_none_or(|name| {
            config
                .service(name)
                .is_some_and(|svc| config.runs_on(svc, &host.address))
        });
        let mut host_tags: Vec<String> = Vec::new();
        for (name, containers) in by_service {
            let generations = retained_generations(&containers);
            for g in &generations {
                if !host_tags.contains(&g.tag) {
                    host_tags.push(g.tag.clone());
                }
            }
            let picked = match target {
                Target::Previous => generations.first(),
                Target::Tag(tag) => generations.iter().find(|g| g.tag == tag),
            };
            match picked {
                Some(g) => plan.services.entry(name).or_default().push(HostTarget {
                    host: host.address.clone(),
                    tag: g.tag.clone(),
                    container: g.containers[0].name.clone(),
                }),
                None => plan.skipped.push((host.address.clone(), name)),
            }
        }
        if listed {
            retained.push((host.address.clone(), host_tags));
        }
    }
    if let (Target::Tag(tag), Some(service)) = (target, service)
        && plan.services.is_empty()
    {
        return Err(RollbackError::TagNotRetained {
            service: service.to_string(),
            tag: tag.to_string(),
            retained,
        });
    }
    Ok(plan)
}

/// Why a host of the service gets the rollback tag.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    /// The host has a stopped generation with the tag. The newest
    /// container of the generation.
    Container(String),
    /// With `--to`: the host has no stopped generation with the tag.
    /// Without `--to`: the host has no previous generation.
    NoTarget { to: bool },
    /// The previous generation of the host has a different tag.
    OtherTag(String),
    /// `--host` excludes the host, so yoink did not look at it.
    Excluded,
}

impl Source {
    /// The text of the rollback output and errors for a host that does
    /// not have a [`Source::Container`].
    #[must_use]
    pub fn describe(&self) -> String {
        match self {
            Self::Container(name) => format!("from {name}"),
            Self::NoTarget { to: true } => "no stopped generation with this tag".into(),
            Self::NoTarget { to: false } => "no previous generation".into(),
            Self::OtherTag(tag) => format!("the previous generation has tag {tag}"),
            Self::Excluded => "not examined (--host)".into(),
        }
    }
}

/// One `yoink up` of a rollback: one tag for all hosts of the service.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rollout {
    pub service: String,
    pub tag: String,
    /// Each host of the service, in host order.
    pub hosts: Vec<(String, Source)>,
}

/// The `yoink up` runs of a rollback, one for each service in `plan`.
///
/// `yoink up` has no host filter: it deploys the tag to every host of
/// [`Config::fleet_for`]. The tag of a service is the target on its
/// first host. When a host of the service does not have that tag as its
/// rollback target, or `--host` excluded it, the result is an error,
/// unless `all_hosts` is true. Then such a host gets the tag too (it
/// pulls the image when it does not have it).
pub fn rollouts(
    config: &Config,
    plan: &RollbackPlan,
    host_filter: Option<&str>,
    to: bool,
    all_hosts: bool,
) -> Result<Vec<Rollout>, RollbackError> {
    let mut out = Vec::new();
    for (service, targets) in &plan.services {
        let Some(svc) = config.service(service) else {
            continue;
        };
        let tag = targets[0].tag.clone();
        let hosts: Vec<(String, Source)> = config
            .fleet_for(svc)
            .into_iter()
            .map(|host| {
                let source = match targets.iter().find(|t| t.host == host.address) {
                    Some(t) if t.tag == tag => Source::Container(t.container.clone()),
                    Some(t) => Source::OtherTag(t.tag.clone()),
                    None if host_filter.is_some_and(|f| f != host.address) => Source::Excluded,
                    None => Source::NoTarget { to },
                };
                (host.address, source)
            })
            .collect();
        let partial: Vec<(String, Source)> = hosts
            .iter()
            .filter(|(_, s)| !matches!(s, Source::Container(_)))
            .cloned()
            .collect();
        if !partial.is_empty() && !all_hosts {
            return Err(RollbackError::NotOnAllHosts {
                service: service.clone(),
                tag,
                hosts: partial,
            });
        }
        out.push(Rollout {
            service: service.clone(),
            tag,
            hosts,
        });
    }
    Ok(out)
}

/// One stopped generation of a service on one host that `yoink
/// rollback` can redeploy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Generation<'a> {
    pub spec_hash: &'a str,
    /// The tag to redeploy, from the newest container (see
    /// [`rollback_tag`]).
    pub tag: String,
    /// Every container of the generation, newest first.
    pub containers: Vec<&'a ContainerInfo>,
}

/// True for a container of the current generation. "Current" includes
/// `restarting` and `paused`: a container that crash-loops under its
/// restart policy, or that an operator paused, is still the current
/// generation and never a rollback target.
#[must_use]
pub fn is_current(c: &ContainerInfo) -> bool {
    matches!(
        c.state,
        ContainerState::Running | ContainerState::Restarting | ContainerState::Paused
    )
}

/// True for a container that started and then stopped: `exited` or
/// `dead`. A `created` container never started, and a `removing` or
/// `unknown` one is no rollback target either.
fn is_stopped(c: &ContainerInfo) -> bool {
    matches!(c.state, ContainerState::Exited | ContainerState::Dead)
}

/// The current generation of one service on one host.
struct Current<'a> {
    hashes: BTreeSet<&'a str>,
    tags: BTreeSet<String>,
    /// When the oldest current container was created. `None` when no
    /// container runs.
    since: Option<i64>,
}

/// The current generation is the generation of the running,
/// restarting, and paused containers. When no container runs (a manual
/// stop, or a crash with restart policy `no`), it is the generation of
/// the newest started container: the generation that served last. The
/// configured tag does not identify it, because a deploy with `--tag`
/// or `--here` does not change the config.
fn current_generation(containers: &[ContainerInfo]) -> Current<'_> {
    let running: Vec<&ContainerInfo> = containers.iter().filter(|c| is_current(c)).collect();
    if !running.is_empty() {
        return Current {
            hashes: running
                .iter()
                .filter_map(|c| c.yoink_spec_hash.as_deref())
                .collect(),
            tags: running.iter().filter_map(|c| rollback_tag(c)).collect(),
            since: running.iter().filter_map(|c| c.created_unix).min(),
        };
    }
    // Of equally new containers, the first wins.
    let last = containers
        .iter()
        .filter(|c| is_stopped(c) && c.yoink_spec_hash.is_some())
        .min_by_key(|c| std::cmp::Reverse(c.created_unix.unwrap_or(0)));
    Current {
        hashes: last
            .and_then(|c| c.yoink_spec_hash.as_deref())
            .into_iter()
            .collect(),
        tags: last.and_then(rollback_tag).into_iter().collect(),
        since: None,
    }
}

/// The current generation when none of its containers runs (see
/// [`current_generation`]). `None` when a container runs, or when no
/// container ever started.
#[must_use]
pub fn stopped_current_generation(containers: &[ContainerInfo]) -> Option<Generation<'_>> {
    if containers.iter().any(is_current) {
        return None;
    }
    let hash = current_generation(containers).hashes.pop_first()?;
    let mut members: Vec<&ContainerInfo> = containers
        .iter()
        .filter(|c| is_stopped(c) && c.yoink_spec_hash.as_deref() == Some(hash))
        .collect();
    members.sort_by_key(|c| std::cmp::Reverse(c.created_unix.unwrap_or(0)));
    Some(Generation {
        spec_hash: hash,
        tag: rollback_tag(members[0]).unwrap_or_else(|| "?".into()),
        containers: members,
    })
}

/// The rollback targets in one service's containers on one host,
/// newest generation first: the stopped containers whose `spec_hash`
/// differs from the current generation (see [`current_generation`]),
/// grouped by `spec_hash`.
///
/// Only an `exited` or `dead` container is a target. A container that
/// never served is not a target, so two kinds are skipped: ones still
/// in `created` state (never started), and ones
/// created after the current generation. The latter are the leftovers
/// of a deploy that failed after the current generation went live.
/// Anything that was live before it was necessarily created before it.
/// A container without a `spec_hash` is not a target either, and
/// neither is a container without a tag (see [`rollback_tag`]).
///
/// A rollback redeploys a tag with the current config, so the targets
/// are distinct tags. A generation with the tag that runs now is no
/// target: a config-only redeploy (an env change, a secret rotation)
/// makes such a generation, and its rollback is a no-op. Of the
/// generations with one tag, only the newest is a target.
///
/// The order is by the newest container of each generation. Of equally
/// new containers, the first in `containers` wins.
#[must_use]
pub fn retained_generations(containers: &[ContainerInfo]) -> Vec<Generation<'_>> {
    let current = current_generation(containers);
    let mut seen_tags = current.tags;
    let running_hashes = current.hashes;
    let running_since = current.since;

    let mut candidates: Vec<(&ContainerInfo, &str, String)> = containers
        .iter()
        .filter(|c| is_stopped(c))
        .filter(|c| running_since.is_none_or(|t| c.created_unix.unwrap_or(0) < t))
        .filter_map(|c| {
            let hash = c
                .yoink_spec_hash
                .as_deref()
                .filter(|h| !running_hashes.contains(h))?;
            Some((c, hash, rollback_tag(c)?))
        })
        .collect();
    // Stable: equally new containers keep their input order.
    candidates.sort_by_key(|(c, ..)| std::cmp::Reverse(c.created_unix.unwrap_or(0)));

    let mut generations: Vec<Generation<'_>> = Vec::new();
    for (c, hash, tag) in candidates {
        if let Some(g) = generations.iter_mut().find(|g| g.spec_hash == hash) {
            g.containers.push(c);
        } else {
            generations.push(Generation {
                spec_hash: hash,
                tag,
                containers: vec![c],
            });
        }
    }
    // Newest first, so the newest generation of each tag stays.
    generations.retain(|g| seen_tags.insert(g.tag.clone()));
    generations
}

/// What `yoink history` says about a container as a rollback target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RollbackStatus {
    /// Of the generation that runs now. When no container runs, of
    /// the generation that served last.
    Current,
    /// Of the generation `yoink rollback` without `--to` redeploys.
    Previous,
    /// Of an older generation that `yoink rollback --to` can redeploy.
    Retained,
    /// Not a rollback target (never served, or no `spec_hash`).
    None,
}

impl RollbackStatus {
    /// The text of the `yoink history` column. `None` for no target.
    #[must_use]
    pub fn label(self) -> Option<&'static str> {
        match self {
            Self::Current => Some("current"),
            Self::Previous => Some("previous"),
            Self::Retained => Some("retained"),
            Self::None => None,
        }
    }
}

/// The [`RollbackStatus`] of each of one service's containers on one
/// host, in the order of `containers`.
#[must_use]
pub fn rollback_status(containers: &[ContainerInfo]) -> Vec<RollbackStatus> {
    let generations = retained_generations(containers);
    let stopped_current = stopped_current_generation(containers);
    containers
        .iter()
        .map(|c| {
            let in_stopped_current = stopped_current
                .as_ref()
                .is_some_and(|g| g.containers.iter().any(|m| std::ptr::eq(*m, c)));
            if is_current(c) || in_stopped_current {
                return RollbackStatus::Current;
            }
            let position = generations
                .iter()
                .position(|g| g.containers.iter().any(|m| std::ptr::eq(*m, c)));
            match position {
                Some(0) => RollbackStatus::Previous,
                Some(_) => RollbackStatus::Retained,
                None => RollbackStatus::None,
            }
        })
        .collect()
}

/// The container `yoink rollback` redeploys from when no `--to` is
/// given: the newest container of the newest retained generation.
#[must_use]
pub fn previous_generation(containers: &[ContainerInfo]) -> Option<&ContainerInfo> {
    retained_generations(containers)
        .first()
        .map(|g| g.containers[0])
}

/// The tag to redeploy `container` with. The `yoink.version` label is
/// the tag it was deployed with (a `sha256:` digest for pinned
/// services). The image reference is only a fallback for containers
/// that lack the label. `None` when neither has a tag: such a
/// container is no rollback target.
#[must_use]
pub fn rollback_tag(container: &ContainerInfo) -> Option<String> {
    container
        .yoink_version
        .clone()
        .or_else(|| extract_image_tag(&container.image).map(str::to_string))
}

/// Extract the tag portion from a docker image reference.
///
/// Examples:
///   `ghcr.io/user/app:abc123`  => `abc123`
///   `repo@sha256:abc123`       => `sha256:abc123` (digest-pinned)
///   `myapp:def456`             => `def456`
///   `registry:5000/img:tag`    => `tag`     (port in registry host)
///   `sha256:0123abcd`          => `None`    (image ID, no repository)
///   `nginx`, `registry:5000/img` => `None`  (no tag)
///
/// Docker shows the image ID instead of the reference when the tag
/// moved to a newer image. The hex of the ID is no tag of the
/// repository.
#[must_use]
pub fn extract_image_tag(image: &str) -> Option<&str> {
    if let Some((_, digest)) = image.split_once('@') {
        return Some(digest);
    }
    if image.starts_with("sha256:") {
        return None;
    }
    let (_, after) = image.rsplit_once(':')?;
    // A `/` after the colon: the colon is in a registry `host:port`.
    (!after.contains('/')).then_some(after)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::docker_ops::FakeDockerOps;

    fn container(name: &str, state: &str, spec_hash: &str, created: i64) -> ContainerInfo {
        ContainerInfo {
            host: "host-a".into(),
            name: name.into(),
            image: format!("registry.example.com/api:{name}"),
            state: state.into(),
            status_text: String::new(),
            created_unix: Some(created),
            yoink_service: Some("api".into()),
            yoink_version: Some(name.into()),
            yoink_spec_hash: Some(spec_hash.into()),
            yoink_deployed_by: None,
            yoink_deployed_at: None,
            networks: Vec::new(),
            other_labels: std::collections::BTreeMap::new(),
        }
    }

    /// v2 is live and a v3 deploy failed its healthcheck, leaving a
    /// stopped v3 container behind. Rollback must go to v1, not to the
    /// v3 that never served.
    #[test]
    fn previous_generation_skips_failed_deploy_newer_than_running() {
        let containers = vec![
            container("v1", "exited", "h1", 100),
            container("v2", "running", "h2", 200),
            container("v3", "exited", "h3", 300),
        ];
        let prev = previous_generation(&containers).map(|c| c.name.as_str());
        assert_eq!(prev, Some("v1"));
    }

    #[test]
    fn previous_generation_skips_never_started_container() {
        let containers = vec![
            container("v1", "exited", "h1", 100),
            container("v2", "created", "h2", 200),
            container("v3", "running", "h3", 300),
        ];
        let prev = previous_generation(&containers).map(|c| c.name.as_str());
        assert_eq!(prev, Some("v1"));
    }

    #[test]
    fn previous_generation_picks_newest_stopped_before_running() {
        let containers = vec![
            container("v1", "exited", "h1", 100),
            container("v2", "exited", "h2", 200),
            container("v3", "running", "h3", 300),
        ];
        let prev = previous_generation(&containers).map(|c| c.name.as_str());
        assert_eq!(prev, Some("v2"));
    }

    /// v2 is the current generation but crash-loops under its restart
    /// policy, so docker reports it as `restarting` (or an operator
    /// paused it). It is still the current generation: rollback must go
    /// to v1, not redeploy v2 onto itself.
    #[test]
    fn previous_generation_treats_restarting_and_paused_as_current() {
        for state in ["restarting", "paused"] {
            let containers = vec![
                container("v1", "exited", "h1", 100),
                container("v2", state, "h2", 200),
            ];
            let prev = previous_generation(&containers).map(|c| c.name.as_str());
            assert_eq!(prev, Some("v1"), "current generation is {state}");
        }
    }

    #[test]
    fn previous_generation_none_when_only_a_failed_deploy_is_stopped() {
        let containers = vec![
            container("v2", "running", "h2", 200),
            container("v3", "exited", "h3", 300),
        ];
        assert!(previous_generation(&containers).is_none());
    }

    /// Replicas of one generation group together, the generations come
    /// newest first, and the current generation's stopped replica is no
    /// target.
    #[test]
    fn retained_generations_groups_replicas_newest_first() {
        let containers = vec![
            container("v1-0", "exited", "h1", 100),
            container("v1-1", "exited", "h1", 101),
            container("v2-0", "dead", "h2", 200),
            container("v2-1", "exited", "h2", 201),
            container("v3-0", "running", "h3", 300),
            container("v3-old", "exited", "h3", 250),
        ];
        let gens = retained_generations(&containers);
        let shape: Vec<(&str, Vec<&str>)> = gens
            .iter()
            .map(|g| {
                (
                    g.spec_hash,
                    g.containers.iter().map(|c| c.name.as_str()).collect(),
                )
            })
            .collect();
        assert_eq!(
            shape,
            [("h2", vec!["v2-1", "v2-0"]), ("h1", vec!["v1-1", "v1-0"])]
        );
        assert_eq!(gens[0].tag, "v2-1");
    }

    fn tagged(name: &str, state: &str, tag: &str, spec_hash: &str, created: i64) -> ContainerInfo {
        ContainerInfo {
            yoink_version: Some(tag.into()),
            ..container(name, state, spec_hash, created)
        }
    }

    /// Regression: a config-only redeploy (an env change, a secret
    /// rotation) of v2 left a stopped v2 generation. It was the
    /// previous target, so `yoink rollback` redeployed v2 (a no-op) and
    /// prune kept it instead of v1. A target is a tag other than the
    /// running one.
    #[test]
    fn retained_generations_skip_the_running_tag() {
        let containers = vec![
            tagged("a", "exited", "v1", "s1", 100),
            tagged("b", "exited", "v2", "s2", 200),
            tagged("c", "running", "v2", "s3", 300),
        ];
        let gens = retained_generations(&containers);
        let tags: Vec<&str> = gens.iter().map(|g| g.tag.as_str()).collect();
        assert_eq!(tags, ["v1"]);
        assert_eq!(
            previous_generation(&containers).map(|c| c.name.as_str()),
            Some("a")
        );
        assert_eq!(
            rollback_status(&containers),
            [
                RollbackStatus::Previous,
                RollbackStatus::None,
                RollbackStatus::Current
            ]
        );
    }

    /// Two stopped generations of v1 (a config change between them):
    /// only the newer one is a target, and the next target is v0.
    #[test]
    fn retained_generations_keep_one_generation_per_tag() {
        let containers = vec![
            tagged("a", "exited", "v0", "s0", 50),
            tagged("b-0", "exited", "v1", "s1", 100),
            tagged("c-0", "exited", "v1", "s2", 200),
            tagged("c-1", "exited", "v1", "s2", 201),
            tagged("d", "running", "v2", "s3", 300),
        ];
        let gens = retained_generations(&containers);
        let shape: Vec<(&str, Vec<&str>)> = gens
            .iter()
            .map(|g| {
                (
                    g.tag.as_str(),
                    g.containers.iter().map(|c| c.name.as_str()).collect(),
                )
            })
            .collect();
        assert_eq!(shape, [("v1", vec!["c-1", "c-0"]), ("v0", vec!["a"])]);
    }

    /// Regression: no container of the service runs (a manual stop, or
    /// a crash with restart policy `no`). The stopped v3 generation was
    /// the newest target, so `yoink rollback` redeployed v3 and prune
    /// removed v2. v3 is the current generation: the target is v2.
    #[test]
    fn retained_generations_with_nothing_running_skip_the_last_generation() {
        let containers = vec![
            tagged("a", "exited", "v1", "s1", 100),
            tagged("b", "exited", "v2", "s2", 200),
            tagged("c-0", "exited", "v3", "s3", 300),
            tagged("c-1", "dead", "v3", "s3", 301),
            tagged("d", "created", "v4", "s4", 400),
        ];
        let tags: Vec<String> = retained_generations(&containers)
            .into_iter()
            .map(|g| g.tag)
            .collect();
        assert_eq!(tags, ["v2", "v1"]);
        assert_eq!(
            previous_generation(&containers).map(|c| c.name.as_str()),
            Some("b")
        );
        let current = stopped_current_generation(&containers).unwrap();
        assert_eq!(current.tag, "v3");
        let names: Vec<&str> = current.containers.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["c-1", "c-0"]);
        assert_eq!(
            rollback_status(&containers),
            [
                RollbackStatus::Retained,
                RollbackStatus::Previous,
                RollbackStatus::Current,
                RollbackStatus::Current,
                RollbackStatus::None,
            ]
        );
    }

    /// With a running container, no stopped generation is current.
    #[test]
    fn stopped_current_generation_is_none_while_a_container_runs() {
        let containers = vec![
            tagged("a", "exited", "v1", "s1", 100),
            tagged("b", "running", "v2", "s2", 200),
        ];
        assert!(stopped_current_generation(&containers).is_none());
    }

    /// Only `exited` and `dead` containers are targets. A container in
    /// `removing` state goes away, and an `unknown` state is no stopped
    /// state that yoink knows.
    #[test]
    fn retained_generations_take_only_exited_and_dead() {
        let containers = vec![
            container("v1", "dead", "s1", 100),
            container("v2", "removing", "s2", 200),
            container("v3", "something-new", "s3", 300),
            container("v4", "running", "s4", 400),
        ];
        let tags: Vec<String> = retained_generations(&containers)
            .into_iter()
            .map(|g| g.tag)
            .collect();
        assert_eq!(tags, ["v1"]);
    }

    fn hosts(names: &[&str]) -> Vec<Host> {
        names
            .iter()
            .map(|n| Host {
                address: (*n).into(),
                user: "root".into(),
                port: None,
            })
            .collect()
    }

    /// Hosts h1, h2 and h3, and the service `api`, on `api_hosts` (or
    /// on all hosts).
    fn config(api_hosts: Option<&str>) -> Config {
        let hosts_line = api_hosts
            .map(|h| format!("    hosts: [{h}]\n"))
            .unwrap_or_default();
        Config::parse_str(&format!(
            "hosts:\n  - {{ address: h1, user: root }}\n  - {{ address: h2, user: root }}\n  \
             - {{ address: h3, user: root }}\nservices:\n  - name: api\n    image: img\n    \
             tag: v1\n{hosts_line}    run: {{}}\n"
        ))
        .unwrap()
    }

    /// `api` moved from h2 to h1 and h3. Its stopped generations on h2
    /// are no rollback targets, and the error for an unknown tag does
    /// not list h2.
    #[tokio::test]
    async fn plan_ignores_hosts_outside_the_fleet_of_the_service() {
        let ops = two_hosts();
        let moved = config(Some("h1, h3"));
        let got = plan(&ops, &moved, &hosts(&["h1", "h2"]), None, Target::Previous)
            .await
            .unwrap();
        let targets: Vec<&str> = got.services["api"]
            .iter()
            .map(|t| t.host.as_str())
            .collect();
        assert_eq!(targets, ["h1"]);
        assert!(got.skipped.is_empty());

        let ops = two_hosts();
        let err = plan(
            &ops,
            &moved,
            &hosts(&["h1", "h2"]),
            Some("api"),
            Target::Tag("v9"),
        )
        .await
        .unwrap_err();
        let RollbackError::TagNotRetained { ref retained, .. } = err else {
            panic!("got: {err}");
        };
        let listed: Vec<&str> = retained.iter().map(|(h, _)| h.as_str()).collect();
        assert_eq!(listed, ["h1"]);
    }

    async fn rollouts_of(
        hosts_scanned: &[&str],
        host_filter: Option<&str>,
        target: Target<'_>,
        all_hosts: bool,
    ) -> Result<Vec<Rollout>, RollbackError> {
        let ops = two_hosts();
        let config = config(Some("h1, h2"));
        let service = matches!(target, Target::Tag(_)).then_some("api");
        let plan = plan(&ops, &config, &hosts(hosts_scanned), service, target)
            .await
            .unwrap();
        let to = matches!(target, Target::Tag(_));
        rollouts(&config, &plan, host_filter, to, all_hosts)
    }

    /// Regression: `--to v3` printed "skipped" for h2, which has no v3,
    /// and then `yoink up` deployed v3 to h2 too. Now the rollback stops
    /// and names `--all-hosts`.
    #[tokio::test]
    async fn rollouts_refuse_a_tag_that_a_host_does_not_have() {
        let err = rollouts_of(&["h1", "h2"], None, Target::Tag("v3"), false)
            .await
            .unwrap_err();
        let RollbackError::NotOnAllHosts { ref hosts, .. } = err else {
            panic!("got: {err}");
        };
        assert_eq!(hosts, &[("h2".to_string(), Source::NoTarget { to: true })]);
        assert_eq!(
            err.to_string(),
            "yoink did not roll back api. `yoink up` deploys one tag to all hosts of a \
             service, and on these hosts v3 is not the rollback target:\n  \
             [h2] no stopped generation with this tag\n\
             To deploy v3 to all hosts of api, add `--all-hosts`. A host without the \
             image pulls it."
        );
    }

    /// With `--all-hosts`, the rollout has every host of the service,
    /// and says which one has the tag.
    #[tokio::test]
    async fn rollouts_with_all_hosts_deploy_the_tag_everywhere() {
        let got = rollouts_of(&["h1", "h2"], None, Target::Tag("v3"), true)
            .await
            .unwrap();
        assert_eq!(
            got,
            [Rollout {
                service: "api".into(),
                tag: "v3".into(),
                hosts: vec![
                    ("h1".into(), Source::Container("v3".into())),
                    ("h2".into(), Source::NoTarget { to: true }),
                ],
            }]
        );
    }

    /// Regression: `--host h1` limited only the search, and `yoink up`
    /// deployed to h2 too. A host that `--host` excludes stops the
    /// rollback, also without `--to`.
    #[tokio::test]
    async fn rollouts_refuse_a_host_that_host_filter_excludes() {
        for target in [Target::Tag("v2"), Target::Previous] {
            let err = rollouts_of(&["h1"], Some("h1"), target, false)
                .await
                .unwrap_err();
            let RollbackError::NotOnAllHosts { ref hosts, .. } = err else {
                panic!("got: {err}");
            };
            assert_eq!(hosts, &[("h2".to_string(), Source::Excluded)]);
            assert!(
                err.to_string().contains("[h2] not examined (--host)"),
                "{err}"
            );
        }
    }

    /// Without `--to`, h1 goes back to v3 and h2 to v2. `yoink up`
    /// deploys one tag, so the rollback stops.
    #[tokio::test]
    async fn rollouts_refuse_hosts_with_different_previous_tags() {
        let err = rollouts_of(&["h1", "h2"], None, Target::Previous, false)
            .await
            .unwrap_err();
        let RollbackError::NotOnAllHosts {
            ref tag, ref hosts, ..
        } = err
        else {
            panic!("got: {err}");
        };
        assert_eq!(tag, "v3");
        assert_eq!(hosts, &[("h2".to_string(), Source::OtherTag("v2".into()))]);
    }

    /// The tag is the target on every host: no flag is necessary.
    #[tokio::test]
    async fn rollouts_of_a_tag_on_every_host_need_no_flag() {
        let got = rollouts_of(&["h1", "h2"], None, Target::Tag("v2"), false)
            .await
            .unwrap();
        assert_eq!(got.len(), 1);
        assert!(
            got[0]
                .hosts
                .iter()
                .all(|(_, s)| matches!(s, Source::Container(_)))
        );
    }

    fn on(host: &str, c: ContainerInfo) -> ContainerInfo {
        ContainerInfo {
            host: host.into(),
            ..c
        }
    }

    /// h1 runs v4 and keeps v3, v2 and v1. h2 runs v4 and keeps v2 (two
    /// replicas) and v1. `--to v2` picks the v2 generation on each host,
    /// not the previous one (v3 on h1).
    fn two_hosts() -> FakeDockerOps {
        let ops = FakeDockerOps::new();
        ops.push_list_containers(Ok(vec![
            on("h1", container("v1", "exited", "s1", 100)),
            on("h1", container("v2", "exited", "s2", 200)),
            on("h1", container("v3", "exited", "s3", 300)),
            on("h1", container("v4", "running", "s4", 400)),
        ]));
        let replica = |name: &str, created: i64| ContainerInfo {
            name: name.into(),
            yoink_version: Some("v2".into()),
            ..on("h2", container("v2", "exited", "s2", created))
        };
        ops.push_list_containers(Ok(vec![
            on("h2", container("v1", "exited", "s1", 110)),
            replica("api-s2-0", 210),
            replica("api-s2-1", 211),
            on("h2", container("v4", "running", "s4", 410)),
        ]));
        ops
    }

    #[tokio::test]
    async fn plan_to_tag_picks_that_generation_on_each_host() {
        let ops = two_hosts();
        let plan = plan(
            &ops,
            &config(None),
            &hosts(&["h1", "h2"]),
            Some("api"),
            Target::Tag("v2"),
        )
        .await
        .unwrap();
        assert!(plan.skipped.is_empty());
        let targets: Vec<(&str, &str, &str)> = plan.services["api"]
            .iter()
            .map(|t| (t.host.as_str(), t.tag.as_str(), t.container.as_str()))
            .collect();
        assert_eq!(targets, [("h1", "v2", "v2"), ("h2", "v2", "api-s2-1")]);
    }

    /// Without `--to`, the plan is the previous generation, as before.
    #[tokio::test]
    async fn plan_previous_is_the_newest_retained_generation() {
        let ops = two_hosts();
        let plan = plan(
            &ops,
            &config(None),
            &hosts(&["h1", "h2"]),
            None,
            Target::Previous,
        )
        .await
        .unwrap();
        let tags: Vec<(&str, &str)> = plan.services["api"]
            .iter()
            .map(|t| (t.host.as_str(), t.tag.as_str()))
            .collect();
        assert_eq!(tags, [("h1", "v3"), ("h2", "v2")]);
    }

    /// A tag on only one host: that host is the target, the other host
    /// is skipped.
    #[tokio::test]
    async fn plan_to_tag_skips_a_host_without_it() {
        let ops = two_hosts();
        let plan = plan(
            &ops,
            &config(None),
            &hosts(&["h1", "h2"]),
            Some("api"),
            Target::Tag("v3"),
        )
        .await
        .unwrap();
        assert_eq!(plan.services["api"].len(), 1);
        assert_eq!(plan.services["api"][0].host, "h1");
        assert_eq!(plan.skipped, [("h2".to_string(), "api".to_string())]);
    }

    /// An unknown tag, or the tag that runs now, is an error that lists
    /// the retained tags of each host, newest first, and the `yoink up`
    /// command that deploys any tag.
    #[tokio::test]
    async fn plan_to_unknown_tag_lists_the_retained_tags() {
        for tag in ["v9", "v4"] {
            let ops = two_hosts();
            let err = plan(
                &ops,
                &config(None),
                &hosts(&["h1", "h2"]),
                Some("api"),
                Target::Tag(tag),
            )
            .await
            .unwrap_err();
            let RollbackError::TagNotRetained { ref retained, .. } = err else {
                panic!("got: {err}");
            };
            assert_eq!(
                retained,
                &[
                    (
                        "h1".to_string(),
                        vec!["v3".into(), "v2".into(), "v1".into()]
                    ),
                    ("h2".to_string(), vec!["v2".into(), "v1".into()]),
                ]
            );
            let text = err.to_string();
            assert!(text.contains("[h1] v3, v2, v1"), "{text}");
            assert!(text.contains("[h2] v2, v1"), "{text}");
            assert!(
                text.contains(&format!("`yoink up -s api --tag api={tag}`")),
                "{text}"
            );
        }
    }

    #[test]
    fn rollback_status_marks_current_previous_and_retained() {
        let containers = vec![
            container("v1", "exited", "s1", 100),
            container("v2", "exited", "s2", 200),
            container("v3", "running", "s3", 300),
            container("v4", "exited", "s4", 400),
            container("v5", "created", "s5", 500),
        ];
        assert_eq!(
            rollback_status(&containers),
            [
                RollbackStatus::Retained,
                RollbackStatus::Previous,
                RollbackStatus::Current,
                RollbackStatus::None,
                RollbackStatus::None,
            ]
        );
    }

    /// Digest-pinned services run `repo@sha256:<hex>`. The rollback
    /// tag must keep the `sha256:` prefix so the redeploy pulls
    /// `repo@sha256:<hex>` instead of the nonexistent `repo:<hex>`.
    #[test]
    fn rollback_tag_keeps_digest_prefix() {
        let mut c = container("v1", "exited", "h1", 100);
        c.image = "registry.example.com/api@sha256:abc123".into();
        c.yoink_version = Some("sha256:abc123".into());
        assert_eq!(rollback_tag(&c).as_deref(), Some("sha256:abc123"));
        // Container without the label: fall back to the image reference.
        c.yoink_version = None;
        assert_eq!(rollback_tag(&c).as_deref(), Some("sha256:abc123"));
    }

    /// The label wins over the image reference. Docker reports a bare
    /// image ID once the tag has moved to a newer image, and the image
    /// reference then no longer holds the deployed tag.
    #[test]
    fn rollback_tag_prefers_version_label_over_image_reference() {
        let mut c = container("v1", "exited", "h1", 100);
        c.image = "sha256:0123456789ab".into();
        assert_eq!(rollback_tag(&c).as_deref(), Some("v1"));
    }

    /// Regression: a container without the label whose image is a bare
    /// image ID got the hex of the ID as its tag, and was a rollback
    /// target that no registry has. It has no tag now and is no target.
    #[test]
    fn container_with_a_bare_image_id_is_no_rollback_target() {
        let mut no_tag = container("v1", "exited", "s1", 100);
        no_tag.yoink_version = None;
        no_tag.image = "sha256:0123456789abcdef".into();
        assert_eq!(rollback_tag(&no_tag), None);
        let containers = vec![
            container("v0", "exited", "s0", 50),
            no_tag,
            container("v2", "running", "s2", 200),
        ];
        let tags: Vec<String> = retained_generations(&containers)
            .into_iter()
            .map(|g| g.tag)
            .collect();
        assert_eq!(tags, ["v0"]);
        assert_eq!(
            rollback_status(&containers),
            [
                RollbackStatus::Previous,
                RollbackStatus::None,
                RollbackStatus::Current
            ]
        );
    }

    #[test]
    fn extract_image_tag_handles_tags_ports_and_digests() {
        assert_eq!(extract_image_tag("ghcr.io/user/app:abc123"), Some("abc123"));
        assert_eq!(extract_image_tag("registry:5000/img:tag"), Some("tag"));
        assert_eq!(
            extract_image_tag("registry:5000/img@sha256:abc123"),
            Some("sha256:abc123")
        );
        // An image ID, and references without a tag.
        assert_eq!(extract_image_tag("sha256:abc123"), None);
        assert_eq!(extract_image_tag("registry:5000/img"), None);
        assert_eq!(extract_image_tag("nginx"), None);
    }
}
