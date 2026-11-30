//! Transports for `yoink up --no-registry`: how to ship a locally-built
//! image to a remote host without a registry in the middle.
//!
//! Two implementations:
//!
//! - [`Transport::Tarball`] — `docker save | docker load` over the
//!   existing bollard ssh transport. Whole image every time. No host
//!   dependencies. Lives in [`tarball`].
//! - [`Transport::Unregistry`] — spin up an ephemeral
//!   `ghcr.io/psviderski/unregistry` sidecar on the host, tunnel a
//!   local port to it, `docker push` over the registry protocol so
//!   only missing layers cross the wire. Lives in [`unregistry`].
//!
//! Unregistry writes into containerd's content store, so it only works
//! on a host whose Docker uses the containerd image store (the default
//! for new installs of Docker 29+). A daemon on the classic store
//! (`overlay2`, Docker 28 and earlier) cannot see the pushed image.
//!
//! [`Transport::Auto`] asks each host for its image store once per run.
//! It uses tarball on a classic store host. Elsewhere it tries
//! unregistry, checks that Docker on the host can see the image, and
//! falls back to tarball with a single warning line if any step fails
//! (image pull blocked, ssh forward refused, image not visible, etc.).
//! Hard `--transport=unregistry` errors out instead, and refuses a
//! classic store host before any push.

pub mod oci_push;
pub mod tarball;
pub mod unregistry;

/// Transport selection for the `--no-registry` image-delivery step.
/// Mirrors the CLI's `TransportMode` (which carries the clap value-enum
/// derive) so the binary surface stays at the binary boundary.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Transport {
    /// Tarball on a classic image store host. Elsewhere try unregistry
    /// first; fall back to tarball with a warning if any unregistry
    /// step fails or Docker cannot see the pushed image.
    #[default]
    Auto,
    /// Push to an ephemeral unregistry sidecar via SSH-tunnelled port.
    /// Hard error on setup failure.
    Unregistry,
    /// Stream the whole image as a tarball into the host's docker
    /// daemon via `POST /images/load`.
    Tarball,
}
