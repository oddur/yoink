//! Local image build + deliver-without-registry pipeline.
//!
//! `yoink build` shells out to `docker build` against the operator's
//! local docker daemon, producing a tagged image on the operator's
//! machine. Pair it with `yoink up --no-registry` to ship that image
//! to each host via `docker save | docker load` (over the existing
//! ssh+bollard transport) — no registry needed.
//!
//! This is the "I just want to get this thing running on a host"
//! path: no CI, no registry, no auth dance.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::Context as _;
use indicatif::{MultiProgress, ProgressBar, ProgressDrawTarget, ProgressStyle};
use thiserror::Error;
use tokio::process::Command;

use crate::base::host::Host;
use crate::base::image;
use crate::config::{Config, ServiceConfig};
use crate::docker_ops::{DockerOps, ImageStore};
use crate::features::output::format_bytes;
use crate::transport::{
    Transport,
    oci_push::ImageDigests,
    tarball,
    unregistry::{self, SIDECAR_LABEL, SIDECAR_LABEL_VALUE},
};

#[derive(Debug, Error)]
pub enum BuildError {
    #[error("service {0:?} has no `build:` block — add one or build the image yourself")]
    NoBuildBlock(String),
    #[error("service {0:?} not found in config")]
    UnknownService(String),
    #[error("`docker build` for {service:?} exited with status {status}")]
    DockerBuildFailed { service: String, status: String },
    #[error(
        "`docker push` for {service:?} exited with status {status} \
         (is the operator logged into the registry? `docker login <registry>`)"
    )]
    DockerPushFailed { service: String, status: String },
    #[error("failed to spawn `{program}`: {error}")]
    Spawn {
        program: String,
        error: std::io::Error,
    },
    #[error(
        "unregistry pushed {image_ref} to {host}, but Docker on {host} does not have that \
         image: it has no image with that tag, or an older image with the same tag. \
         unregistry writes into the containerd image store, so Docker on the host must use \
         that store (the default for new installs of Docker 29 and later). This host most \
         likely uses the classic image store. Use `--transport tarball` (or `auto`, the \
         default), or enable the containerd image store: \
         https://docs.docker.com/engine/storage/containerd/"
    )]
    UnregistryImageNotVisible { image_ref: String, host: String },
    #[error(
        "`--transport unregistry` needs the containerd image store, but Docker on {hosts} \
         uses the classic image store and cannot see images that unregistry pushes. \
         Nothing was shipped. Use `--transport tarball` (or `auto`, the default, which uses \
         tarball on these hosts), or enable the containerd image store: \
         https://docs.docker.com/engine/storage/containerd/"
    )]
    UnregistryNeedsContainerdStore { hosts: String },
}

/// Resolve a path declared in the config (`build.context`,
/// `build.dockerfile`) relative to the directory the yoink config
/// file lives in. Same convention as `files:` mounts and `include:`.
fn resolve_relative_to_config(config: &Config, p: &str) -> PathBuf {
    let raw = Path::new(p);
    if raw.is_absolute() {
        raw.to_path_buf()
    } else {
        let base = config
            .config_dir
            .as_deref()
            .unwrap_or_else(|| Path::new("."));
        base.join(raw)
    }
}

/// Resolve a service's effective tag for a build/deploy: a `--tag`
/// override wins, otherwise the config-pinned `tag:`. Errors with a
/// helpful message if neither is present.
pub fn resolve_service_tag(
    svc: &ServiceConfig,
    overrides: &BTreeMap<String, String>,
) -> anyhow::Result<String> {
    overrides
        .get(&svc.name)
        .cloned()
        .or_else(|| svc.tag.clone())
        .with_context(|| {
            format!(
                "service {:?} has no `tag:` set and no `--tag {}=…` override",
                svc.name, svc.name
            )
        })
}

/// Return whether a tag can be resolved without building first.
#[must_use]
pub fn has_tag(svc: &ServiceConfig, overrides: &BTreeMap<String, String>) -> bool {
    overrides.contains_key(&svc.name) || svc.tag.is_some()
}

