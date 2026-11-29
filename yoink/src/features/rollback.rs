//! Rollback targets. A generation is the set of containers of one
//! service on one host that share a `yoink.spec_hash`. The stopped
//! generations that served before the current one are the targets of
//! `yoink rollback`, and `yoink prune` keeps the newest of them (see
//! `deploy.keep_generations`).

use crate::docker_ops::{ContainerInfo, ContainerState};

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

/// The rollback targets in one service's containers on one host,
/// newest generation first: the stopped containers whose `spec_hash`
/// differs from every current one, grouped by `spec_hash`.
///
/// A container that never served is not a target, so two kinds are
/// skipped: ones still in `created` state (never started), and ones
/// created after the current generation. The latter are the leftovers
/// of a deploy that failed after the current generation went live.
/// Anything that was live before it was necessarily created before it.
/// A container without a `spec_hash` is not a target either.
///
/// The order is by the newest container of each generation. Of equally
/// new containers, the first in `containers` wins.
#[must_use]
pub fn retained_generations(containers: &[ContainerInfo]) -> Vec<Generation<'_>> {
    let running_hashes: std::collections::BTreeSet<&str> = containers
        .iter()
        .filter(|c| is_current(c))
        .filter_map(|c| c.yoink_spec_hash.as_deref())
        .collect();
    let running_since = containers
        .iter()
        .filter(|c| is_current(c))
        .filter_map(|c| c.created_unix)
        .min();

    let mut candidates: Vec<&ContainerInfo> = containers
        .iter()
        .filter(|c| !is_current(c) && c.state != ContainerState::Created)
        .filter(|c| running_since.is_none_or(|t| c.created_unix.unwrap_or(0) < t))
        .filter(|c| {
            c.yoink_spec_hash
                .as_deref()
                .is_some_and(|h| !running_hashes.contains(h))
        })
        .collect();
    // Stable: equally new containers keep their input order.
    candidates.sort_by_key(|c| std::cmp::Reverse(c.created_unix.unwrap_or(0)));

    let mut generations: Vec<Generation<'_>> = Vec::new();
    for c in candidates {
        let hash = c.yoink_spec_hash.as_deref().unwrap_or_default();
        if let Some(g) = generations.iter_mut().find(|g| g.spec_hash == hash) {
            g.containers.push(c);
        } else {
            generations.push(Generation {
                spec_hash: hash,
                tag: rollback_tag(c),
                containers: vec![c],
            });
        }
    }
    generations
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
/// that lack the label.
#[must_use]
pub fn rollback_tag(container: &ContainerInfo) -> String {
    container
        .yoink_version
        .clone()
        .unwrap_or_else(|| extract_image_tag(&container.image).to_string())
}

/// Extract the tag portion from a docker image reference.
///
/// Examples:
///   `ghcr.io/user/app:abc123`  => `abc123`
///   `repo@sha256:abc123`       => `sha256:abc123` (digest-pinned)
///   `myapp:def456`             => `def456`
///   `nginx`                    => `nginx`   (bare, no tag)
///   `registry:5000/img:tag`    => `tag`     (port in registry host)
///
/// Rule: take the last `:` suffix, but only when the text after the
/// colon contains no `/` (i.e. it is a tag, not a port-bearing registry
/// host). If the final colon belongs to a host:port segment, the whole
/// string is returned unchanged.
#[must_use]
pub fn extract_image_tag(image: &str) -> &str {
    if let Some((_, digest)) = image.split_once('@') {
        return digest;
    }
    let Some(colon_pos) = image.rfind(':') else {
        return image;
    };
    let after = &image[colon_pos + 1..];
    if after.contains('/') {
        image // colon is inside a registry host:port, not a tag delimiter
    } else {
        after
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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

    /// Digest-pinned services run `repo@sha256:<hex>`. The rollback
    /// tag must keep the `sha256:` prefix so the redeploy pulls
    /// `repo@sha256:<hex>` instead of the nonexistent `repo:<hex>`.
    #[test]
    fn rollback_tag_keeps_digest_prefix() {
        let mut c = container("v1", "exited", "h1", 100);
        c.image = "registry.example.com/api@sha256:abc123".into();
        c.yoink_version = Some("sha256:abc123".into());
        assert_eq!(rollback_tag(&c), "sha256:abc123");
        // Container without the label: fall back to the image reference.
        c.yoink_version = None;
        assert_eq!(rollback_tag(&c), "sha256:abc123");
    }

    /// The label wins over the image reference. Docker reports a bare
    /// image ID once the tag has moved to a newer image, and the image
    /// reference then no longer holds the deployed tag.
    #[test]
    fn rollback_tag_prefers_version_label_over_image_reference() {
        let mut c = container("v1", "exited", "h1", 100);
        c.image = "sha256:0123456789ab".into();
        assert_eq!(rollback_tag(&c), "v1");
    }

    #[test]
    fn extract_image_tag_handles_tags_ports_and_digests() {
        assert_eq!(extract_image_tag("ghcr.io/user/app:abc123"), "abc123");
        assert_eq!(extract_image_tag("registry:5000/img:tag"), "tag");
        assert_eq!(extract_image_tag("registry:5000/img"), "registry:5000/img");
        assert_eq!(
            extract_image_tag("registry:5000/img@sha256:abc123"),
            "sha256:abc123"
        );
    }
}