/// Build a service and return the tag derived from the resulting image's
/// content digest. Uses `--iidfile` to capture the image ID that Docker
/// computes, extracts the first 12 hex chars of the SHA256, and retags
/// the image under that short digest. The tag is deterministic: the same
/// Dockerfile + context produces the same hash, so unchanged images cause
/// no `spec_hash` diff and yoink skips the container restart automatically.
pub async fn build_and_capture_tag(
    config: &Config,
    service: &ServiceConfig,
    no_cache: bool,
) -> Result<String, BuildError> {
    let build = service
        .build
        .as_ref()
        .ok_or_else(|| BuildError::NoBuildBlock(service.name.clone()))?;
    let context_path = resolve_relative_to_config(config, &build.context);

    let iidfile = tempfile::Builder::new()
        .prefix("yoink-iid-")
        .suffix(".txt")
        .tempfile()
        .map_err(|source| BuildError::Spawn {
            program: "tempfile".into(),
            error: source,
        })?;

    // Probe tag used only long enough to retag with the digest below.
    let probe_ref = image::image_reference(&service.image, "yoink-build-probe");
    let mut cmd = Command::new("docker");
    cmd.arg("build")
        .arg("--tag")
        .arg(&probe_ref)
        .arg("--iidfile")
        .arg(iidfile.path());

    if let Some(df) = &build.dockerfile {
        cmd.arg("--file")
            .arg(resolve_relative_to_config(config, df));
    }
    for (k, v) in &build.args {
        cmd.arg("--build-arg").arg(format!("{k}={v}"));
    }
    if let Some(target) = &build.target {
        cmd.arg("--target").arg(target);
    }
    if no_cache {
        cmd.arg("--no-cache");
    }
    for extra in &build.extra_args {
        cmd.arg(extra);
    }
    cmd.arg(&context_path);

    eprintln!(
        "yoink build {}: docker build (auto-tag from digest, context: {})",
        service.name,
        context_path.display()
    );

    let status = cmd.status().await.map_err(|source| BuildError::Spawn {
        program: "docker".into(),
        error: source,
    })?;
    if !status.success() {
        return Err(BuildError::DockerBuildFailed {
            service: service.name.clone(),
            status: status.to_string(),
        });
    }

    // Docker writes "sha256:<hex>" into the iidfile.
    let iid = std::fs::read_to_string(iidfile.path()).map_err(|source| BuildError::Spawn {
        program: "iidfile".into(),
        error: source,
    })?;
    let short_tag: String = iid
        .trim()
        .strip_prefix("sha256:")
        .unwrap_or(iid.trim())
        .chars()
        .take(12)
        .collect();

    let final_ref = image::image_reference(&service.image, &short_tag);
    let tag_status = Command::new("docker")
        .args(["tag", &probe_ref, &final_ref])
        .status()
        .await
        .map_err(|source| BuildError::Spawn {
            program: "docker".into(),
            error: source,
        })?;
    if !tag_status.success() {
        return Err(BuildError::DockerBuildFailed {
            service: service.name.clone(),
            status: tag_status.to_string(),
        });
    }

    eprintln!("yoink build {}: tagged → {final_ref}", service.name);
    Ok(short_tag)
}

/// Build one service, tagging the result on the operator's local
/// daemon as `<image>:<tag>`. When `push` is `true`, follow the
/// build with `docker push <image>:<tag>` so the image lands in a
/// real registry — that's the kamal-style "build locally, deploy
/// from registry" loop. Stderr surfaces verbatim on failure.
pub async fn build_service(
    config: &Config,
    service: &ServiceConfig,
    tag: &str,
    no_cache: bool,
    push: bool,
) -> Result<(), BuildError> {
    let build = service
        .build
        .as_ref()
        .ok_or_else(|| BuildError::NoBuildBlock(service.name.clone()))?;
    let image_ref = image::image_reference(&service.image, tag);
    let context_path = resolve_relative_to_config(config, &build.context);

    let mut cmd = Command::new("docker");
    cmd.arg("build").arg("--tag").arg(&image_ref);

    if let Some(df) = &build.dockerfile {
        let df_path = resolve_relative_to_config(config, df);
        cmd.arg("--file").arg(df_path);
    }
    for (k, v) in &build.args {
        cmd.arg("--build-arg").arg(format!("{k}={v}"));
    }
    if let Some(target) = &build.target {
        cmd.arg("--target").arg(target);
    }
    if no_cache {
        cmd.arg("--no-cache");
    }
    for extra in &build.extra_args {
        cmd.arg(extra);
    }
    cmd.arg(&context_path);

    eprintln!(
        "yoink build {}: docker build → {image_ref} (context: {})",
        service.name,
        context_path.display()
    );

    let status = cmd.status().await.map_err(|source| BuildError::Spawn {
        program: "docker".into(),
        error: source,
    })?;
    if !status.success() {
        return Err(BuildError::DockerBuildFailed {
            service: service.name.clone(),
            status: status.to_string(),
        });
    }

    if push {
        eprintln!("yoink build {}: docker push {image_ref}", service.name);
        let push_status = Command::new("docker")
            .arg("push")
            .arg(&image_ref)
            .status()
            .await
            .map_err(|source| BuildError::Spawn {
                program: "docker".into(),
                error: source,
            })?;
        if !push_status.success() {
            return Err(BuildError::DockerPushFailed {
                service: service.name.clone(),
                status: push_status.to_string(),
            });
        }
    }
    Ok(())
}

/// Pre-flight for any deploy that has locally-built images: for every
/// selected service × applicable host, stream `docker save` from the
/// operator's local daemon into the host's daemon via `import_image`.
/// Memory stays bounded regardless of image size (`ReaderStream`
/// chunk size, 8 KiB).
///
/// `only_buildable` controls which services participate:
/// - `true` (the default for plain `yoink up`): only services with a
///   `build:` block are shipped — their image:tag exists only in the
///   operator's local daemon, so this is the only way to reach the
///   host. Services without `build:` are pulled normally by the host
///   from their registry.
/// - `false` (the `--no-registry` mode): every selected service is
///   shipped from local, regardless of whether it has a `build:`
///   block. Used for offline / airgapped workflows where the operator
///   wants to bypass all registry pulls. The operator must have every
///   image available locally (`docker pull` ahead of time, or pre-
///   loaded tarballs).
///
/// Per-image: parallel fan-out across all applicable hosts via
/// `join_all`. Each host gets its own `docker save` process
/// (so streams are independent) and its own progress bar. Multiple
/// images run sequentially so the operator's local docker daemon
/// isn't fork-bombed. `note` gets the informational lines (for
/// example, a host that gets tarball because of its image store), so
/// the caller can hide them under `-q`. A failure on one host does not stop the
/// deliveries to the other hosts, so each of them removes its own
/// unregistry sidecar. The error names every host that failed.
pub async fn load_images_to_hosts(
    ops: &dyn DockerOps,
    config: &Config,
    tag_overrides: &BTreeMap<String, String>,
    services_filter: Option<&[String]>,
    transport: Transport,
    only_buildable: bool,
    note: &dyn Fn(&str),
) -> anyhow::Result<()> {
    let mut by_image: BTreeMap<(String, String), Vec<Host>> = BTreeMap::new();
    for svc in config.selected_services(services_filter) {
        if only_buildable && svc.build.is_none() {
            continue;
        }
        let tag = resolve_service_tag(svc, tag_overrides)?;
        let entry = by_image.entry((svc.image.clone(), tag)).or_default();
        for host in config.fleet_for(svc) {
            if !entry.iter().any(|h| h.address == host.address) {
                entry.push(host);
            }
        }
    }
    ship_images(ops, &RealShipper, &by_image, transport, note).await
}

/// Ship each `(image, tag)` to its hosts. Detects the image store of
/// each host once (not for [`Transport::Tarball`]) and picks a
/// [`Route`] per host from it. Explicit [`Transport::Unregistry`] stops
/// before any push if a host uses the classic image store.
async fn ship_images(
    ops: &dyn DockerOps,
    ship: &dyn Shipper,
    by_image: &BTreeMap<(String, String), Vec<Host>>,
    transport: Transport,
    note: &dyn Fn(&str),
) -> anyhow::Result<()> {
    if by_image.is_empty() {
        return Ok(());
    }
    let unique_hosts: BTreeMap<String, &Host> = by_image
        .values()
        .flatten()
        .map(|h| (h.address.clone(), h))
        .collect();

    // Best-effort sweep of leaked unregistry sidecars from previous
    // crashed deploys. Skipped for the tarball transport since it can't
    // create them. Errors here are logged-and-ignored — sweeping is a
    // hygiene step, not a correctness gate.
    if transport != Transport::Tarball {
        for host in unique_hosts.values() {
            sweep_leaked_sidecars(ops, host).await;
        }
    }
    let stores = if transport == Transport::Tarball {
        BTreeMap::new()
    } else {
        detect_image_stores(ops, unique_hosts.values().copied()).await
    };
    let classic: Vec<&str> = stores
        .iter()
        .filter(|(_, store)| **store == ImageStore::Classic)
        .map(|(address, _)| address.as_str())
        .collect();
    if transport == Transport::Unregistry && !classic.is_empty() {
        return Err(BuildError::UnregistryNeedsContainerdStore {
            hosts: classic.join(", "),
        }
        .into());
    }
    if transport == Transport::Auto {
        for address in &classic {
            note(&format!(
                "note: {address} uses the classic image store; shipping with tarball"
            ));
        }
    }

    let interactive = std::io::IsTerminal::is_terminal(&std::io::stderr());
    for ((image, tag), hosts) in by_image {
        let image_ref = image::image_reference(image, tag);
        // Hide the progress draw target on non-TTY (CI logs); the
        // steady-tick wakeups still happen but indicatif batches them
        // off-screen so it doesn't pollute the captured output.
        let multi = if interactive {
            MultiProgress::new()
        } else {
            MultiProgress::with_draw_target(ProgressDrawTarget::hidden())
        };
        let style = ProgressStyle::with_template(
            "{spinner:.green} {prefix:<24} {bytes:>10} @ {bytes_per_sec:>10}  {wide_msg}",
        )
        .expect("static progress template parses");

        let loads = hosts.iter().map(|host| {
            let bar = multi.add(ProgressBar::new_spinner().with_style(style.clone()));
            bar.set_prefix(format!("{} → {}", short_image(&image_ref), host.address));
            if interactive {
                bar.enable_steady_tick(std::time::Duration::from_millis(100));
            }
            let bar_for_progress = bar.clone();
            let route = route_for(transport, stores.get(&host.address).copied());
            let image_ref = &image_ref;
            async move {
                let on_progress = Box::new(move |n| bar_for_progress.inc(n));
                deliver_image(ship, route, ops, host, image, tag, &bar, on_progress)
                    .await
                    .with_context(|| format!("deliver {image_ref} → {}", host.address))?;
                anyhow::Ok(())
            }
        });
        // Not `try_join_all`: it drops the other deliveries at the first
        // error, before they remove their unregistry sidecars.
        let results = futures_util::future::join_all(loads).await;
        let mut failed: Vec<(&str, anyhow::Error)> = hosts
            .iter()
            .zip(results)
            .filter_map(|(host, r)| r.err().map(|e| (host.address.as_str(), e)))
            .collect();
        if !failed.is_empty() {
            let names: Vec<&str> = failed.iter().map(|(address, _)| *address).collect();
            let message = format!("{image_ref} did not ship to {}", names.join(", "));
            let (_, first) = failed.swap_remove(0);
            return Err(first.context(message));
        }
    }
    Ok(())
}

/// Ask each remote host once for its image store, concurrently. A host
/// that does not answer gets no entry: [`route_for`] then tries
/// unregistry, and the check after the push still catches a classic
/// store. The local host gets no entry: unregistry is a no-op there.
async fn detect_image_stores<'a>(
    ops: &dyn DockerOps,
    hosts: impl Iterator<Item = &'a Host>,
) -> BTreeMap<String, ImageStore> {
    let probes = hosts.filter(|h| !h.is_local()).map(|host| async move {
        match ops.image_store(host).await {
            Ok(store) => Some((host.address.clone(), store)),
            Err(e) => {
                tracing::debug!("image store of {} unknown: {e}", host.address);
                None
            }
        }
    });
    futures_util::future::join_all(probes)
        .await
        .into_iter()
        .flatten()
        .collect()
}

/// How one image reaches one host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Route {
    Tarball,
    /// Push through an unregistry sidecar. `strict` is the explicit
    /// `--transport unregistry`: a failure is an error. Otherwise a
    /// failure falls back to tarball.
    Unregistry {
        strict: bool,
    },
}

/// Pick the route for one host. Auto uses tarball on a host with the
/// classic image store: unregistry writes into the containerd image
/// store, which that daemon does not read. [`ship_images`] refuses
/// explicit unregistry to such a host before this.
fn route_for(transport: Transport, store: Option<ImageStore>) -> Route {
    match (transport, store) {
        (Transport::Tarball, _) | (Transport::Auto, Some(ImageStore::Classic)) => Route::Tarball,
        (Transport::Unregistry, _) => Route::Unregistry { strict: true },
        (Transport::Auto, _) => Route::Unregistry { strict: false },
    }
}

/// What [`deliver_image`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Delivery {
    Tarball,
    Unregistry,
    /// Unregistry failed and tarball shipped the image. `reason` is
    /// the cause, as the warning shows it.
    TarballFallback {
        reason: String,
    },
}

/// The two ways to move bytes. A trait so tests can stand in for the
/// local `docker save` and the SSH tunnel of unregistry.
/// `?Send`: the future of [`unregistry::push`] is not `Send` for every
/// lifetime, and callers await it in place.
#[async_trait::async_trait(?Send)]
trait Shipper {
    async fn tarball(
        &self,
        ops: &dyn DockerOps,
        host: &Host,
        image_ref: &str,
        on_progress: Box<dyn FnMut(u64) + Send>,
    ) -> anyhow::Result<u64>;

    async fn unregistry(
        &self,
        ops: &dyn DockerOps,
        host: &Host,
        image_ref: &str,
    ) -> Result<Option<ImageDigests>, unregistry::UnregistryError>;
}

struct RealShipper;

#[async_trait::async_trait(?Send)]
impl Shipper for RealShipper {
    async fn tarball(
        &self,
        ops: &dyn DockerOps,
        host: &Host,
        image_ref: &str,
        on_progress: Box<dyn FnMut(u64) + Send>,
    ) -> anyhow::Result<u64> {
        Ok(tarball::save_and_load_to_host(image_ref, ops, host, on_progress).await?)
    }

    async fn unregistry(
        &self,
        ops: &dyn DockerOps,
        host: &Host,
        image_ref: &str,
    ) -> Result<Option<ImageDigests>, unregistry::UnregistryError> {
        unregistry::push(ops, host, image_ref).await
    }
}

/// Per-host dispatch for one image. The tarball path reports
/// bytes-on-wire in the progress bar's final label; the unregistry
/// path does not (registry-protocol dedup makes the metric less
/// interesting).
///
/// After an unregistry push, Docker on the host must have the pushed
/// image: the image under `image:tag` must have the ID (or a
/// `RepoDigest`) of the pushed manifest or config. A daemon on the
/// classic image store does not read the containerd content store that
/// unregistry writes into, so the push "succeeds" but the deploy later
/// fails to pull the image, or runs an older image with the same tag.
/// Auto then ships with tarball; explicit unregistry is an error.
#[allow(clippy::too_many_arguments)]
async fn deliver_image(
    ship: &dyn Shipper,
    route: Route,
    ops: &dyn DockerOps,
    host: &Host,
    image: &str,
    tag: &str,
    bar: &ProgressBar,
    on_progress: Box<dyn FnMut(u64) + Send>,
) -> anyhow::Result<Delivery> {
    let image_ref = image::image_reference(image, tag);
    let strict = match route {
        Route::Tarball => {
            let total = ship.tarball(ops, host, &image_ref, on_progress).await?;
            bar.finish_with_message(format!("done · {} (tarball)", bytes_label(total)));
            return Ok(Delivery::Tarball);
        }
        Route::Unregistry { strict } => strict,
    };
    let reason = match ship.unregistry(ops, host, &image_ref).await {
        // Nothing to push to the local host.
        Ok(None) => return Ok(unregistry_done(bar)),
        Ok(Some(digests)) => match ops.image_identity(host, image, tag).await {
            Ok(found)
                if found
                    .as_ref()
                    .is_some_and(|f| digests.identify(&f.id, &f.repo_digests)) =>
            {
                return Ok(unregistry_done(bar));
            }
            Ok(_) if strict => {
                return Err(BuildError::UnregistryImageNotVisible {
                    image_ref,
                    host: host.address.clone(),
                }
                .into());
            }
            Ok(_) => "Docker on the host does not have the pushed image; unregistry needs \
                      the containerd image store"
                .to_string(),
            // The image can be there, but yoink cannot prove it. Auto
            // ships it again with tarball.
            Err(e) if strict => {
                return Err(anyhow::Error::new(e)
                    .context(format!("check {image_ref} on {} after push", host.address)));
            }
            Err(e) => format!("could not check the pushed image on the host: {e}"),
        },
        Err(e) if strict => return Err(e.into()),
        Err(e) => e.to_string(),
    };
    eprintln!(
        "warn: unregistry transport failed for {image_ref} → {}: {reason}; \
         falling back to tarball",
        host.address,
    );
    let total = ship.tarball(ops, host, &image_ref, on_progress).await?;
    bar.finish_with_message(format!("done · {} (tarball fallback)", bytes_label(total)));
    Ok(Delivery::TarballFallback { reason })
}

fn unregistry_done(bar: &ProgressBar) -> Delivery {
    bar.finish_with_message("done · unregistry");
    Delivery::Unregistry
}

fn bytes_label(total: u64) -> String {
    format_bytes(i64::try_from(total).unwrap_or(i64::MAX))
}

/// A sidecar younger than this can belong to a push that is still
/// running. The sweep runs before the deploy lock, so another
/// operator's `yoink up` or `yoink build --push` can be mid-transfer
/// on the same host. One hour is far above a normal push. The age is
/// measured with the clock of the host, which also sets the `Created`
/// time, so clock skew between the operator and the host has no
/// effect.
const LEAKED_SIDECAR_MIN_AGE_SECS: i64 = 60 * 60;

/// Force-remove every container labeled
/// `yoink.role=unregistry-ephemeral` on `host` that was created at
/// least [`LEAKED_SIDECAR_MIN_AGE_SECS`] before now, by the clock of
/// the Docker daemon on `host` (one `docker info` per host). Catches
/// sidecars leaked by a prior `yoink up` that crashed mid-push. A
/// younger sidecar, or one with no creation time, stays: it can be a
/// concurrent push. Without the clock of the host, nothing is removed.
/// Errors are logged-and-swallowed — this is hygiene, not a gate.
async fn sweep_leaked_sidecars(ops: &dyn DockerOps, host: &Host) {
    let now_unix = match ops.host_time_unix(host).await {
        Ok(now) => now,
        Err(e) => {
            tracing::debug!(
                "sweep: no clock of the Docker daemon on {}, skipping: {e}",
                host.address
            );
            return;
        }
    };
    let label = format!("{SIDECAR_LABEL}={SIDECAR_LABEL_VALUE}");
    let containers = match ops.list_containers_by_label(host, &label).await {
        Ok(c) => c,
        Err(e) => {
            tracing::debug!(
                "sweep: list_containers_by_label({label}) failed on {}: {e}",
                host.address
            );
            return;
        }
    };
    for c in containers {
        let leaked = c
            .created_unix
            .is_some_and(|created| now_unix.saturating_sub(created) >= LEAKED_SIDECAR_MIN_AGE_SECS);
        if !leaked {
            continue;
        }
        if let Err(e) = ops.force_remove_container(host, &c.name).await {
            tracing::warn!(
                "sweep: failed to remove leaked unregistry sidecar {} on {}: {e}",
                c.name,
                host.address
            );
        }
    }
}

/// Trim a registry-prefixed image to its short form for progress
/// labels (`ghcr.io/oddur/api:dev` → `api:dev`, `bt-api:abc` →
/// `bt-api:abc`). Keeps the prefix-or-tag axis the operator cares
/// about without eating the whole terminal width.
fn short_image(image_ref: &str) -> String {
    image_ref
        .rsplit_once('/')
        .map_or_else(|| image_ref.to_string(), |(_, tail)| tail.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_error_for_service_without_build_block_is_clear() {
        // Smoke: error message includes the service name so an
        // operator can grep their config directly.
        let e = BuildError::NoBuildBlock("api".into());
        assert!(format!("{e}").contains("\"api\""));
    }

    /// Stands in for `docker save` and the unregistry tunnel. Records
    /// which transport ran, per host.
    #[derive(Default)]
    struct RecordingShipper {
        shipped: std::sync::Mutex<Vec<(&'static str, String)>>,
    }

    impl RecordingShipper {
        fn shipped(&self) -> Vec<(&'static str, String)> {
            self.shipped.lock().unwrap().clone()
        }
    }

    #[async_trait::async_trait(?Send)]
    impl Shipper for RecordingShipper {
        async fn tarball(
            &self,
            _ops: &dyn DockerOps,
            host: &Host,
            _image_ref: &str,
            _on_progress: Box<dyn FnMut(u64) + Send>,
        ) -> anyhow::Result<u64> {
            let entry = ("tarball", host.address.clone());
            self.shipped.lock().unwrap().push(entry);
            Ok(1024)
        }

        async fn unregistry(
            &self,
            _ops: &dyn DockerOps,
            host: &Host,
            _image_ref: &str,
        ) -> Result<Option<ImageDigests>, unregistry::UnregistryError> {
            let entry = ("unregistry", host.address.clone());
            self.shipped.lock().unwrap().push(entry);
            Ok(Some(pushed()))
        }
    }

    /// The digests of every push by [`RecordingShipper`].
    fn pushed() -> ImageDigests {
        ImageDigests {
            manifest: "sha256:pushed-manifest".into(),
            config: "sha256:pushed-config".into(),
        }
    }

    /// Make Docker on the hosts have the image that
    /// [`RecordingShipper`] pushes, under `image:v1`.
    fn has_pushed_image(ops: &crate::docker_ops::FakeDockerOps, image: &str) {
        ops.set_image_id(image, "v1", &pushed().manifest);
    }

    fn remote(address: &str) -> Host {
        Host {
            address: address.into(),
            user: "root".into(),
            port: None,
        }
    }

    fn one_image(hosts: &[&str]) -> BTreeMap<(String, String), Vec<Host>> {
        BTreeMap::from([(
            ("hc-ok".to_string(), "v1".to_string()),
            hosts.iter().map(|a| remote(a)).collect(),
        )])
    }

    fn store_checks(ops: &crate::docker_ops::FakeDockerOps) -> usize {
        ops.calls()
            .iter()
            .filter(|c| matches!(c, crate::docker_ops::RecordedCall::ImageStore(_)))
            .count()
    }

    /// Docker 27 with `overlay2` cannot see what unregistry writes into
    /// containerd. Auto ships with tarball there, does not call
    /// unregistry (so no sidecar starts), and prints a note.
    #[tokio::test]
    async fn auto_ships_with_tarball_to_a_classic_store_host() {
        let ops = crate::docker_ops::FakeDockerOps::new();
        ops.set_image_store("old", ImageStore::Classic);
        let ship = RecordingShipper::default();
        let notes = std::cell::RefCell::new(Vec::new());
        let note = |line: &str| notes.borrow_mut().push(line.to_string());
        ship_images(&ops, &ship, &one_image(&["old"]), Transport::Auto, &note)
            .await
            .unwrap();
        assert_eq!(ship.shipped(), [("tarball", "old".to_string())]);
        assert_eq!(
            notes.into_inner(),
            ["note: old uses the classic image store; shipping with tarball"]
        );
    }

    /// A containerd store host keeps unregistry. Two images to two
    /// hosts ask each host for its image store once.
    #[tokio::test]
    async fn auto_keeps_unregistry_on_a_containerd_store_host() {
        let ops = crate::docker_ops::FakeDockerOps::new();
        ops.set_image_store("new", ImageStore::Containerd);
        ops.set_image_store("old", ImageStore::Classic);
        has_pushed_image(&ops, "hc-ok");
        has_pushed_image(&ops, "hc-web");
        let mut images = one_image(&["new", "old"]);
        images.insert(
            ("hc-web".to_string(), "v1".to_string()),
            vec![remote("new"), remote("old")],
        );
        let ship = RecordingShipper::default();
        ship_images(&ops, &ship, &images, Transport::Auto, &|_| ())
            .await
            .unwrap();
        let mut shipped = ship.shipped();
        shipped.sort();
        assert_eq!(
            shipped,
            [
                ("tarball", "old".to_string()),
                ("tarball", "old".to_string()),
                ("unregistry", "new".to_string()),
                ("unregistry", "new".to_string()),
            ]
        );
        assert_eq!(store_checks(&ops), 2);
    }

    /// Explicit tarball does not ask for the image store. Explicit
    /// unregistry asks, and pushes to a host whose store is unknown.
    #[tokio::test]
    async fn only_explicit_tarball_skips_the_image_store_check() {
        for (transport, checks) in [(Transport::Tarball, 0), (Transport::Unregistry, 1)] {
            let ops = crate::docker_ops::FakeDockerOps::new();
            has_pushed_image(&ops, "hc-ok");
            let ship = RecordingShipper::default();
            ship_images(&ops, &ship, &one_image(&["h1"]), transport, &|_| ())
                .await
                .unwrap();
            assert_eq!(store_checks(&ops), checks, "{transport:?}");
        }
    }

    /// `--transport unregistry` to a classic store host stops before
    /// any push, names the host and suggests tarball. No push starts,
    /// also not to the containerd store host.
    #[tokio::test]
    async fn explicit_unregistry_refuses_a_classic_store_host_before_the_push() {
        let ops = crate::docker_ops::FakeDockerOps::new();
        ops.set_image_store("old", ImageStore::Classic);
        ops.set_image_store("new", ImageStore::Containerd);
        let ship = RecordingShipper::default();
        let err = ship_images(
            &ops,
            &ship,
            &one_image(&["new", "old"]),
            Transport::Unregistry,
            &|_| (),
        )
        .await
        .unwrap_err();
        let msg = err.to_string();
        for needle in ["old", "classic image store", "--transport tarball"] {
            assert!(msg.contains(needle), "{needle:?} not in {msg}");
        }
        assert!(!msg.contains("new"), "{msg}");
        // Neither host got an unregistry push, so no sidecar started.
        assert!(ship.shipped().is_empty());
    }

    /// A host whose image store is unknown still tries unregistry.
    #[test]
    fn route_for_each_transport_and_store() {
        use ImageStore::{Classic, Containerd};
        let auto = Route::Unregistry { strict: false };
        let strict = Route::Unregistry { strict: true };
        for (transport, store, want) in [
            (Transport::Auto, Some(Classic), Route::Tarball),
            (Transport::Auto, Some(Containerd), auto),
            (Transport::Auto, None, auto),
            (Transport::Unregistry, Some(Classic), strict),
            (Transport::Unregistry, None, strict),
            (Transport::Tarball, Some(Containerd), Route::Tarball),
        ] {
            assert_eq!(route_for(transport, store), want, "{transport:?} {store:?}");
        }
    }

    /// The push "succeeds", but Docker on the host cannot see the
    /// image. Auto ships it again with tarball and names the cause.
    #[tokio::test]
    async fn auto_falls_back_to_tarball_when_the_pushed_image_is_absent() {
        let ops = crate::docker_ops::FakeDockerOps::new();
        let ship = RecordingShipper::default();
        let delivery = deliver_image(
            &ship,
            Route::Unregistry { strict: false },
            &ops,
            &remote("h1"),
            "hc-ok",
            "v1",
            &ProgressBar::hidden(),
            Box::new(|_| ()),
        )
        .await
        .unwrap();
        let Delivery::TarballFallback { reason } = delivery else {
            panic!("expected a tarball fallback, got {delivery:?}");
        };
        assert!(reason.contains("containerd image store"), "{reason}");
        assert_eq!(
            ship.shipped(),
            [("unregistry", "h1".into()), ("tarball", "h1".into())]
        );
    }

    /// With `--transport unregistry` the same case is an error that
    /// names the requirement and the two ways out.
    #[tokio::test]
    async fn explicit_unregistry_fails_when_the_pushed_image_is_absent() {
        let ops = crate::docker_ops::FakeDockerOps::new();
        let ship = RecordingShipper::default();
        let err = deliver_image(
            &ship,
            Route::Unregistry { strict: true },
            &ops,
            &remote("h1"),
            "hc-ok",
            "v1",
            &ProgressBar::hidden(),
            Box::new(|_| ()),
        )
        .await
        .unwrap_err();
        let msg = err.to_string();
        for needle in [
            "hc-ok:v1",
            "h1",
            "containerd image store",
            "--transport tarball",
            "https://docs.docker.com/engine/storage/containerd/",
        ] {
            assert!(msg.contains(needle), "{needle:?} not in {msg}");
        }
        assert_eq!(ship.shipped(), [("unregistry", "h1".into())]);
    }

    /// The classic store host has an older image with the same tag,
    /// so a check by tag alone passes. The ID differs from the pushed
    /// image: auto ships with tarball, explicit unregistry stops.
    #[tokio::test]
    async fn an_older_image_with_the_same_tag_is_not_the_pushed_image() {
        for strict in [false, true] {
            let ops = crate::docker_ops::FakeDockerOps::new();
            ops.mark_image_present("hc-ok", "v1");
            ops.set_image_id("hc-ok", "v1", "sha256:older-config");
            let ship = RecordingShipper::default();
            let result = deliver_image(
                &ship,
                Route::Unregistry { strict },
                &ops,
                &remote("h1"),
                "hc-ok",
                "v1",
                &ProgressBar::hidden(),
                Box::new(|_| ()),
            )
            .await;
            if strict {
                let msg = result.unwrap_err().to_string();
                assert!(msg.contains("older image with the same tag"), "{msg}");
                assert_eq!(ship.shipped(), [("unregistry", "h1".into())]);
            } else {
                let delivery = result.unwrap();
                assert!(
                    matches!(delivery, Delivery::TarballFallback { .. }),
                    "{delivery:?}"
                );
                assert_eq!(
                    ship.shipped(),
                    [("unregistry", "h1".into()), ("tarball", "h1".into())]
                );
            }
        }
    }

    /// Fails the unregistry push to `bad` at once. The push to every
    /// other host waits a moment and then removes its sidecar, as the
    /// real push does at its end.
    struct OneHostFails;

    #[async_trait::async_trait(?Send)]
    impl Shipper for OneHostFails {
        async fn tarball(
            &self,
            _ops: &dyn DockerOps,
            _host: &Host,
            _image_ref: &str,
            _on_progress: Box<dyn FnMut(u64) + Send>,
        ) -> anyhow::Result<u64> {
            unreachable!("strict unregistry does not fall back")
        }

        async fn unregistry(
            &self,
            ops: &dyn DockerOps,
            host: &Host,
            _image_ref: &str,
        ) -> Result<Option<ImageDigests>, unregistry::UnregistryError> {
            if host.address.starts_with("bad") {
                return Err(unregistry::UnregistryError::SshProbe("refused".into()));
            }
            for _ in 0..3 {
                tokio::task::yield_now().await;
            }
            let sidecar = format!("sidecar-{}", host.address);
            // The fake records the call; the answer does not matter, as
            // the real cleanup only warns on a failure.
            let _ = ops.force_remove_container(host, &sidecar).await;
            Ok(Some(pushed()))
        }
    }

    /// One host fails. The deliveries to the other hosts still finish
    /// and remove their sidecars, and the error names each failed host.
    #[tokio::test]
    async fn a_failed_host_does_not_stop_the_other_deliveries() {
        let ops = crate::docker_ops::FakeDockerOps::new();
        has_pushed_image(&ops, "hc-ok");
        let hosts = ["bad-1", "h1", "bad-2", "h2"];
        let err = ship_images(
            &ops,
            &OneHostFails,
            &one_image(&hosts),
            Transport::Unregistry,
            &|_| (),
        )
        .await
        .unwrap_err();
        let msg = format!("{err:#}");
        assert!(
            msg.contains("hc-ok:v1 did not ship to bad-1, bad-2"),
            "{msg}"
        );
        assert!(msg.contains("refused"), "{msg}");
        let removed: Vec<String> = ops
            .calls()
            .into_iter()
            .filter_map(|c| match c {
                crate::docker_ops::RecordedCall::ForceRemoveContainer(_, name) => Some(name),
                _ => None,
            })
            .collect();
        assert_eq!(removed, ["sidecar-h1", "sidecar-h2"]);
    }

    /// The check after the push fails (the daemon does not answer).
    /// Auto ships with tarball and names the cause; explicit unregistry
    /// returns the error.
    #[tokio::test]
    async fn a_failed_check_after_the_push_falls_back_on_auto_only() {
        for strict in [false, true] {
            let ops = crate::docker_ops::FakeDockerOps::new();
            ops.fail_host("h1");
            let ship = RecordingShipper::default();
            let result = deliver_image(
                &ship,
                Route::Unregistry { strict },
                &ops,
                &remote("h1"),
                "hc-ok",
                "v1",
                &ProgressBar::hidden(),
                Box::new(|_| ()),
            )
            .await;
            if strict {
                let msg = format!("{:#}", result.unwrap_err());
                assert!(msg.contains("check hc-ok:v1 on h1 after push"), "{msg}");
                assert!(msg.contains("is down"), "{msg}");
                assert_eq!(ship.shipped(), [("unregistry", "h1".into())]);
            } else {
                let delivery = result.unwrap();
                let Delivery::TarballFallback { reason } = delivery else {
                    panic!("expected a tarball fallback, got {delivery:?}");
                };
                assert!(reason.contains("could not check"), "{reason}");
                assert_eq!(
                    ship.shipped(),
                    [("unregistry", "h1".into()), ("tarball", "h1".into())]
                );
            }
        }
    }

    /// The image is the pushed one if its ID is the manifest digest
    /// (containerd image store) or the config digest (the same content
    /// in the classic image store).
    #[tokio::test]
    async fn unregistry_push_with_the_pushed_image_is_done() {
        for id in [pushed().manifest, pushed().config] {
            let ops = crate::docker_ops::FakeDockerOps::new();
            ops.set_image_id("hc-ok", "v1", &id);
            let ship = RecordingShipper::default();
            let delivery = deliver_image(
                &ship,
                Route::Unregistry { strict: true },
                &ops,
                &remote("h1"),
                "hc-ok",
                "v1",
                &ProgressBar::hidden(),
                Box::new(|_| ()),
            )
            .await
            .unwrap();
            assert_eq!(delivery, Delivery::Unregistry, "{id}");
        }
    }

    fn sidecar(name: &str, created: Option<i64>) -> crate::docker_ops::ContainerInfo {
        crate::docker_ops::ContainerInfo {
            host: "h1".into(),
            name: name.into(),
            image: String::new(),
            state: "running".into(),
            status_text: String::new(),
            created_unix: created,
            yoink_service: None,
            yoink_version: None,
            yoink_spec_hash: None,
            yoink_deployed_by: None,
            yoink_deployed_at: None,
            networks: Vec::new(),
            other_labels: BTreeMap::new(),
        }
    }

    fn sweep_host() -> Host {
        Host {
            address: "h1".into(),
            user: "root".into(),
            port: None,
        }
    }

    fn removed(ops: &crate::docker_ops::FakeDockerOps) -> Vec<String> {
        ops.calls()
            .into_iter()
            .filter_map(|c| match c {
                crate::docker_ops::RecordedCall::ForceRemoveContainer(_, name) => Some(name),
                _ => None,
            })
            .collect()
    }

    /// The sweep runs before the deploy lock. It used to remove every
    /// unregistry sidecar on the host, also the one of a concurrent
    /// operator in the middle of a push. Now only old sidecars go.
    #[tokio::test]
    async fn sweep_keeps_young_sidecars() {
        let now = 1_000_000;
        let ops = crate::docker_ops::FakeDockerOps::new();
        ops.push_host_time(Ok(now));
        ops.push_list_containers(Ok(vec![
            sidecar(
                "yoink-unregistry-old",
                Some(now - LEAKED_SIDECAR_MIN_AGE_SECS),
            ),
            sidecar("yoink-unregistry-busy", Some(now - 30)),
            sidecar("yoink-unregistry-unknown", None),
        ]));
        ops.push_force_remove(Ok(()));
        sweep_leaked_sidecars(&ops, &sweep_host()).await;
        assert_eq!(removed(&ops), ["yoink-unregistry-old"]);
    }

    /// The sweep compared the `Created` time of the host with the clock
    /// of the operator. With the host two hours behind the operator, it
    /// removed the sidecar of a push that had just started. With the
    /// host two hours ahead, it kept a sidecar that leaked 90 minutes
    /// ago. The sweep now uses the clock of the host.
    #[tokio::test]
    async fn sweep_uses_the_clock_of_the_host() {
        let operator_now = i64::try_from(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs(),
        )
        .unwrap();
        for skew in [-2 * 60 * 60, 2 * 60 * 60] {
            let host_now = operator_now + skew;
            let ops = crate::docker_ops::FakeDockerOps::new();
            ops.push_host_time(Ok(host_now));
            ops.push_list_containers(Ok(vec![
                sidecar("yoink-unregistry-busy", Some(host_now - 60)),
                sidecar("yoink-unregistry-leaked", Some(host_now - 90 * 60)),
            ]));
            ops.push_force_remove(Ok(()));
            sweep_leaked_sidecars(&ops, &sweep_host()).await;
            assert_eq!(removed(&ops), ["yoink-unregistry-leaked"], "skew {skew}");
            let clock_reads = ops
                .calls()
                .iter()
                .filter(|c| matches!(c, crate::docker_ops::RecordedCall::HostTime(_)))
                .count();
            assert_eq!(clock_reads, 1);
        }
    }

    /// Without the clock of the host, the sweep removes nothing.
    #[tokio::test]
    async fn sweep_without_the_host_clock_removes_nothing() {
        let ops = crate::docker_ops::FakeDockerOps::new();
        ops.push_host_time(Err(crate::docker_ops::DockerError::Invalid(
            "no SystemTime".into(),
        )));
        sweep_leaked_sidecars(&ops, &sweep_host()).await;
        assert!(removed(&ops).is_empty());
        assert!(!ops.calls().iter().any(|c| matches!(
            c,
            crate::docker_ops::RecordedCall::ListContainersByLabel(..)
        )));
    }
}
