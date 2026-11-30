//! Multi-service yoink config. One TOML file describes the full set of
//! services to run on a fleet of hosts, plus optional pre-deploy hooks.
//! The unified model — every service goes through the same reconcile
//! loop; the differences are config knobs (healthcheck or not, ports
//! published or not, etc.) rather than service kinds.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use serde::Deserialize;
use thiserror::Error;

use crate::base::host::{Host, split_address_port};
use crate::base::run_args;

mod proxy;

pub use proxy::{
    ADMIN_HOST, ADMIN_NETWORK, ADMIN_RELAY_NAME, ADMIN_RELAY_PORT, ADMIN_SOCKET,
    CADDY_CONFIG_VOLUME, INGRESS_NETWORK, LEGACY_ADMIN_PORT, PROXY_SERVICE_NAME, admin_block,
};

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("read config {path}: {error}")]
    Read { path: String, error: std::io::Error },
    #[error("parse config: {0}")]
    Parse(#[from] yaml_serde::Error),
    #[error("invalid config: {0}")]
    Invalid(String),
    /// A `--host` value names no declared host. Not a config error:
    /// the config is fine, the flag is wrong.
    ///
    /// `unresolved` are the `address_secret` keys of sealed hosts whose
    /// address is still blank: the `--host` can be one of them.
    #[error(
        "unknown --host {address:?}; {}{}",
        known_hosts_hint(.known),
        unresolved_hosts_hint(.unresolved)
    )]
    UnknownHost {
        address: String,
        known: Vec<String>,
        unresolved: Vec<String>,
    },
    #[error("invalid include glob {pattern:?}: {error}")]
    GlobPattern {
        pattern: String,
        error: glob::PatternError,
    },
    #[error("error walking include glob {pattern:?}: {error}")]
    GlobWalk {
        pattern: String,
        error: glob::GlobError,
    },
    #[error("env var ${{{name}}} referenced in config is not set")]
    EnvVarUnset { name: String },
    #[error(
        "malformed env var reference near {context:?} — expected `${{NAME}}` with NAME = [A-Za-z_][A-Za-z0-9_]*"
    )]
    EnvVarSyntax { context: String },
}

fn unresolved_hosts_hint(unresolved: &[String]) -> String {
    if unresolved.is_empty() {
        return String::new();
    }
    format!(
        ". yoink could not resolve the sealed address of {}: the secrets bundle did not load, \
         or it does not have the key",
        unresolved
            .iter()
            .map(|key| format!("<address_secret: {key}>"))
            .collect::<Vec<_>>()
            .join(", ")
    )
}

fn known_hosts_hint(known: &[String]) -> String {
    if known.is_empty() {
        "no hosts declared".to_string()
    } else {
        format!("known: {}", known.join(", "))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// Optional banner text rendered in the TUI's top chrome on every
    /// view. Use it to mark a config — typically `"PRODUCTION — TREAD
    /// CAREFULLY"` — so an operator can't miss what they're pointed at.
    /// Free-form: anything goes, but keep it short (the chrome reserves
    /// a single line).
    #[serde(default)]
    pub slug: Option<String>,
    #[serde(default)]
    pub deploy: DeployDefaults,
    #[serde(default)]
    pub hosts: Vec<HostConfig>,
    #[serde(default)]
    pub secrets: Option<SecretsConfig>,
    #[serde(default)]
    pub services: Vec<ServiceConfig>,
    /// Optional registry credentials. When set, yoink resolves the named
    /// secrets from the configured `secrets:` provider and passes them
    /// to docker as `X-Registry-Auth` on each pull of an image from
    /// `registry.server`. Pulls from other registries are anonymous.
    /// Without this, only public registries (or hosts with cached
    /// `docker login` creds) will pull successfully.
    #[serde(default)]
    pub registry: Option<RegistryConfig>,
    /// Credentials for several registries: a list of the same shape as
    /// `registry:`. Each pull uses the entry whose `server` hosts the
    /// image. Mutually exclusive with `registry:`, which is equivalent
    /// to a one-entry list. Read both through
    /// [`Config::configured_registries`].
    #[serde(default)]
    pub registries: Vec<RegistryConfig>,
    /// Optional reverse-proxy config. The proxy is auto-enabled when
    /// any service declares `domain:`; this block only needs to be set
    /// when overriding defaults (e.g. to set `email:` for ACME or to
    /// pin a custom Caddy image with plugins). See [`ProxyConfig`].
    #[serde(default)]
    pub proxy: Option<ProxyConfig>,
    /// Glob patterns (relative to this file's directory) of additional
    /// config fragments to load. Each fragment may declare `services`,
    /// `hooks.pre_deploy` and `hooks.post_deploy`; everything else (`hosts`, `secrets`,
    /// `deploy.network`) stays in the main file. Lets you put one
    /// service per file under `services/*.yaml` while keeping a single
    /// shared network and host fleet.
    #[serde(default)]
    pub include: Vec<String>,
    /// Directory the config was loaded from. Used as the base for
    /// resolving relative paths (e.g. `service.run.files` entries).
    /// Skipped during serde — populated only by `load_from_path`.
    #[serde(default, skip)]
    pub config_dir: Option<std::path::PathBuf>,
    #[serde(default)]
    pub hooks: HookConfig,
    /// Outbound HTTP notifications fired on run-level deploy events.
    /// Operator-side, best-effort: a failed webhook never aborts the
    /// run, only records a `WebhookFired { ok: false }` audit event.
    #[serde(default)]
    pub webhooks: Vec<WebhookSpec>,
}

/// Defaults that apply across every service. A service can override most
/// of these in its own block.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeployDefaults {
    /// Docker networks the deploy declares. Every name a service
    /// references in its own `networks:` list must appear here.
    /// At least one entry required. When the `deploy:` block omits
    /// it, the default is the same as without a `deploy:` block.
    #[serde(default = "default_networks")]
    pub networks: Vec<String>,
    /// Deprecated: no code reads it. Kept in the schema so that a
    /// config that sets it still loads. Config load warns when it is
    /// set, see [`Config::deprecated_key_warnings`].
    #[serde(default)]
    pub strategy: Option<Strategy>,
    /// Deprecated, like [`Self::strategy`].
    #[serde(default)]
    pub on_failure: Option<OnFailure>,
    /// How many stopped generations of each service `yoink prune`
    /// keeps on each host, newest first, as rollback targets. 0 makes
    /// prune remove all stopped containers. At most
    /// [`MAX_KEEP_GENERATIONS`].
    #[serde(default = "default_keep_generations")]
    pub keep_generations: u8,
}

/// The upper bound of `deploy.keep_generations` and `yoink prune --keep`.
pub const MAX_KEEP_GENERATIONS: u8 = 20;

/// The size limit of a `maintenance_page:` file. The page goes inline
/// into each Caddy config push.
pub const MAX_MAINTENANCE_PAGE_BYTES: usize = 256 * 1024;

impl Default for DeployDefaults {
    fn default() -> Self {
        Self {
            networks: default_networks(),
            strategy: None,
            on_failure: None,
            keep_generations: default_keep_generations(),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Strategy {
    #[default]
    Parallel,
    Rolling,
}

/// Value of `run.healthcheck:`. The deploy gate that does not come
/// from `healthcheck_path` or `healthcheck_cmd`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum HealthcheckMode {
    /// Wait for the Docker health status of the container (the
    /// HEALTHCHECK of the image) to become `healthy`.
    Docker,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OnFailure {
    #[default]
    Halt,
    Continue,
}

/// `Some(reason)` when `address` carries a `:port` suffix. ssh takes
/// the whole string as a hostname and fails with "Could not resolve
/// hostname", so config load rejects it and points at `port:`.
/// `sealed` is true for a value that came from `address_secret`: the
/// value stays out of the message, and the hint keeps the address
/// sealed instead of telling the operator to write `address:`.
fn address_port_error(address: &str, sealed: bool) -> Option<String> {
    match split_address_port(address) {
        Ok((_, Some(port))) if sealed => Some(format!(
            "includes a port, and ssh would read the whole string as a hostname. \
             Seal the value again without the port and set `port: {port}` \
             next to `address_secret:`"
        )),
        Ok((bare, Some(port))) => Some(format!(
            "includes a port, and ssh would read the whole string as a hostname. \
             Move the port into `port:` (`address: {bare}`, `port: {port}`)"
        )),
        Ok((_, None)) => None,
        Err(e) => Some(format!(
            "is not a valid address ({e}). Set the SSH port with `port:`"
        )),
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostConfig {
    /// Literal address (IP or hostname). Mutually exclusive with
    /// `address_secret`. Empty until populated either by the parsed
    /// YAML or by `Config::resolve_host_addresses` after the sealed
    /// bundle loads.
    #[serde(default)]
    pub address: String,
    /// Optional: name of a sealed-secret entry holding the host's
    /// address (IP or hostname). Resolved at config-load time after
    /// the secrets bundle is decrypted. Use this when the deploy
    /// config sits in a public repo and the host's address itself is
    /// sensitive (e.g. a Hetzner box with an exposed public IP that
    /// you front through Cloudflare). Mutually exclusive with the
    /// literal `address:` field — set exactly one.
    #[serde(default)]
    pub address_secret: Option<String>,
    /// Optional: SSH port for this host. `None` leaves the choice to
    /// ssh (the default 22, or a `Port` line in `~/.ssh/config`), so
    /// yoink emits no port flag. `address:` stays the host's identity
    /// and display label; the port is never part of it. Ignored for
    /// the `local` sentinel host.
    #[serde(default)]
    pub port: Option<u16>,
    pub user: String,
    /// Optional: name of a sealed-secret entry holding an SSH private
    /// key (PEM format) to use when connecting to this host. When set,
    /// yoink loads the key into a per-process `ssh-agent` at deploy
    /// time, sets `SSH_AUTH_SOCK`, and bollard's spawned ssh client
    /// inherits the env. Lets you ship the deploy key with the repo
    /// (encrypted at rest in `secrets.age`) without requiring every
    /// operator to add the key to their personal ssh-agent.
    /// Use this when the operator's host doesn't already have key-based
    /// auth set up — fresh VPS with `root` user, throwaway hosts, etc.
    #[serde(default)]
    pub ssh_key_secret: Option<String>,
}

impl From<&HostConfig> for Host {
    fn from(h: &HostConfig) -> Self {
        Self {
            user: h.user.clone(),
            address: h.address.clone(),
            port: h.port,
        }
    }
}

/// Reverse-proxy config. The proxy itself is a yoink-managed Caddy
/// service (`name = "yoink-proxy"`, `kind = ServiceKind::Proxy`) that's
/// synthesized at config-load time when any service has `domain:` set.
/// This block tunes the synthesized service. All fields optional.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProxyConfig {
    /// Force the proxy on or off, regardless of whether any service
    /// has `domain:`. Default: implicit `true` when any service
    /// declares `domain:`, else `false`.
    #[serde(default)]
    pub enabled: Option<bool>,
    /// Email address for Let's Encrypt ACME registration. Required
    /// when any service uses `tls: auto` (which is the default for
    /// services with `domain:`). Unused when `proxy.tls.cert_secret`
    /// is set — yoink doesn't ACME on top of an inline cert.
    #[serde(default)]
    pub email: Option<String>,
    /// Caddy image. Override to use an `xcaddy`-built image with
    /// plugins (e.g. `caddy-storage-redis` for multi-host certs,
    /// `caddy-ratelimit`, `caddy-l4`). Default `caddy:2`.
    #[serde(default)]
    pub image: Option<String>,
    /// Named Docker volume for ACME state, certs, and OCSP staples.
    /// Persisted across proxy restarts. Default `yoink_caddy_data`.
    #[serde(default)]
    pub cert_volume: Option<String>,
    /// Host IP to bind `:80` and `:443` to. Default unset → bind
    /// to all interfaces (`0.0.0.0`). Common use: bind to a
    /// Tailscale IP so the proxy is reachable only over the
    /// tailnet (`bind: 100.10.0.1`), or to `127.0.0.1` for local
    /// dev where the proxy fronts a tunneled cloudflared session.
    /// An IPv6 address goes in brackets (`bind: "[::1]"`), as in a
    /// docker publish; config load rejects it without them.
    #[serde(default)]
    pub bind: Option<String>,
    /// Proxy-level TLS configuration. When set, every routed service
    /// inherits this cert (and optional client-auth) by default.
    /// Per-service `tls_cert_secret:` / `tls_key_secret:` overrides
    /// for the rare different-cert-per-service case.
    ///
    /// The common shape (one wildcard cert covers everything):
    /// ```yaml
    /// proxy:
    ///   tls:
    ///     cert_secret: CF_ORIGIN_CERT
    ///     key_secret:  CF_ORIGIN_KEY
    ///     client_auth:
    ///       mode: require_and_verify
    ///       trust_pool_secret: CF_ORIGIN_PULL_CA
    /// ```
    #[serde(default)]
    pub tls: Option<ProxyTls>,
    /// Compile a custom caddy binary on each proxy host using xcaddy,
    /// baking in the listed plugins (rate-limit, l4, redis-storage,
    /// caddy-dns/*, etc.). Mutually exclusive with `image:` — pick one.
    /// See `XcaddyConfig` for shape.
    #[serde(default)]
    pub xcaddy: Option<XcaddyConfig>,
    /// Top-level Caddy JSON config snippet, deep-merged into the
    /// rendered config before `/load`. Escape hatch for global
    /// settings yoink doesn't model as typed fields:
    /// - `apps.http.servers.srv0.trusted_proxies` /
    ///   `client_ip_headers` to read the real client IP from
    ///   `CF-Connecting-IP` (paired with the
    ///   `WeidiDeng/caddy-cloudflare-ip` plugin).
    /// - `storage` for shared ACME state (e.g. `caddy-storage-redis`).
    /// - `apps.cache` for `caddy-storage-redis`-backed
    ///   `cache-handler` configuration.
    /// - `apps.crowdsec` / `apps.coraza` global app blocks.
    ///
    /// The string is parsed as JSON; merge is recursive on objects
    /// (user-supplied keys win on conflict, base values are preserved
    /// at non-overlapping keys). Validation rejects non-object JSON.
    #[serde(default)]
    pub config_extra: Option<String>,
    /// Caddy handlers to run for **every** request before any
    /// service-specific route matches. Yoink wraps the per-service
    /// routes in a `subroute` handler so the global handlers form a
    /// single shared middleware chain — the natural place for
    /// proxy-wide concerns:
    ///
    /// - `CrowdSec` bouncer (deny based on IP decisions before the
    ///   request hits app-level handlers).
    /// - Coraza WAF / OWASP CRS (signature-based payload inspection
    ///   on every request, not just the ones a particular service
    ///   opts into).
    /// - Global rate limiting that should apply to all hostnames.
    ///
    /// Each entry is a JSON snippet: a single handler object
    /// (`{"handler": "crowdsec", ...}`), a route object (`{"match":
    /// ..., "handle": ...}` — same as `caddy_extra_json`'s convenience
    /// shape), or an array mixing the two. Validated as JSON at
    /// config-load time; Caddy itself catches semantic errors at
    /// `/load`.
    #[serde(default)]
    pub global_handlers: Vec<String>,
    /// Same shape as `global_handlers:`, but the listed handlers run
    /// **after** the matched service route's handlers (and after any
    /// per-service `caddy_extra_json:`). Use this slot when a global
    /// concern needs to *follow* per-service logic — e.g. a fleet-wide
    /// audit-log handler that runs after per-service auth has tagged
    /// the request, or a global response-rewrite that runs after the
    /// upstream has produced its response.
    ///
    /// Wire ordering inside the wrapper route is `pre_handlers...,
    /// subroute(per-service routes), post_handlers...`. Yoink wraps
    /// once when either list is non-empty.
    #[serde(default)]
    pub global_handlers_after: Vec<String>,
}

/// Build inputs for an on-host xcaddy compile. The resulting image is
/// tagged locally as `yoink-caddy:<short-hash>` where the hash is
/// derived from these fields, so identical inputs across runs short-
/// circuit via `image_present` and skip the rebuild.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct XcaddyConfig {
    /// Caddy modules to bake in. Bare module path (`github.com/foo/bar`)
    /// or pinned (`github.com/foo/bar@v1.2.3`) — same syntax as
    /// `xcaddy build --with`. Sorted alphabetically before hashing /
    /// rendering so order in the config file doesn't change the tag.
    pub plugins: Vec<String>,
    /// Caddy version to compile (positional arg to `xcaddy build`).
    /// Default `2` — matches the upstream `caddy:2` floating tag.
    #[serde(default)]
    pub caddy_version: Option<String>,
    /// Runtime image used as the second stage of the build (`FROM ...`
    /// at the bottom of the Dockerfile). Default `caddy:2`.
    #[serde(default)]
    pub base_image: Option<String>,
    /// Builder image carrying xcaddy + Go toolchain. Default
    /// `caddy:2-builder`. Pin to `caddy:<ver>-builder` to also pin the
    /// xcaddy CLI version.
    #[serde(default)]
    pub builder_image: Option<String>,
    /// Environment variables exported into the builder stage before
    /// `xcaddy build` runs. Useful for `GOPRIVATE`, `GOPROXY`,
    /// `GOSUMDB`, `NETRC` overrides when fetching private Go modules.
    /// Sorted by key before hashing so map insertion order doesn't
    /// change the resulting image tag.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Go-module replace directives forwarded to xcaddy as `--replace
    /// <entry>`. Each entry is the raw form xcaddy expects (e.g.
    /// `github.com/foo/bar=github.com/me/bar-fork@v1.0.0`). Useful for
    /// pinning a transitive dependency or running a forked plugin
    /// before upstream merges your fix. Sorted alphabetically before
    /// hashing / rendering.
    #[serde(default)]
    pub replace: Vec<String>,
}

/// Proxy-level TLS. When `cert_secret` + `key_secret` are set, ACME
/// is implicitly off and a `:80 → :443` redirect is auto-emitted by
/// the renderer.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProxyTls {
    /// Sealed-secret name holding the PEM cert (full chain). Inlined
    /// into the rendered Caddy JSON at deploy time. When set, every
    /// routed service uses this cert unless it overrides via
    /// per-service `tls_cert_secret:`.
    pub cert_secret: String,
    /// Sealed-secret name holding the PEM private key matching
    /// `cert_secret`.
    pub key_secret: String,
    /// Optional client-certificate authentication (mTLS). Required
    /// for setups like Cloudflare origin-pull where the proxy
    /// rejects requests that don't present a Cloudflare-signed
    /// client cert.
    #[serde(default)]
    pub client_auth: Option<ClientAuth>,
}

/// Client-certificate auth (mTLS) for proxy-level TLS. The trust
/// pool is sealed-secret content, inlined into rendered JSON — no
/// host-filesystem dependency.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClientAuth {
    /// Caddy `client_authentication.mode`. Default
    /// `require_and_verify` (the strict choice; `require` skips
    /// CA verification, `verify_if_given` is opt-in).
    #[serde(default = "default_client_auth_mode")]
    pub mode: ClientAuthMode,
    /// Sealed-secret name holding the trust-pool CA chain (PEM).
    /// Common case: Cloudflare's origin-pull CA bundle.
    pub trust_pool_secret: String,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClientAuthMode {
    Request,
    Require,
    VerifyIfGiven,
    #[default]
    RequireAndVerify,
}

impl ClientAuthMode {
    /// String form Caddy expects in JSON
    /// (`client_authentication.mode`).
    #[must_use]
    pub fn as_caddy(self) -> &'static str {
        match self {
            Self::Request => "request",
            Self::Require => "require",
            Self::VerifyIfGiven => "verify_if_given",
            Self::RequireAndVerify => "require_and_verify",
        }
    }
}

fn default_client_auth_mode() -> ClientAuthMode {
    ClientAuthMode::RequireAndVerify
}

/// Default proxy image when neither `proxy.image:` nor `proxy.xcaddy:`
/// is set, and the default runtime stage of an xcaddy build. Floating
/// upstream tag — bumps automatically when caddy ships a new release.
pub const CADDY_DEFAULT_IMAGE: &str = "caddy:2";

/// Default xcaddy builder image (carries the xcaddy CLI + Go toolchain).
pub const CADDY_DEFAULT_BUILDER_IMAGE: &str = "caddy:2-builder";

impl ProxyConfig {
    /// Resolve the Caddy image, applying the default. When `xcaddy:` is
    /// set, returns the content-addressed local tag the builder will
    /// produce (`yoink-caddy:<hash>`); otherwise the user's `image:`
    /// override or `caddy:2`.
    #[must_use]
    pub fn resolved_image(&self) -> String {
        if let Some(x) = &self.xcaddy {
            return x.resolved_local_tag();
        }
        self.image
            .clone()
            .unwrap_or_else(|| CADDY_DEFAULT_IMAGE.to_string())
    }

    /// Resolve the cert volume name, applying the default.
    #[must_use]
    pub fn resolved_cert_volume(&self) -> String {
        self.cert_volume
            .clone()
            .unwrap_or_else(|| "yoink_caddy_data".to_string())
    }
}

impl XcaddyConfig {
    #[must_use]
    pub fn resolved_base_image(&self) -> &str {
        self.base_image.as_deref().unwrap_or(CADDY_DEFAULT_IMAGE)
    }

    #[must_use]
    pub fn resolved_builder_image(&self) -> &str {
        self.builder_image
            .as_deref()
            .unwrap_or(CADDY_DEFAULT_BUILDER_IMAGE)
    }

    /// Plugins, alphabetized. Both the rendered Dockerfile and the
    /// `hash()` input use this so order in the config file is irrelevant.
    #[must_use]
    pub fn sorted_plugins(&self) -> Vec<String> {
        let mut v = self.plugins.clone();
        v.sort();
        v
    }

    /// `replace` entries, alphabetized. Same rationale as `sorted_plugins`.
    #[must_use]
    pub fn sorted_replace(&self) -> Vec<String> {
        let mut v = self.replace.clone();
        v.sort();
        v
    }

    /// 16-hex-char content hash over every field that affects the
    /// resulting binary: `(caddy_version, base_image, builder_image,
    /// sorted_plugins, sorted_env, sorted_replace)`. Inputs are joined
    /// with `\n` separators so distinct field orderings can't alias.
    /// `caddy_version` hashes as the empty string when unset, matching
    /// the Dockerfile renderer (which omits the positional arg →
    /// xcaddy uses caddy's latest tagged release).
    #[must_use]
    pub fn hash(&self) -> String {
        let mut input = String::new();
        input.push_str(self.caddy_version.as_deref().unwrap_or(""));
        input.push('\n');
        input.push_str(self.resolved_base_image());
        input.push('\n');
        input.push_str(self.resolved_builder_image());
        input.push('\n');
        for p in self.sorted_plugins() {
            input.push_str(&p);
            input.push('\n');
        }
        // `BTreeMap` iteration is already key-sorted, so the encoding
        // is stable without an extra sort step.
        for (k, v) in &self.env {
            input.push_str(k);
            input.push('=');
            input.push_str(v);
            input.push('\n');
        }
        for r in self.sorted_replace() {
            input.push_str(&r);
            input.push('\n');
        }
        crate::base::hash::short_sha256(&input)
    }

    /// `yoink-caddy:<hash>` — the local tag produced by
    /// `proxy::xcaddy::ensure_xcaddy_image` and consumed by
    /// `ProxyConfig::resolved_image`.
    #[must_use]
    pub fn resolved_local_tag(&self) -> String {
        format!("yoink-caddy:{}", self.hash())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RegistryConfig {
    /// Hostname of the registry (e.g. `4db05qgnlk.registry.depot.dev`).
    pub server: String,
    /// Secret key that holds the registry username. Resolved against
    /// the configured `secrets:` provider at deploy time.
    pub username_secret: String,
    /// Secret key that holds the registry password / API token.
    pub password_secret: String,
}

/// Named recipe for "what env shape does one downstream tool expect."
/// Stored on `SecretsConfig::Age.profiles` as `name -> profile`,
/// referenced by `yoink secrets env --profile <NAME>` and by
/// `hooks.pre_deploy[].secrets_profile`. The profile composes three
/// independent bits:
///
/// - `include`: allowlist of bundle keys that the consumer cares
///   about. Empty means "everything." A listed key that's missing
///   from the sealed bundle is a hard error at resolve time —
///   loud-fail beats silently feeding empty creds to terraform.
/// - `rename`: `bundle_key -> env_var_name` map for adapting the
///   bundle's natural names to the downstream tool's expected names
///   (e.g. `TFSTATE_B2_KEY_ID -> AWS_ACCESS_KEY_ID`). Renames apply
///   after `include`. Keys not in the map keep their original name.
/// - `unset`: env vars to clear in the importing shell *before* the
///   exports land. Solves the "devbox `init_hook` leaks runtime
///   `B2_ENDPOINT` and the b2 SDK underneath the terraform provider
///   mis-routes auth" class of issue. Operator-shell-only — a hook
///   container has no parent env to clear, so referencing an `unset`
///   profile from a hook is rejected at config-load time.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SecretsProfile {
    #[serde(default)]
    pub include: Vec<String>,
    #[serde(default)]
    pub rename: BTreeMap<String, String>,
    #[serde(default)]
    pub unset: Vec<String>,
}

/// Secrets provider config. The default, batteries-included shape is
/// `age` — a single sealed file (`secrets.age` next to `yoink.yaml`)
/// committed to the repo, decrypted at deploy time with one key
/// `age` is the batteries-included path: a single `secrets.age` file
/// in the repo, decrypted with one identity sourced from
/// `YOINK_AGE_KEY` / `YOINK_AGE_KEY_FILE` / `~/.config/yoink/age.key`
/// (the operator typically pipes the private key into a third-party
/// secret store and exposes it as an env var at deploy time).
///
/// `command` is the bring-your-own-tool path: yoink runs the
/// configured command and reads the resulting bundle from stdout.
/// Auto-detects between dotenv (`KEY=value\n`) and JSON
/// (`{"K":"V"}`) based on the first non-whitespace byte. Lets
/// operators wire up 1Password (`op inject`), Doppler (`doppler
/// secrets download --format env`), `HashiCorp` Vault (`vault kv
/// get -format=json`), AWS Secrets Manager, the Infisical CLI, etc.
/// without yoink growing first-party integrations for each.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(tag = "provider", rename_all = "lowercase", deny_unknown_fields)]
pub enum SecretsConfig {
    /// Sealed dotenv file, encrypted with [age](https://age-encryption.org).
    Age {
        /// Path to the sealed file relative to the config file's
        /// directory. Defaults to `secrets.age` when unset.
        #[serde(default)]
        file: Option<String>,
        /// Recipients to seal *new* writes against (used by
        /// `yoink secrets edit / seal`). Each entry is an age public
        /// key (`age1...`). Decryption only needs one matching identity.
        #[serde(default)]
        recipients: Vec<String>,
        /// Named env-shape recipes for downstream consumers (Terraform
        /// state-backend creds, provider tokens, …). Each profile
        /// captures which keys from the bundle a tool wants and what
        /// to rename them to. Consumed by `yoink secrets env --profile
        /// <NAME>` and by `hooks.pre_deploy[].secrets_profile`.
        #[serde(default)]
        profiles: BTreeMap<String, SecretsProfile>,
    },
    /// External CLI provider. yoink invokes `command`, captures
    /// stdout, and parses it as a secrets bundle. Format is
    /// auto-detected unless explicitly set.
    Command {
        /// Argv to spawn. First element is the binary, the rest are
        /// arguments. Spawned without a shell, so users can't (and
        /// shouldn't) embed pipes or env-var expansion in a string —
        /// quote-and-split is on the operator.
        command: Vec<String>,
        /// Override the bundle format. `auto` (default) inspects the
        /// first non-whitespace byte: `{` → JSON, anything else →
        /// dotenv. Set explicitly when the auto-detect could trip on
        /// values that legitimately start with `{`.
        #[serde(default)]
        format: SecretsFormat,
    },
}

/// On-the-wire bundle shape from a `provider: command`. `Auto` (the
/// default) inspects the first non-whitespace byte of stdout.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SecretsFormat {
    #[default]
    Auto,
    Dotenv,
    Json,
}

/// Local build instructions for a service. Powers `yoink build`
/// (and the `yoink up --no-registry` "deploy without a registry" path).
/// Resolves all paths relative to the loaded config file's directory
/// — same convention as `service.run.files` and `include:` globs.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BuildConfig {
    /// Build context directory passed to `docker build`. Default `.`.
    #[serde(default = "default_build_context")]
    pub context: String,
    /// Path to the Dockerfile relative to `context`. Default
    /// `Dockerfile` (docker's own default).
    #[serde(default)]
    pub dockerfile: Option<String>,
    /// `--build-arg KEY=VALUE` pairs.
    #[serde(default)]
    pub args: BTreeMap<String, String>,
    /// `--target` for multi-stage builds.
    #[serde(default)]
    pub target: Option<String>,
    /// Extra `docker build` flags to forward verbatim, inserted
    /// before the context arg. Escape hatch for flags yoink doesn't
    /// model directly (e.g. `--platform`, `--secret`, `--ssh`).
    #[serde(default)]
    pub extra_args: Vec<String>,
}

fn default_build_context() -> String {
    ".".to_string()
}

fn default_hsts() -> bool {
    true
}

/// Discriminator for special-purpose services. Most services are
/// regular app workloads (`None`); the only variant today is `Proxy`
/// for the implicit `_proxy` service yoink synthesizes when any
/// service declares `domain:`. Only yoink sets it; it is not a YAML key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServiceKind {
    Proxy,
}

/// Docker restart policy. Mirrors the four values docker accepts on
/// `--restart`. Validated at config-load time (rather than at
/// container-create) so a typo in `restart:` fails parse instead of
/// the first deploy.
///
/// YAML scalar mapping is kebab-case (`unless-stopped`, `on-failure`).
/// **`no`** is a YAML boolean false unless quoted — write it as
/// `restart: 'no'` if you really need it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RestartPolicy {
    No,
    Always,
    #[default]
    UnlessStopped,
    OnFailure,
}

impl RestartPolicy {
    /// Canonical wire form (matches `--restart` and the docker REST API).
    /// Used by the spec-hash compute so the hash is stable across the
    /// pre/post-enum-refactor cutover.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::No => "no",
            Self::Always => "always",
            Self::UnlessStopped => "unless-stopped",
            Self::OnFailure => "on-failure",
        }
    }
}

/// `domain:` accepts either a single hostname or a list — a service
/// can be reachable on multiple domain names (e.g. `api.example.com`
/// + `api.example.net`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(untagged)]
pub enum DomainSpec {
    Single(String),
    Many(Vec<String>),
}

impl DomainSpec {
    /// Flatten to a sorted list of hostnames. Used by the renderer.
    #[must_use]
    pub fn as_list(&self) -> Vec<String> {
        match self {
            Self::Single(s) => vec![s.clone()],
            Self::Many(v) => v.clone(),
        }
    }
}

/// TLS mode for a service's `domain:`. Default `Auto` (Let's Encrypt
/// via ACME). `Off` serves on `:80` only. `Cert` uses an inline
/// certificate sourced from `tls_cert_secret` + `tls_key_secret` in
/// the sealed-secrets bundle (e.g. Cloudflare Origin Certificates).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TlsMode {
    #[default]
    Auto,
    Off,
    Cert,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServiceConfig {
    pub name: String,
    pub image: String,
    /// Human-readable summary of what this service does. Written to every
    /// container as `org.opencontainers.image.description` (the OCI standard
    /// label key) so the TUI can surface it for both yoink-deployed and
    /// 3rd-party OCI-compliant containers via a single label lookup.
    #[serde(default)]
    pub description: Option<String>,
    /// Special-purpose service marker. Set automatically on the
    /// implicit `_proxy` service. It is not a YAML key: a user service
    /// with `kind: proxy` would skip the `yoink-proxy-admin` network check
    /// and could join that network. `deny_unknown_fields` refuses it.
    #[serde(skip_deserializing)]
    pub kind: Option<ServiceKind>,
    /// Local-build instructions. When set, `yoink build [<service>]`
    /// runs `docker build` against this context, tagging the result
    /// as `<image>:<tag>`. Pairs with `yoink up --no-registry` for the
    /// "edit Dockerfile, deploy directly to host" loop.
    #[serde(default)]
    pub build: Option<BuildConfig>,
    /// Image tag, OR a content digest `sha256:<hex>` for digest-pinned
    /// deploys. Optional: when omitted from the config the operator
    /// MUST pass `--tag <name>=<value>` (or per-service `--service x
    /// --tag <value>`) at deploy time. Useful for code-versioned
    /// services (api, web) where the right answer is "whatever CI
    /// just built" and a hard-coded tag in the file rots immediately.
    /// Stable infrastructure (caddy, redis, etc.) keeps a literal
    /// tag here so `task yoink:up` works without arguments.
    ///
    /// Operators may also write the digest inline as
    /// `image: repo@sha256:<hex>`; `Config::load_from_path` normalizes
    /// that into separate `image` (repo) + `tag` (`sha256:<hex>`)
    /// fields so the runtime never sees the combined form.
    #[serde(default)]
    pub tag: Option<String>,
    /// Restrict to a subset of `[[hosts]]`. None = every configured host.
    #[serde(default)]
    pub hosts: Option<Vec<String>>,
    /// Literal env vars baked into the container.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Names of secret keys to fetch from the configured `[secrets]`
    /// provider and inject as env vars at deploy time. Each entry is
    /// the same string for the secret key and the env var name.
    #[serde(default)]
    pub secrets: Vec<String>,
    /// Inject a secret under a *different* env var name. Map of
    /// `env_var_name -> secret_key`. Useful when the upstream secret
    /// store names a value one way (e.g. `AUTH_DATABASE_MIGRATE_URL`)
    /// but the running container expects another (e.g. `AUTH_DATABASE_URL`).
    #[serde(default)]
    pub env_from_secrets: BTreeMap<String, String>,
    /// Extra labels to apply to the container (in addition to the yoink
    /// management labels).
    #[serde(default)]
    pub labels: BTreeMap<String, String>,
    /// Service-scoped pre-deploy hooks. Fire just before this service
    /// is reconciled, regardless of how many hosts it runs on.
    /// Filtering by `--service` skips both the service and its hooks
    /// (so `yoink up --service api` does NOT run web's migrations).
    #[serde(default)]
    pub pre_deploy: Vec<HookSpec>,
    /// Service-scoped post-deploy hooks. Fire once, after the new
    /// replicas of this service are live on every one of its hosts
    /// (healthcheck passed, Caddy routed them, old replicas stopped).
    /// Run only when the run started new replicas of the service, the
    /// same rule as `pre_deploy`. A failure fails the run but does not
    /// roll the service back.
    #[serde(default)]
    pub post_deploy: Vec<HookSpec>,
    /// Other services this one needs deployed FIRST. Drives the per-
    /// service deploy order in `yoink up` (a topological sort over the
    /// graph). Most useful with per-service tier networks: a caller
    /// has to wait until the callee is on its shared network before
    /// its container can resolve the callee's name. Empty = no
    /// ordering constraint. Names must reference declared services;
    /// cycles are rejected at config load.
    #[serde(default)]
    pub depends_on: Vec<String>,
    /// Docker networks this service attaches to. When unset (the
    /// common single-network case), the service attaches to every
    /// network declared under `deploy.networks`. When set, must be
    /// a non-empty subset of `deploy.networks` — this is how the
    /// operator opts a service out of a network for tier
    /// isolation (e.g. caddy with `[frontend]` only, no db reach).
    #[serde(default)]
    pub networks: Option<Vec<String>>,
    /// Hostname(s) the reverse proxy should route to this service.
    /// Setting `domain:` on any service auto-enables the bundled Caddy
    /// proxy. The proxy gets the routes for `domain:` → `<container>:<run.port>`.
    /// Requires `run.port:` to be set.
    #[serde(default)]
    pub domain: Option<DomainSpec>,
    /// TLS mode for `domain:`. `auto` uses Let's Encrypt via ACME
    /// (the default); `off` serves on `:80` only; `cert` uses an
    /// inline certificate from `tls_cert_secret` + `tls_key_secret`.
    #[serde(default)]
    pub tls: TlsMode,
    /// Name of the sealed-secret entry holding a PEM certificate
    /// (full chain). Used when `tls: cert`. Pairs with
    /// `tls_key_secret`. Common case: Cloudflare Origin Certificates
    /// rotated quarterly into `secrets.age`.
    #[serde(default)]
    pub tls_cert_secret: Option<String>,
    /// Name of the sealed-secret entry holding the PEM private key
    /// matching `tls_cert_secret`. Used when `tls: cert`.
    #[serde(default)]
    pub tls_key_secret: Option<String>,
    /// Raw JSON merged into this service's Caddy site-block route as
    /// additional `handle` entries (rendered before the auto-generated
    /// `reverse_proxy` handler). Escape hatch for Caddy features yoink
    /// doesn't model — `forward_auth`, `rate_limit`, `headers`, etc.
    /// Accepts either a list of handlers (`[{"handler": "...", ...}]`)
    /// or a list of routes (`[{"match": ..., "handle": ...}]`); routes
    /// are auto-wrapped in a `subroute` handler so the operator never
    /// has to know about `subroute`. Yoink does not validate the
    /// contents — invalid handlers will fail at Caddy's `/load` step
    /// with the API's parse error surfaced verbatim.
    /// See <https://caddyserver.com/docs/json/apps/http/servers/routes/handle/>.
    #[serde(default)]
    pub caddy_extra_json: Option<String>,
    /// Like `caddy_extra_json:` but takes Caddyfile syntax — the
    /// friendlier shape Caddy's docs and ecosystem use:
    ///
    /// ```yaml
    /// caddy_extra_caddyfile: |
    ///   forward_auth authelia:9091 {
    ///     uri /api/verify?rd=https://auth.example.com
    ///     copy_headers Remote-User Remote-Groups Remote-Email
    ///   }
    /// ```
    ///
    /// Yoink shells out to `caddy adapt --adapter caddyfile` (in an
    /// ephemeral container) at render time to convert the snippet to
    /// JSON, then splices the resulting handlers into the route.
    /// Requires docker on the operator's machine. Cannot be combined
    /// with `caddy_extra_json:` on the same service — pick one shape.
    #[serde(default)]
    pub caddy_extra_caddyfile: Option<String>,
    /// Talk to the backend over HTTP/2 cleartext (`h2c`). Renders a
    /// `transport: { protocol: http, versions: [h2c] }` block on the
    /// auto-generated `reverse_proxy` handler. Required for native
    /// gRPC backends (Tonic, grpc-go, grpc-java) and for HTTP/2-only
    /// upstream apps. Doesn't affect what Caddy serves to clients —
    /// just how it dials the upstream.
    #[serde(default)]
    pub upstream_h2c: bool,
    /// One of the entries in `domain:` to treat as canonical. Yoink
    /// auto-renders a 308 redirect from every other entry to this one.
    /// Common pattern: `domain: [example.com, www.example.com]` +
    /// `canonical_domain: example.com` redirects www → apex.
    /// Must match exactly one of the strings in `domain:`.
    #[serde(default)]
    pub canonical_domain: Option<String>,
    /// Compress responses with gzip + zstd. Renders Caddy's `encode`
    /// handler before `reverse_proxy`. No-op when behind Cloudflare
    /// (the edge already compresses); useful for direct-origin
    /// deploys without a CDN in front.
    #[serde(default)]
    pub compression: bool,
    /// Emit the `Strict-Transport-Security` header on every response.
    /// **Default `true` for TLS sites** (`tls: auto` or `tls: cert`,
    /// or proxy-level inheritance). Universal best practice once
    /// you've committed to HTTPS — every modern browser pins the
    /// site to HTTPS-only after the first visit. Set to `false` for
    /// the rare case where you serve mixed HTTP/HTTPS or are
    /// migrating off the TLS path.
    #[serde(default = "default_hsts")]
    pub hsts: bool,
    /// Path-prefix routing. When set, this service's route only
    /// matches requests where the URL path starts with this prefix
    /// (Caddy `path` matcher; `*` is allowed at the end). Lets two
    /// services share a hostname:
    ///
    /// ```yaml
    /// services:
    ///   - name: api
    ///     domain: example.com
    ///     path_prefix: /api/*
    ///     run: { port: 8080 }
    ///   - name: web
    ///     domain: example.com   # same host
    ///     run: { port: 3000 }
    /// ```
    ///
    /// Yoink orders routes so path-constrained ones come before
    /// catch-all ones — first match wins, as Caddy does.
    #[serde(default)]
    pub path_prefix: Option<String>,
    /// HTML file that the proxy serves with status 503 while
    /// `yoink maintenance on` is in effect for this service. A path
    /// relative to the directory of the config file. Unset: a built-in
    /// page. Only for a service with `domain:`.
    #[serde(default)]
    pub maintenance_page: Option<String>,
    /// The content of `maintenance_page`, read at config load, see
    /// [`Config::load_maintenance_pages`].
    #[serde(skip_deserializing)]
    pub maintenance_page_html: Option<String>,
    pub run: ServiceRun,
}

impl ServiceConfig {
    /// The DNS alias that the service name gives each container of the
    /// service. `None` when the name contains a dot, for example
    /// `auth.example.com`: as an alias, the name would hide the public
    /// hostname from every container on the network. Such a service
    /// sets its alias in `run.options.network_aliases`.
    #[must_use]
    pub fn name_alias(&self) -> Option<&str> {
        (!self.name.contains('.')).then_some(self.name.as_str())
    }

    /// The service's own `(tls_cert_secret, tls_key_secret)`, when it
    /// sets both. A `tls: cert` service that sets neither uses the
    /// `proxy.tls` cert. Validation rejects a service that sets one.
    #[must_use]
    pub fn own_tls_cert(&self) -> Option<(&str, &str)> {
        Some((
            self.tls_cert_secret.as_deref()?,
            self.tls_key_secret.as_deref()?,
        ))
    }

    /// The networks this service will actually attach to — its
    /// declared list when set, else every network in `deploy.networks`.
    #[must_use]
    fn effective_networks(&self, deploy: &DeployDefaults) -> Vec<String> {
        self.networks
            .clone()
            .unwrap_or_else(|| deploy.networks.clone())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServiceRun {
    /// Application port the container listens on. Required when
    /// `healthcheck_path` is set (yoink uses it to build the probe URL).
    #[serde(default)]
    pub port: Option<u16>,
    /// HTTP path probed to confirm the new container is healthy. When
    /// it is not set and `port` is set, the deploy gate is a TCP
    /// connect to `port`. With no port and no other probe, the swap
    /// goes straight from start to stop-old. It is also the URI of the
    /// Caddy active health check (default `/`). With `healthcheck_cmd`
    /// or `healthcheck: docker`, it sets only that URI.
    #[serde(default)]
    pub healthcheck_path: Option<String>,
    /// Command (exec form) that yoink runs in the new container with
    /// `docker exec`. Exit code 0 is healthy. When set, no HTTP or TCP
    /// probe runs, and `port` is not necessary. `healthcheck_path`
    /// then sets only the Caddy active health URI. Not in the spec hash:
    /// it is a deploy-time gate, as `healthcheck_path` is.
    #[serde(default)]
    pub healthcheck_cmd: Option<Vec<String>>,
    /// `docker`: wait for the Docker health status of the new
    /// container (the image HEALTHCHECK) to become `healthy`. When set,
    /// no HTTP, TCP or command probe runs.
    #[serde(default)]
    pub healthcheck: Option<HealthcheckMode>,
    #[serde(default = "default_healthcheck_timeout", with = "humantime_serde")]
    pub healthcheck_timeout: Duration,
    /// Number of container replicas to run per host for this service.
    /// Default 1. Replicas share the same network alias so the embedded
    /// docker DNS returns multiple A records — caddy (or any other
    /// in-network client) sees them as a round-robin upstream pool.
    /// Replicas are mutually exclusive with `publish:` because host
    /// port bindings are exclusive at the kernel level.
    #[serde(default = "default_replicas")]
    pub replicas: u32,
    #[serde(default = "default_drain_timeout", with = "humantime_serde")]
    pub drain_timeout: Duration,

    #[serde(default)]
    pub entrypoint: Option<Vec<String>>,
    #[serde(default)]
    pub cmd: Vec<String>,

    #[serde(default)]
    pub options: RunOptions,
    /// docker-cli style port publishes: `"443:443"`, `"127.0.0.1:5050:80"`,
    /// `"8080:8080/tcp"`. Parsed at deploy time.
    #[serde(default)]
    pub publish: Vec<String>,
    /// docker-cli style bind mounts: `"/root/certs:/certs:ro"`,
    /// `"./config/Caddyfile:/etc/caddy/Caddyfile:ro"`. Host paths must
    /// already exist on the target host.
    #[serde(default)]
    pub binds: Vec<String>,
    /// docker-cli style named-volume mounts: `"caddy-data:/data"`.
    #[serde(default)]
    pub volumes: Vec<String>,
    /// Files to upload from the operator's machine to the target host
    /// before `docker create`, then bind-mount into the container.
    /// Format: `"local_path:container_path[:ro]"`. The mount is always
    /// read-only; `:rw` is rejected at validation.
    /// Local paths are resolved relative to the config file. The on-host
    /// staging path is content-addressed (a sha256 of the file) so
    /// concurrent deploys never overwrite each other and a config edit
    /// triggers a redeploy via the spec hash.
    #[serde(default)]
    pub files: Vec<String>,
}

impl Default for ServiceRun {
    fn default() -> Self {
        Self {
            port: None,
            healthcheck_path: None,
            healthcheck_cmd: None,
            healthcheck: None,
            healthcheck_timeout: default_healthcheck_timeout(),
            replicas: default_replicas(),
            drain_timeout: default_drain_timeout(),
            entrypoint: None,
            cmd: Vec::new(),
            options: RunOptions::default(),
            publish: Vec::new(),
            binds: Vec::new(),
            volumes: Vec::new(),
            files: Vec::new(),
        }
    }
}

/// True when the last field of a `files:` spec has an `rw` token
/// among its comma-separated options (`:rw`, `:rw,Z`, `:Z,rw`). Config
/// validation and `FileMount::parse` both reject such a spec, and
/// share this check so they cannot disagree on what counts as `rw`.
#[must_use]
pub fn has_rw_mode(spec: &str) -> bool {
    spec.rsplit_once(':')
        .is_some_and(|(_, opts)| opts.split(',').any(|o| o == "rw"))
}

/// Per-container runtime options. **All security-relevant fields
/// default to a hardened profile** — drop every Linux capability,
/// disallow setuid escalation, immutable rootfs. Operators who need
/// looser settings opt out explicitly:
///
/// ```yaml
/// run:
///   cap_drop: []                  # opt out of capability drop
///   security_opt: []              # opt out of no-new-privileges
///   read_only: false              # opt out of immutable rootfs
/// ```
///
/// `cpus` + `pids_limit` are uncapped by default; both are sane
/// knobs to bound a runaway container without tuning the whole host.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunOptions {
    #[serde(default)]
    pub network_aliases: Vec<String>,
    /// Memory limit. K8s-style strings accepted: `"512Mi"`, `"1Gi"`,
    /// `"512m"`, `"1g"`. Lowercase suffixes are binary
    /// (`m` = `Mi` = 2²⁰); k8s `Ki`/`Mi`/`Gi` are also binary;
    /// uppercase `K`/`M`/`G` are binary too (matches docker, not k8s
    /// — k8s `K`/`M`/`G` are decimal but we follow docker convention).
    /// `None` → uncapped.
    #[serde(default)]
    pub memory: Option<String>,
    /// CPU limit, k8s-style. Absolute cores' worth of CPU time —
    /// **not** a fraction of host CPU. `"2"` on a 32-core box still
    /// caps this container at 2 cores. Suffixes: `"500m"` =
    /// 500 millicores = ½ core; bare numbers like `"1.5"` are also
    /// accepted. `None` → uncapped. Translates to docker's
    /// `nano_cpus` (1 core = 1e9 ns/sec).
    #[serde(default)]
    pub cpus: Option<String>,
    /// Maximum number of pids/threads the container can create.
    /// **Default: `1024`** — bounds the fork-bomb class of exploits
    /// while staying well above what most workloads need (Rust
    /// async, Node, Redis, Caddy all stay under ~50). JVM apps with
    /// large thread pools may need to bump this; set to `None` for
    /// unlimited.
    #[serde(default = "default_pids_limit")]
    pub pids_limit: Option<i64>,
    /// Linux capabilities to drop. **Default: `["ALL"]`** — every
    /// privileged operation is blocked unless re-enabled via
    /// `cap_add`. Set to `[]` to opt out (only when you know you need
    /// the full default capability set).
    #[serde(default = "default_cap_drop")]
    pub cap_drop: Vec<String>,
    /// Linux capabilities to add back after `cap_drop`. Common
    /// example: `[NET_BIND_SERVICE]` for a reverse proxy that needs
    /// :80/:443.
    #[serde(default)]
    pub cap_add: Vec<String>,
    /// Container security options. **Default:
    /// `["no-new-privileges:true"]`** — blocks setuid binaries inside
    /// the container from gaining new caps via execve. Set to `[]`
    /// to opt out (almost never needed).
    #[serde(default = "default_security_opt")]
    pub security_opt: Vec<String>,
    /// Mount the rootfs read-only. **Default: `true`** — combine
    /// with `tmpfs:` for any directories the app needs to write to.
    /// Set to `false` to opt out for images that scribble all over
    /// their rootfs at runtime (legacy webapps, the pgadmin image,
    /// etc.).
    #[serde(default = "default_read_only")]
    pub read_only: bool,
    /// In-memory mount points (path → mount options). Pairs with
    /// `read_only: true` to give the app *some* writable space
    /// without giving up immutability of the rootfs.
    #[serde(default)]
    pub tmpfs: BTreeMap<String, String>,
    #[serde(default)]
    pub restart: Option<RestartPolicy>,
    /// Override the container's effective user.
    /// **Default: `"65534:65534"` (nobody:nogroup)** — yoink runs every
    /// new container as a non-root unprivileged uid so a process
    /// breakout doesn't immediately give the attacker file-system
    /// access through the few mounts (tmpfs, binds) the hardened
    /// profile leaves writable. Override with `"0:0"` for images that
    /// genuinely need root (host-metrics collectors, otel reading
    /// `/proc`), or with a different non-root uid if 65534 collides
    /// with the image's pre-baked file ownership.
    #[serde(default = "default_user")]
    pub user: Option<String>,
    /// Run `tini` as PID 1 (docker's `--init`). **Default: `true`.**
    /// Most app images run their language runtime as PID 1, which
    /// doesn't reap zombies and often eats SIGTERM instead of
    /// forwarding it to children — drains stall, healthcheck-gated
    /// rolls hang, zombie procs accumulate. tini fixes both. Set to
    /// `false` for images that already ship their own init system
    /// (systemd-in-containers, s6-overlay, supervisord, …).
    #[serde(default = "default_init")]
    pub init: bool,
    /// Host devices to expose into the container (docker's `--device`).
    /// Each entry is `<host-path>[:<container-path>[:<perms>]]`;
    /// `<perms>` is a combination of `r`, `w`, `m` (defaults to `rwm`).
    /// Each listed device is both bind-mounted *and* added to the
    /// cgroup `devices.allow` list — bind alone hits `EPERM` on
    /// `open()` from the cgroup whitelist. Narrower than
    /// `--privileged` (deliberately not exposed): only the listed
    /// devices become accessible. See the [security guide's hardware
    /// passthrough section](https://oddur.github.io/yoink/docs/guide/security/#hardware-passthrough-devices)
    /// for GPU / USB / FUSE / TPM patterns.
    #[serde(default)]
    pub devices: Vec<String>,
}

fn default_cap_drop() -> Vec<String> {
    vec!["ALL".to_string()]
}

fn default_security_opt() -> Vec<String> {
    vec!["no-new-privileges:true".to_string()]
}

fn default_read_only() -> bool {
    true
}

fn default_init() -> bool {
    true
}

/// Default `user:` value for runtime containers. `nobody:nogroup` on
/// most distros (alpine, debian-slim, ubuntu, distroless). Operators
/// who need root (otel, host-metrics) opt out via `user: "0:0"`;
/// images with pre-baked file ownership for a specific uid override
/// to that uid (`"redis"`, `"1000:1000"`, etc.).
#[allow(clippy::unnecessary_wraps)]
fn default_user() -> Option<String> {
    Some("65534:65534".to_string())
}

// Wrapped in `Option<i64>` because that's what the field expects;
// clippy's `unnecessary_wraps` lint is wrong here.
#[allow(clippy::unnecessary_wraps)]
fn default_pids_limit() -> Option<i64> {
    Some(1024)
}

impl Default for RunOptions {
    fn default() -> Self {
        Self {
            network_aliases: Vec::new(),
            memory: None,
            cpus: None,
            pids_limit: default_pids_limit(),
            cap_drop: default_cap_drop(),
            cap_add: Vec::new(),
            security_opt: default_security_opt(),
            read_only: default_read_only(),
            tmpfs: BTreeMap::new(),
            restart: None,
            user: default_user(),
            init: default_init(),
            devices: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HookConfig {
    /// Run before the first service wave.
    #[serde(default)]
    pub pre_deploy: Vec<HookSpec>,
    /// Run after every wave and the final Caddy push succeeded, on
    /// every successful `yoink up`. A failure fails the run but does
    /// not roll anything back.
    #[serde(default)]
    pub post_deploy: Vec<HookSpec>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HookSpec {
    pub name: String,
    /// Container image. Required for **container hooks**; omit for
    /// **subprocess hooks** that run directly on the operator's
    /// machine (or the CI runner). When omitted, `tag:` must also be
    /// omitted and `cmd:` runs as a child process with the resolved
    /// env merged in.
    #[serde(default)]
    pub image: Option<String>,
    /// Either a literal tag string or `{ service = "api" }` to mirror
    /// the deploy-time tag of another service in this config. Required
    /// when `image:` is set; rejected when not.
    #[serde(default)]
    pub tag: Option<HookTag>,
    #[serde(default)]
    pub entrypoint: Option<Vec<String>>,
    #[serde(default)]
    pub cmd: Vec<String>,
    /// Working directory for **subprocess hooks**, resolved relative
    /// to the directory of `yoink.yaml`. Default: yoink.yaml's
    /// directory. Rejected on container hooks (containers carry their
    /// own `WORKDIR` from the image).
    #[serde(default)]
    pub working_dir: Option<std::path::PathBuf>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub secrets: Vec<String>,
    /// Same shape as on `ServiceConfig` — inject a secret value under
    /// a renamed env var. Lets a hook reuse a Kamal-era secret (e.g.
    /// `AUTH_DATABASE_MIGRATE_URL`) under the env name the container
    /// actually reads (`AUTH_DATABASE_URL`).
    #[serde(default)]
    pub env_from_secrets: BTreeMap<String, String>,
    /// Reference a named recipe from `secrets.profiles`. Desugared at
    /// config-load time: the profile's `include` is appended to
    /// `secrets`, and its `rename` is merged into `env_from_secrets`.
    /// Any explicit `secrets` / `env_from_secrets` entries on this
    /// hook take precedence on key collision (operator overrides the
    /// profile). The profile's `unset` field is operator-shell-only;
    /// referencing a profile that has a non-empty `unset` from a hook
    /// is a config-validation error.
    #[serde(default)]
    pub secrets_profile: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(untagged)]
pub enum HookTag {
    Literal(String),
    Ref { service: String },
}

impl HookSpec {
    /// `true` when this hook runs as a child process on the operator's
    /// machine instead of inside a docker container. Determined by the
    /// absence of `image:` — see [`HookSpec::image`] for the schema
    /// rule. Container hooks need `image:` + `tag:`; subprocess hooks
    /// have neither and run `cmd[0]` directly with the resolved env.
    #[must_use]
    pub fn is_subprocess(&self) -> bool {
        self.image.is_none()
    }
}

/// One outbound HTTP webhook entry. See `Config::webhooks`.
///
/// `url`, every value in `headers`, and `body` are templated at fire
/// time: literal `${secret:NAME}` placeholders are resolved against the
/// loaded sealed-secrets bundle first, then the result is rendered
/// through minijinja with the run/event context.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WebhookSpec {
    pub name: String,
    pub url: String,
    /// Which run-level triggers this webhook fires on. Must contain at
    /// least one entry; a webhook with no triggers would be silently
    /// dead config and is rejected.
    pub on: Vec<WebhookTrigger>,
    #[serde(default)]
    pub method: HttpMethod,
    /// Per-request timeout. Defaults to 10s — long enough for a
    /// healthy receiver, short enough that a wedged receiver can't
    /// stall the deploy's audit-flush.
    #[serde(default = "default_webhook_timeout", with = "humantime_serde")]
    pub timeout: Duration,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    /// Request body. `None` means "no body" — appropriate for GET-style
    /// webhooks (e.g. ntfy.sh URL-only triggers). For POST/PUT, leave
    /// it `None` only when the receiver genuinely accepts an empty body.
    #[serde(default)]
    pub body: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WebhookTrigger {
    /// Fired right after the run's `RunStarted` audit event lands.
    RunStarted,
    /// Fired when `RunFinished { ok: true }` lands.
    RunSucceeded,
    /// Fired when `RunFinished { ok: false }` lands. The deploy error
    /// message is exposed to the template as `error`.
    RunFailed,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum HttpMethod {
    Get,
    #[default]
    Post,
    Put,
}

impl HttpMethod {
    #[must_use]
    pub const fn as_str(&self) -> &'static str {
        match self {
            HttpMethod::Get => "GET",
            HttpMethod::Post => "POST",
            HttpMethod::Put => "PUT",
        }
    }
}

fn default_webhook_timeout() -> Duration {
    Duration::from_secs(10)
}

/// `healthcheck_cmd` and `healthcheck: docker` are two deploy gates,
/// so a service sets at most one. `healthcheck_path` combines with
/// each: it is also the URI of the Caddy active health check, and with
/// a command or Docker health it sets only that URI. A command must
/// have a program: an empty list or an empty first element is an
/// error.
fn validate_healthcheck_kind(name: &str, run: &ServiceRun) -> Result<(), ConfigError> {
    if run.healthcheck_cmd.is_some() && run.healthcheck.is_some() {
        return Err(ConfigError::Invalid(format!(
            "service {name:?}.run sets healthcheck_cmd and healthcheck: \
             set only one of them"
        )));
    }
    if let Some(cmd) = &run.healthcheck_cmd
        && cmd.first().is_none_or(|program| program.trim().is_empty())
    {
        return Err(ConfigError::Invalid(format!(
            "service {name:?}.run.healthcheck_cmd must name a program, \
             for example [\"pg_isready\", \"-U\", \"postgres\"]"
        )));
    }
    Ok(())
}

fn default_healthcheck_timeout() -> Duration {
    Duration::from_secs(60)
}

fn default_drain_timeout() -> Duration {
    Duration::from_secs(15)
}

fn default_network() -> String {
    "yoink".to_string()
}

fn default_networks() -> Vec<String> {
    vec![default_network()]
}

fn default_keep_generations() -> u8 {
    1
}

fn default_replicas() -> u32 {
    1
}

/// Subset of `Config` permitted in fragment files included via the
/// main config's `include:` globs. Fragments may add services, hosts,
/// and pre-deploy hooks; they cannot redefine `deploy.network` or
/// `secrets` — those are global and live in the main file.
///
/// Hosts in fragments are appended to the main config's `hosts:` list
/// before validation, so the existing duplicate-address check catches
/// collisions across files. Useful pattern: `yoink hosts add` writes
/// per-host fragment files (`hosts/<name>.yaml`) so yoink never has
/// to round-trip-edit the operator's authored `yoink.yaml`.
#[derive(Debug, Default, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConfigFragment {
    #[serde(default)]
    pub services: Vec<ServiceConfig>,
    #[serde(default)]
    pub hooks: HookConfig,
    #[serde(default)]
    pub hosts: Vec<HostConfig>,
}

/// Substitute `${NAME}` references in `text` against process env vars.
/// Applied to YAML text *before* deserialization, so any string field
/// in the config (host addresses, service domains, env values, …) can
/// reference an env var. Only the `${NAME}` form is recognized — bare
/// `$NAME`, `$$`, etc. pass through unchanged so YAML strings that
/// happen to contain a literal dollar are unaffected.
///
/// Errors:
/// - `EnvVarUnset` if `${NAME}` references a var not present in the
///   environment. (No silent empty substitution — a missing var almost
///   always indicates a misconfigured deploy, and a quietly-empty
///   `address:` produces baffling failures downstream.)
/// - `EnvVarSyntax` if a `${...}` block contains characters outside
///   `[A-Za-z_][A-Za-z0-9_]*` or is unterminated.
fn expand_env_vars(text: &str) -> Result<String, ConfigError> {
    expand_env_vars_with(text, |name| std::env::var(name).ok())
}

/// Shape rules of one hook entry: a container hook needs `image:` and
/// `tag:`, a subprocess hook has neither and needs `cmd:`, and neither
/// sets a key of the other flavor. `subject` starts each error message,
/// for example `hook "migrate"`.
fn validate_hook_shape(
    hook: &HookSpec,
    subject: &str,
    seen_names: &std::collections::HashSet<&str>,
) -> Result<(), ConfigError> {
    validate_hook_kind(hook, subject, seen_names)?;
    match ignored_hook_key(hook, subject) {
        Some(message) => Err(ConfigError::Invalid(message)),
        None => Ok(()),
    }
}

/// The rules of [`validate_hook_shape`] that a hook must pass to run at
/// all: with `image:` but no `tag:`, `tag:` but no `image:` (it ran as
/// a subprocess), an empty `image:`, a `tag:` of an unknown service, or
/// a subprocess hook without `cmd:`, the hook fails or does not do what
/// the config says.
fn validate_hook_kind(
    hook: &HookSpec,
    subject: &str,
    seen_names: &std::collections::HashSet<&str>,
) -> Result<(), ConfigError> {
    match (&hook.image, &hook.tag) {
        (Some(image), Some(tag)) => {
            if image.trim().is_empty() {
                return Err(ConfigError::Invalid(format!(
                    "{subject}.image must not be empty"
                )));
            }
            if let HookTag::Ref { service } = tag
                && !seen_names.contains(service.as_str())
            {
                return Err(ConfigError::Invalid(format!(
                    "{subject}.tag references unknown service {service:?}"
                )));
            }
        }
        (None, None) => {
            if hook.cmd.is_empty() {
                return Err(ConfigError::Invalid(format!(
                    "{subject} has no `image:` and no `cmd:` — subprocess hooks need \
                     a `cmd:` to run."
                )));
            }
        }
        (Some(_), None) => {
            return Err(ConfigError::Invalid(format!(
                "{subject} sets `image:` but no `tag:` — container hooks need both."
            )));
        }
        (None, Some(_)) => {
            return Err(ConfigError::Invalid(format!(
                "{subject} sets `tag:` but no `image:` — drop both for a subprocess hook \
                 or set both for a container hook."
            )));
        }
    }
    Ok(())
}

/// The message for a key that the flavor of `hook` does not use:
/// `working_dir:` on a container hook, `entrypoint:` on a subprocess
/// hook. The hook runs, and yoink ignores the key.
fn ignored_hook_key(hook: &HookSpec, subject: &str) -> Option<String> {
    if hook.is_subprocess() {
        hook.entrypoint.is_some().then(|| {
            format!(
                "{subject} sets `entrypoint:` but has no `image:` — entrypoint is a \
                 container concept; use `cmd: [\"<binary>\", \"<args>\"…]` directly."
            )
        })
    } else {
        hook.working_dir.is_some().then(|| {
            format!(
                "{subject} sets `working_dir:`, which is only valid on subprocess \
                 hooks (no `image:` / `tag:`). Container hooks carry `WORKDIR` from \
                 the image; use `cmd: [\"sh\",\"-c\",\"cd /path && …\"]` if you need \
                 to override it inside the container."
            )
        })
    }
}

/// Every hook in `hooks` has a non-empty name, and no two share one.
/// The name is in the logs, the audit events and the name of the hook
/// container. `list` names the list in the error message.
fn validate_hook_names(hooks: &[HookSpec], list: &str) -> Result<(), ConfigError> {
    match hook_name_problems(hooks, list).into_iter().next() {
        Some(message) => Err(ConfigError::Invalid(message)),
        None => Ok(()),
    }
}

/// One message for each hook in `hooks` with an empty name or with the
/// name of an earlier hook in the list. See [`validate_hook_names`].
fn hook_name_problems(hooks: &[HookSpec], list: &str) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    let mut problems = Vec::new();
    for (i, hook) in hooks.iter().enumerate() {
        if hook.name.trim().is_empty() {
            problems.push(format!("{list}[{i}].name must not be empty"));
        } else if !seen.insert(hook.name.as_str()) {
            problems.push(format!("{list} has two hooks named {:?}", hook.name));
        }
    }
    problems
}

/// Internal-consistency check on every profile in `secrets.profiles`.
/// Bundle-key existence is checked at resolve time (when the bundle is
/// actually loaded) — at config-validate time we only check the
/// structural invariants that don't need the plaintext bundle. Rename
/// targets must be POSIX env-var names; mixed case is allowed
/// because Terraform's `TF_VAR_<varname>` suffix is lowercase.
fn validate_secrets_profiles(
    profiles: &BTreeMap<String, SecretsProfile>,
) -> Result<(), ConfigError> {
    for (name, profile) in profiles {
        if !is_valid_profile_name(name) {
            return Err(ConfigError::Invalid(format!(
                "secrets.profiles: name {name:?} must match `[a-z0-9-]+` \
                 (lowercase letters, digits, hyphens)",
            )));
        }
        for key in &profile.include {
            if key.trim().is_empty() {
                return Err(ConfigError::Invalid(format!(
                    "secrets.profiles.{name}.include: empty entry"
                )));
            }
        }
        // Renames may target a key not in `include` only when
        // `include` is empty (the "everything passes through" mode).
        // When `include` is non-empty, every rename source must be in
        // it — otherwise the rename refers to a key the profile is
        // also dropping, which is almost certainly a typo.
        if !profile.include.is_empty() {
            for src in profile.rename.keys() {
                if !profile.include.iter().any(|k| k == src) {
                    return Err(ConfigError::Invalid(format!(
                        "secrets.profiles.{name}.rename: source key {src:?} is not in \
                         `include` (rename refers to a key the profile drops)",
                    )));
                }
            }
        }
        // Rename targets must be valid POSIX env-var names; the
        // profile's whole purpose is feeding shell exports, so a name
        // like `aws-access-key` would silently break downstream.
        let mut seen_targets: BTreeMap<&str, &str> = BTreeMap::new();
        for (src, target) in &profile.rename {
            if !is_valid_env_var_name(target) {
                return Err(ConfigError::Invalid(format!(
                    "secrets.profiles.{name}.rename.{src}: target {target:?} is not a \
                     valid env var name (must match `[A-Za-z_][A-Za-z0-9_]*`)",
                )));
            }
            if let Some(prior) = seen_targets.insert(target.as_str(), src.as_str()) {
                return Err(ConfigError::Invalid(format!(
                    "secrets.profiles.{name}.rename: target {target:?} appears twice \
                     (sources {prior:?} and {src:?})",
                )));
            }
        }
        for u in &profile.unset {
            if !is_valid_env_var_name(u) {
                return Err(ConfigError::Invalid(format!(
                    "secrets.profiles.{name}.unset: {u:?} is not a valid env var name",
                )));
            }
        }
    }
    Ok(())
}

fn is_valid_profile_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

/// POSIX env-var name: `[A-Za-z_][A-Za-z0-9_]*`. Mixed case is
/// allowed because Terraform's `TF_VAR_<varname>` convention puts the
/// (lowercase) variable name in the env-var suffix; rejecting
/// lowercase would refuse the most common use case.
fn is_valid_env_var_name(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first.is_ascii_alphabetic() || first == '_') {
        return false;
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn expand_env_vars_with<F>(text: &str, lookup: F) -> Result<String, ConfigError>
where
    F: Fn(&str) -> Option<String>,
{
    // Short-circuit the common case (no `$` anywhere in the YAML) so
    // load_from_path doesn't pay an allocation on every invocation.
    if !text.contains('$') {
        return Ok(text.to_string());
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(dollar) = rest.find('$') {
        out.push_str(&rest[..dollar]);
        let after_dollar = &rest[dollar + 1..];
        if !after_dollar.starts_with('{') {
            out.push('$');
            rest = after_dollar;
            continue;
        }
        let name_and_tail = &after_dollar[1..];
        let Some(close) = name_and_tail.find('}') else {
            let snippet_end = (dollar + 16).min(rest.len());
            return Err(ConfigError::EnvVarSyntax {
                context: rest[dollar..snippet_end].to_string(),
            });
        };
        let inner = &name_and_tail[..close];
        // `${NAME}` or `${NAME:-default}`. The default form mirrors POSIX
        // shell `:-` (substitute when the var is unset). Useful for
        // commands that don't actually need the value but still parse
        // the full config (e.g. `yoink secrets seal` against a config
        // whose hosts/domains reference `${HOST_IP}`).
        let (name, default_value) = match inner.split_once(":-") {
            Some((n, d)) => (n, Some(d)),
            None => (inner, None),
        };
        let valid_name = !name.is_empty()
            && name
                .bytes()
                .next()
                .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
            && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_');
        if !valid_name {
            return Err(ConfigError::EnvVarSyntax {
                context: rest[dollar..=dollar + 2 + close].to_string(),
            });
        }
        let value = match (lookup(name), default_value) {
            (Some(v), _) => v,
            (None, Some(d)) => d.to_string(),
            (None, None) => {
                return Err(ConfigError::EnvVarUnset {
                    name: name.to_string(),
                });
            }
        };
        out.push_str(&value);
        rest = &name_and_tail[close + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

/// Hint surfaced when an operator runs a host-using command on an
/// empty fleet. Centralized so the wording stays in lock-step with
/// `yoink hosts add --help`.
const NO_HOSTS_HINT: &str = "no hosts configured. Run `yoink hosts add --address <ADDR> --user <USER>` to register one \
     (see `yoink hosts add --help`).";

/// Hint surfaced when `yoink up` runs on an empty service set.
const NO_SERVICES_HINT: &str = "no services configured. Render one via a template (`yoink add <name>`) or add a fragment \
     under `include:` (e.g. `services/<name>.yaml`).";

impl Config {
    /// Bail with a clear error when no hosts are configured. Load-time
    /// `validate` accepts an empty fleet so operators can bootstrap
    /// projects (init → provision → `yoink hosts add`) without yoink
    /// load failures in between; this method is the boundary for
    /// commands that genuinely need a host.
    pub fn require_hosts(&self) -> Result<(), ConfigError> {
        if self.hosts.is_empty() {
            return Err(ConfigError::Invalid(NO_HOSTS_HINT.into()));
        }
        Ok(())
    }

    /// Symmetric to [`require_hosts`] for `services:`.
    pub fn require_services(&self) -> Result<(), ConfigError> {
        if self.services.is_empty() {
            return Err(ConfigError::Invalid(NO_SERVICES_HINT.into()));
        }
        Ok(())
    }

    /// The config's `Host` for `address`, so Dashboard and service rows
    /// (which carry only an address) get the ssh user and port for
    /// transitions that need them (`HostDetail`, kill modal, log
    /// streams). An address the config does not know falls back to a
    /// bare host with no user and no port.
    #[must_use]
    pub fn host_or_bare(&self, address: &str) -> Host {
        self.host(address).unwrap_or_else(|| Host {
            user: String::new(),
            address: address.to_string(),
            port: None,
        })
    }

    /// Every configured host, as the target Docker and ssh calls take,
    /// in config order.
    #[must_use]
    pub fn fleet(&self) -> Vec<Host> {
        self.hosts.iter().map(Host::from).collect()
    }

    /// The hosts `service` runs on: its `hosts:` subset of the fleet,
    /// or the whole fleet when it names none. In config order.
    #[must_use]
    pub fn fleet_for(&self, service: &ServiceConfig) -> Vec<Host> {
        service
            .applicable_hosts(&self.hosts)
            .into_iter()
            .map(Host::from)
            .collect()
    }

    /// True when the host with this `address:` is in
    /// [`Config::fleet_for`] of `service`.
    #[must_use]
    pub fn runs_on(&self, service: &ServiceConfig, address: &str) -> bool {
        service
            .applicable_hosts(&self.hosts)
            .iter()
            .any(|h| h.address == address)
    }

    /// How many hosts `service` runs on: the length of
    /// [`Config::fleet_for`] without building the hosts.
    #[must_use]
    pub fn fleet_size_for(&self, service: &ServiceConfig) -> usize {
        service.applicable_hosts(&self.hosts).len()
    }

    /// How many hosts the config declares.
    #[must_use]
    pub fn host_count(&self) -> usize {
        self.hosts.len()
    }

    /// The declared host with this `address:`.
    #[must_use]
    pub fn host(&self, address: &str) -> Option<Host> {
        self.hosts
            .iter()
            .find(|h| h.address == address)
            .map(Host::from)
    }

    /// The hosts whose `address:` is `address`, or every host when
    /// `address` is `None`. Drives the `--host` filter of commands.
    #[must_use]
    pub fn fleet_matching(&self, address: Option<&str>) -> Vec<Host> {
        self.hosts
            .iter()
            .filter(|h| address.is_none_or(|a| a == h.address))
            .map(Host::from)
            .collect()
    }

    /// [`Self::fleet_matching`] for a `--host` filter, but an `address`
    /// that names no host is an error. The error lists the known hosts,
    /// so a typo does not turn the command into a silent no-op.
    pub fn require_fleet_matching(&self, address: Option<&str>) -> Result<Vec<Host>, ConfigError> {
        let hosts = self.fleet_matching(address);
        if let Some(address) = address
            && hosts.is_empty()
        {
            // The address of a sealed host is blank before resolution
            // and a secret after it. Name the secret key instead.
            let known = self
                .hosts
                .iter()
                .map(|h| match h.address_secret.as_deref() {
                    Some(key) => format!("<address_secret: {key}>"),
                    None => h.address.clone(),
                })
                .collect();
            let unresolved = self
                .hosts
                .iter()
                .filter(|h| h.address.is_empty())
                .filter_map(|h| h.address_secret.clone())
                .collect();
            return Err(ConfigError::UnknownHost {
                address: address.to_string(),
                known,
                unresolved,
            });
        }
        Ok(hosts)
    }

    /// `(address, ssh_key_secret)` for every host that names a sealed
    /// ssh key, in config order.
    pub fn host_ssh_keys(&self) -> impl Iterator<Item = (&str, &str)> {
        self.hosts.iter().filter_map(|h| {
            h.ssh_key_secret
                .as_deref()
                .map(|secret| (h.address.as_str(), secret))
        })
    }

    /// True when the declared hosts differ from `other`'s, in any
    /// field. A reload that changes them needs fresh connections.
    #[must_use]
    pub fn hosts_differ(&self, other: &Config) -> bool {
        self.hosts != other.hosts
    }

    /// The service named `name`.
    #[must_use]
    pub fn service(&self, name: &str) -> Option<&ServiceConfig> {
        self.services.iter().find(|s| s.name == name)
    }

    /// How many services the config declares, the implicit proxy
    /// included.
    #[must_use]
    pub fn service_count(&self) -> usize {
        self.services.len()
    }

    /// Every service name, in topo order.
    pub fn service_names(&self) -> impl Iterator<Item = &str> {
        self.services.iter().map(|s| s.name.as_str())
    }

    /// A copy of the config without the services in `names`. `yoink
    /// down` renders the Caddy config of what stays with it.
    #[must_use]
    pub fn without_services(&self, names: &std::collections::BTreeSet<String>) -> Self {
        let mut kept = self.clone();
        kept.services.retain(|s| !names.contains(&s.name));
        kept
    }

    /// The services the proxy routes (those with `domain:`), in topo
    /// order.
    #[must_use]
    pub fn proxied_services(&self) -> Vec<&ServiceConfig> {
        self.services.iter().filter(|s| s.is_proxied()).collect()
    }

    /// True when at least one service has a `build:` block, so its
    /// image is built on the operator's machine.
    #[must_use]
    pub fn any_service_builds_locally(&self) -> bool {
        self.services.iter().any(|s| s.build.is_some())
    }

    /// The Docker networks the deploy declares (`deploy.networks`).
    #[must_use]
    pub fn networks(&self) -> &[String] {
        &self.deploy.networks
    }

    /// The networks `service` attaches to: its own `networks:` when
    /// set, else every declared network.
    #[must_use]
    pub fn networks_for(&self, service: &ServiceConfig) -> Vec<String> {
        service.effective_networks(&self.deploy)
    }

    /// True when `glob` is already an entry of `include:`.
    #[must_use]
    pub fn includes_glob(&self, glob: &str) -> bool {
        self.include.iter().any(|existing| existing == glob)
    }

    /// True when an `include:` glob matches `path`. Relative globs and
    /// a relative `path` are both taken from the config's directory.
    #[must_use]
    pub fn include_covers(&self, path: &Path) -> bool {
        let base = self
            .config_dir
            .clone()
            .unwrap_or_else(|| std::path::PathBuf::from("."));
        dest_matched_by_existing_globs(&base, path, &self.include)
    }

    /// Where the sealed secrets file lives: `secrets.file:` (age
    /// provider) or `secrets.age`, under the config's directory.
    /// Errors when `secrets.file:` escapes that directory.
    ///
    /// Only meaningful for the age provider: with `provider: command`
    /// or no `secrets:` block it still returns the default
    /// `secrets.age` path. Callers check the provider first.
    pub fn sealed_path(&self) -> Result<std::path::PathBuf, crate::sealed::SealedError> {
        let file = match &self.secrets {
            Some(SecretsConfig::Age { file, .. }) => file.as_deref(),
            _ => None,
        };
        crate::sealed::resolve_sealed_path(self.config_dir.as_deref(), file)
    }

    /// `true` when at least one host declares `address_secret:`.
    /// Used by the secrets loader to know it must decrypt the bundle
    /// even if no service-level secret keys are referenced.
    #[must_use]
    pub fn any_host_address_sealed(&self) -> bool {
        self.hosts.iter().any(|h| h.address_secret.is_some())
    }

    /// Walk hosts and populate `host.address` from the sealed bundle
    /// for any host that declared `address_secret:`. Idempotent —
    /// calling twice is safe (the second call sees `address_secret`
    /// still set but the field already populated; we re-resolve and
    /// overwrite).
    ///
    /// Errors:
    ///
    /// - `address_secret` set but no bundle was loaded (caller must
    ///   pass `Some(bundle)` whenever `any_host_address_sealed()` is
    ///   true).
    /// - `address_secret` references a key not present in the bundle.
    pub fn resolve_host_addresses(
        &mut self,
        bundle: Option<&crate::base::bundle::SecretsBundle>,
    ) -> Result<(), ConfigError> {
        for (i, host) in self.hosts.iter_mut().enumerate() {
            let Some(key) = host.address_secret.as_deref() else {
                continue;
            };
            let Some(bundle) = bundle else {
                return Err(ConfigError::Invalid(format!(
                    "hosts[{i}].address_secret = {key:?} requires a sealed-secrets bundle, but no `secrets:` block is configured"
                )));
            };
            let value = bundle.get(key).ok_or_else(|| {
                ConfigError::Invalid(format!(
                    "hosts[{i}].address_secret = {key:?} not found in the sealed bundle"
                ))
            })?;
            if value.trim().is_empty() {
                return Err(ConfigError::Invalid(format!(
                    "hosts[{i}].address_secret = {key:?} resolved to an empty value"
                )));
            }
            // Same rule as the literal `address:` check in `validate`,
            // applied here because a sealed address is only readable
            // now. The value itself stays out of the message.
            if let Some(reason) = address_port_error(value, true) {
                return Err(ConfigError::Invalid(format!(
                    "hosts[{i}].address_secret = {key:?} resolved to a value that {reason}"
                )));
            }
            host.address = value.to_string();
        }
        Ok(())
    }

    /// Walk `self.services` filtered by an optional name list. `None`
    /// returns every service in topo order; `Some(&[…])` keeps only
    /// the named ones (in topo order, not in the order the operator
    /// listed them — `yoink up --service web --service api` still
    /// runs api first when api → … → web in the dep graph).
    /// Used wherever the CLI takes `--service`.
    pub fn selected_services<'a>(
        &'a self,
        filter: Option<&'a [String]>,
    ) -> impl Iterator<Item = &'a ServiceConfig> {
        self.services
            .iter()
            .filter(move |svc| filter.is_none_or(|names| names.iter().any(|n| n == &svc.name)))
    }

    /// True iff at least one service requires a `docker pull` at deploy
    /// time (i.e., its image is not built locally). When false, every
    /// service has a `build:` block — there is literally nothing to
    /// pull, so the registry-pull phase + auth is dead weight.
    ///
    /// This is the predicate that drives auto `--no-registry`: when
    /// false, plain `yoink up` behaves as if the operator had passed
    /// `--no-registry`.
    #[must_use]
    pub fn any_service_requires_pull(&self) -> bool {
        self.services.iter().any(|svc| svc.build.is_none())
    }

    /// Every configured registry: the single `registry:` block, or the
    /// entries of `registries:`. Validation rejects a config that sets
    /// both, so the order is the order in the config file. All readers
    /// of registry credentials go through this accessor.
    pub fn configured_registries(&self) -> impl Iterator<Item = &RegistryConfig> {
        self.registry.iter().chain(self.registries.iter())
    }

    /// Iterate the non-build services whose `image:` host matches
    /// `registry.server`. Empty when no service uses that registry, or
    /// every using service has a `build:` block. Drives both
    /// `requires_configured_registry()` and the doctor's
    /// orphan-registry check.
    pub fn services_using_registry<'a>(
        &'a self,
        registry: &'a RegistryConfig,
    ) -> impl Iterator<Item = &'a ServiceConfig> {
        self.services.iter().filter(move |svc| {
            svc.build.is_none()
                && crate::base::image::image_on_registry(&svc.image, &registry.server)
        })
    }

    /// True iff some non-build service's image is hosted on a
    /// configured registry, i.e. configured creds will actually be
    /// used at deploy time. Not used to drive auto `--no-registry`
    /// (that's `any_service_requires_pull`, which is intentionally
    /// narrower — Docker Hub library images like `postgres` should
    /// still be host-pulled, not unregistry-shipped).
    #[must_use]
    pub fn requires_configured_registry(&self) -> bool {
        self.configured_registries()
            .any(|reg| self.services_using_registry(reg).next().is_some())
    }

    pub fn load_from_path(path: &Path) -> Result<Self, ConfigError> {
        let text = std::fs::read_to_string(path).map_err(|source| ConfigError::Read {
            path: path.display().to_string(),
            error: source,
        })?;
        let text = expand_env_vars(&text)?;
        // Parse the main file *without* validation — fragments contribute
        // services + hooks, so duplicate / dangling-reference checks only
        // make sense after the merge.
        let mut cfg: Self = yaml_serde::from_str(&text)?;
        cfg.config_dir = path.parent().map(std::path::Path::to_path_buf);
        cfg.merge_includes()?;
        cfg.apply_secrets_profiles_to_hooks()?;
        cfg.normalize_image_references()?;
        cfg.inject_implicit_proxy()?;
        cfg.validate()?;
        cfg.load_maintenance_pages()?;
        cfg.topo_sort_services()?;
        Ok(cfg)
    }

    /// Like [`load_from_path`] but skips the final `validate()` pass —
    /// returns even when the loaded config has dangling `depends_on`
    /// or other cross-service references.
    ///
    /// Used by `yoink add`: the operator may have referenced a service
    /// that doesn't exist yet (e.g. `depends_on: [postgres]` in the
    /// app, before `yoink add postgres` ran). Hard-rejecting at load
    /// time would lock them out of the very command that fixes the
    /// reference. The add flow validates each *rendered fragment* on
    /// its own (`Config::parse_str` inside the orchestrator), and the
    /// post-add reload (when the operator opts into `--up`) goes
    /// through the strict path.
    pub fn load_from_path_relaxed(path: &Path) -> Result<Self, ConfigError> {
        let text = std::fs::read_to_string(path).map_err(|source| ConfigError::Read {
            path: path.display().to_string(),
            error: source,
        })?;
        let text = expand_env_vars(&text)?;
        let mut cfg: Self = yaml_serde::from_str(&text)?;
        cfg.config_dir = path.parent().map(std::path::Path::to_path_buf);
        cfg.merge_includes()?;
        cfg.apply_secrets_profiles_to_hooks()?;
        cfg.normalize_image_references()?;
        // Skip inject_implicit_proxy + validate + topo_sort — those
        // are what reject incomplete configs. The add flow only reads
        // `secrets`, `services`, and `include`; an un-injected proxy
        // is fine because we're not deploying.
        Ok(cfg)
    }

    pub fn parse_str(text: &str) -> Result<Self, ConfigError> {
        let mut config: Self = yaml_serde::from_str(text)?;
        config.normalize_image_references()?;
        config.inject_implicit_proxy()?;
        config.validate()?;
        config.load_maintenance_pages()?;
        config.topo_sort_services()?;
        Ok(config)
    }

    /// Read the `maintenance_page:` file of each service into
    /// `maintenance_page_html`, so that a missing or bad file fails the
    /// load and not a later `yoink maintenance on`. A relative path is
    /// relative to the directory of the config file (the current
    /// directory for a config without a file).
    fn load_maintenance_pages(&mut self) -> Result<(), ConfigError> {
        let base = self
            .config_dir
            .clone()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| ".".into());
        for svc in &mut self.services {
            let Some(page) = svc.maintenance_page.as_deref() else {
                continue;
            };
            let invalid = |why: String| {
                ConfigError::Invalid(format!("service {:?}: maintenance_page: {why}", svc.name))
            };
            if svc.domain.is_none() {
                return Err(invalid(
                    "the proxy serves the page, so the service needs `domain:`".into(),
                ));
            }
            if page.trim().is_empty() {
                return Err(invalid("the path is empty".into()));
            }
            let path = base.join(page);
            let bytes = std::fs::read(&path)
                .map_err(|e| invalid(format!("cannot read {}: {e}", path.display())))?;
            if bytes.len() > MAX_MAINTENANCE_PAGE_BYTES {
                return Err(invalid(format!(
                    "{} has {} bytes, more than the limit of {MAX_MAINTENANCE_PAGE_BYTES}",
                    path.display(),
                    bytes.len()
                )));
            }
            let html = String::from_utf8(bytes)
                .map_err(|_| invalid(format!("{} is not UTF-8 text", path.display())))?;
            svc.maintenance_page_html = Some(html);
        }
        Ok(())
    }

    /// Split inline `image: repo@sha256:<hex>` into separate
    /// `image: repo` + `tag: sha256:<hex>` so the runtime always sees
    /// the components in well-known fields. Conflicts (operator wrote
    /// both `image: repo@sha256:x` AND a `tag:` field) are rejected.
    fn normalize_image_references(&mut self) -> Result<(), ConfigError> {
        for service in &mut self.services {
            if let Some((repo, digest)) = service.image.split_once('@') {
                if !digest.starts_with("sha256:") {
                    return Err(ConfigError::Invalid(format!(
                        "service {:?}.image references `@{}`; only `@sha256:<hex>` digest \
                         references are supported (got {})",
                        service.name, digest, digest
                    )));
                }
                if let Some(existing) = &service.tag
                    && existing != digest
                {
                    return Err(ConfigError::Invalid(format!(
                        "service {:?} pins both an inline digest ({digest}) and a separate \
                         `tag: {existing}` — pick one form",
                        service.name
                    )));
                }
                service.tag = Some(digest.to_string());
                service.image = repo.to_string();
            }
        }
        Ok(())
    }

    /// Expand `self.include` globs against `self.config_dir`, parse each
    /// match as a [`ConfigFragment`], and append its contributions onto
    /// `self`. Globs that match zero files are allowed (so commenting
    /// out a fragment doesn't break the main config); a glob with an
    /// invalid pattern is a hard error.
    fn merge_includes(&mut self) -> Result<(), ConfigError> {
        if self.include.is_empty() {
            return Ok(());
        }
        // `config_dir` is `Some("")` when `load_from_path` is called
        // with a bare filename (no directory component) — the typical
        // `yoink validate` / `yoink up` invocation from the same
        // directory as `yoink.yaml`. Falling back to `.` in that case
        // produces an explicit `./services/*.yaml` for relative
        // patterns, which is a stable cwd-relative form across
        // platforms; without the fallback, the resulting bare
        // `services/*.yaml` matched zero files on linux/glibc with
        // glob 0.3 (works on darwin), losing every fragment-included
        // service. See issue #79 for the bisect.
        let base = self
            .config_dir
            .as_ref()
            .filter(|p| !p.as_os_str().is_empty())
            .cloned()
            .unwrap_or_else(|| ".".into());
        // Collect matched paths first, sort for deterministic order
        // (filesystems return entries in arbitrary order; keeping the
        // service list stable means spec hashes don't churn between
        // identical configs on different boxes).
        let mut matched: Vec<std::path::PathBuf> = Vec::new();
        for pattern in &self.include {
            let abs_pat = glob_under(&base, pattern);
            let entries = glob::glob(&abs_pat).map_err(|source| ConfigError::GlobPattern {
                pattern: pattern.clone(),
                error: source,
            })?;
            for entry in entries {
                let path = entry.map_err(|source| ConfigError::GlobWalk {
                    pattern: pattern.clone(),
                    error: source,
                })?;
                matched.push(path);
            }
        }
        matched.sort();
        for path in matched {
            let text = std::fs::read_to_string(&path).map_err(|source| ConfigError::Read {
                path: path.display().to_string(),
                error: source,
            })?;
            let text = expand_env_vars(&text)?;
            let fragment: ConfigFragment = yaml_serde::from_str(&text)?;
            self.services.extend(fragment.services);
            self.hooks.pre_deploy.extend(fragment.hooks.pre_deploy);
            self.hooks.post_deploy.extend(fragment.hooks.post_deploy);
            self.hosts.extend(fragment.hosts);
        }
        Ok(())
    }

    /// Resolve `hooks.pre_deploy[].secrets_profile` and
    /// `hooks.post_deploy[].secrets_profile` references into the
    /// hook's `secrets` (from the profile's `include`) and
    /// `env_from_secrets` (from the profile's `rename`). The hook's own
    /// `secrets` / `env_from_secrets` entries take precedence on key
    /// collision. After this pass, `secrets_profile` is `None` so
    /// downstream code (drift detection, dry-run output, hook runner)
    /// is profile-agnostic.
    ///
    /// Errors:
    /// - Reference to a profile name that isn't in `secrets.profiles`.
    /// - Reference to a profile with a non-empty `unset` (hooks run in
    ///   a fresh container, no parent env to clear; the operator
    ///   probably split their profile wrong).
    /// - The `secrets:` block isn't `provider: age` (profiles are an
    ///   age-only feature today; non-age users get a clear error
    ///   instead of a silent miss).
    fn apply_secrets_profiles_to_hooks(&mut self) -> Result<(), ConfigError> {
        // Run profile-block validation up front so a malformed
        // profile fails before we start mutating hooks. Skipping any
        // hook resolution past this point on Err means a later
        // `validate()` doesn't have to re-check the same invariants.
        if let Some(SecretsConfig::Age { profiles, .. }) = &self.secrets {
            validate_secrets_profiles(profiles)?;
        }
        if self
            .hooks
            .pre_deploy
            .iter()
            .chain(&self.hooks.post_deploy)
            .all(|h| h.secrets_profile.is_none())
        {
            return Ok(());
        }
        // Disjoint borrow: `&self.secrets` + `&mut self.hooks` are
        // separate fields, so the loop below can borrow hooks mutably
        // while `profiles` keeps its immutable handle on `secrets`.
        let profiles = match &self.secrets {
            Some(SecretsConfig::Age { profiles, .. }) => profiles,
            Some(SecretsConfig::Command { .. }) => {
                return Err(ConfigError::Invalid(
                    "hooks reference `secrets_profile:` but `secrets.provider:` is `command`; \
                     profiles are an age-only feature today"
                        .into(),
                ));
            }
            None => {
                return Err(ConfigError::Invalid(
                    "hooks reference `secrets_profile:` but no `secrets:` block is configured"
                        .into(),
                ));
            }
        };
        let hooks = self
            .hooks
            .pre_deploy
            .iter_mut()
            .chain(self.hooks.post_deploy.iter_mut());
        for hook in hooks {
            let Some(name) = hook.secrets_profile.clone() else {
                continue;
            };
            let profile = profiles.get(&name).ok_or_else(|| {
                let known = if profiles.is_empty() {
                    "(none defined)".into()
                } else {
                    profiles.keys().cloned().collect::<Vec<_>>().join(", ")
                };
                ConfigError::Invalid(format!(
                    "hook `{}` references unknown secrets profile {name:?}; known: {known}",
                    hook.name,
                ))
            })?;
            // Profile `unset` semantics: container hooks run in a
            // fresh container with no parent env to clear, so the
            // field can't apply — reject. Subprocess hooks inherit
            // the operator's env, so `unset` IS meaningful: yoink
            // calls `Command::env_remove(KEY)` for each entry before
            // spawning the child.
            if !profile.unset.is_empty() && !hook.is_subprocess() {
                return Err(ConfigError::Invalid(format!(
                    "hook `{}` is a container hook but references profile {name:?} which sets \
                     `unset:` — that field needs a parent shell to clear from. Drop `image:`/`tag:` \
                     to make this a subprocess hook, or split the `unset:` keys into a separate \
                     profile that the hook doesn't reference.",
                    hook.name,
                )));
            }
            for key in &profile.include {
                if !hook.secrets.iter().any(|k| k == key) {
                    hook.secrets.push(key.clone());
                }
            }
            for (bundle_key, env_name) in &profile.rename {
                hook.env_from_secrets
                    .entry(env_name.clone())
                    .or_insert_with(|| bundle_key.clone());
            }
        }
        Ok(())
    }

    /// Every service container has its service name as a network
    /// alias. Docker DNS answers a name with every container that has
    /// the alias, so a `network_aliases` entry equal to the name of a
    /// different service mixes the two services on one name. Rejects
    /// such an entry. The proxy name counts as a service name also
    /// before the implicit proxy is injected.
    fn reject_aliases_of_other_services(&self) -> Result<(), ConfigError> {
        for service in &self.services {
            for alias in &service.run.options.network_aliases {
                // DNS names are not case-sensitive.
                if alias.eq_ignore_ascii_case(&service.name) {
                    continue;
                }
                let other = alias.eq_ignore_ascii_case(PROXY_SERVICE_NAME)
                    || self
                        .services
                        .iter()
                        .any(|s| alias.eq_ignore_ascii_case(&s.name));
                if other {
                    return Err(ConfigError::Invalid(format!(
                        "service {:?}: run.options.network_aliases lists {alias:?}, the name \
                         of another service. Every service container has its service name \
                         as a network alias. Use a different alias.",
                        service.name
                    )));
                }
            }
        }
        Ok(())
    }

    /// One warning for each service whose name contains a dot. Its
    /// name is not a DNS alias, see `ServiceConfig::name_alias`.
    fn dotted_name_warnings(&self) -> Vec<String> {
        self.services
            .iter()
            .filter(|s| s.name_alias().is_none())
            .map(|s| {
                format!(
                    "service {:?}: the service name is not a DNS alias, because it contains a \
                     dot. To give it an alias, set run.options.network_aliases (for example [{:?}]).",
                    s.name,
                    s.name.split('.').next().unwrap_or_default()
                )
            })
            .collect()
    }

    /// One warning for each deprecated key that the config sets.
    /// `deploy.strategy` and `deploy.on_failure` parse, but no code
    /// reads them.
    fn deprecated_key_warnings(&self) -> Vec<String> {
        [
            ("deploy.strategy", self.deploy.strategy.is_some()),
            ("deploy.on_failure", self.deploy.on_failure.is_some()),
        ]
        .into_iter()
        .filter(|(_, set)| *set)
        .map(|(key, _)| {
            format!(
                "`{key}` has no effect and will be removed in a later release; \
                 remove it from the config"
            )
        })
        .collect()
    }

    /// The rules of the other hook lists that a `services[].pre_deploy`
    /// hook breaks, as warnings: an empty or a repeated name, a key that
    /// its flavor ignores, and `secrets_profile:`, which yoink resolves
    /// only on top-level hooks. Each such hook runs. An error would stop
    /// a config that deploys today.
    fn service_pre_deploy_warnings(&self) -> Vec<String> {
        let mut warnings = Vec::new();
        for service in &self.services {
            let list = format!("service {:?} pre_deploy", service.name);
            warnings.extend(hook_name_problems(&service.pre_deploy, &list));
            for hook in &service.pre_deploy {
                let subject = format!("{list} hook {:?}", hook.name);
                warnings.extend(
                    ignored_hook_key(hook, &subject).map(|m| format!("{m} yoink ignores the key.")),
                );
                if hook.secrets_profile.is_some() {
                    warnings.push(format!(
                        "{subject} sets `secrets_profile:`, which yoink ignores here: it is only \
                         valid on top-level `hooks.pre_deploy` and `hooks.post_deploy` entries. \
                         List the keys in `secrets:` / `env_from_secrets:` instead."
                    ));
                }
            }
        }
        warnings
    }

    #[allow(clippy::too_many_lines)]
    fn validate(&self) -> Result<(), ConfigError> {
        if self.deploy.networks.is_empty() {
            return Err(ConfigError::Invalid(
                "deploy.networks must declare at least one network".into(),
            ));
        }
        if self.deploy.keep_generations > MAX_KEEP_GENERATIONS {
            return Err(ConfigError::Invalid(format!(
                "deploy.keep_generations must be between 0 and {MAX_KEEP_GENERATIONS}, got {}",
                self.deploy.keep_generations
            )));
        }
        if self.registry.is_some() && !self.registries.is_empty() {
            return Err(ConfigError::Invalid(
                "`registry:` and `registries:` are mutually exclusive; \
                 move the `registry:` block into the `registries:` list"
                    .into(),
            ));
        }
        let mut registry_hosts: BTreeMap<String, &str> = BTreeMap::new();
        for reg in &self.registries {
            let host = crate::base::image::canonical_registry_host(&reg.server);
            if let Some(first) = registry_hosts.insert(host, &reg.server) {
                return Err(ConfigError::Invalid(format!(
                    "registries: `{first}` and `{}` are the same registry; \
                     each registry may appear only once",
                    reg.server
                )));
            }
        }
        // `apply_secrets_profiles_to_hooks` (run by `load_from_path`
        // before `validate`) already calls `validate_secrets_profiles`
        // up front, so a malformed profile is rejected before any
        // hook desugar; no need to re-check here.
        // Empty hosts is permitted at load time — operators may
        // bootstrap a project (e.g. `yoink init --create-ssh-key` then
        // provision + `yoink hosts add`) where the fleet is genuinely
        // empty for a moment. Commands that need a host call
        // `Config::require_hosts` at their own boundary.
        for (i, host) in self.hosts.iter().enumerate() {
            let has_literal = !host.address.trim().is_empty();
            let has_secret = host
                .address_secret
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty());
            match (has_literal, has_secret) {
                (false, false) => {
                    return Err(ConfigError::Invalid(format!(
                        "hosts[{i}]: set either `address:` or `address_secret:`"
                    )));
                }
                (true, true) => {
                    return Err(ConfigError::Invalid(format!(
                        "hosts[{i}]: `address:` and `address_secret:` are mutually exclusive"
                    )));
                }
                _ => {}
            }
            if host.user.trim().is_empty() {
                return Err(ConfigError::Invalid(format!(
                    "hosts[{i}].user must not be empty"
                )));
            }
            if has_literal && let Some(reason) = address_port_error(&host.address, false) {
                return Err(ConfigError::Invalid(format!(
                    "hosts[{i}].address = {:?} {reason}",
                    host.address
                )));
            }
            if host.port == Some(0) {
                return Err(ConfigError::Invalid(format!(
                    "hosts[{i}].port must be in 1-65535"
                )));
            }
        }
        // Duplicate detection runs against whatever identifier is
        // present in the unresolved config — literal addresses are
        // compared directly; sealed addresses are compared by
        // secret-key name (two hosts naming the same address_secret
        // would resolve to the same address). Address resolution
        // happens later via `resolve_host_addresses`.
        let mut host_keys: std::collections::HashSet<String> = std::collections::HashSet::new();
        for host in &self.hosts {
            let key = if !host.address.trim().is_empty() {
                format!("addr:{}", host.address)
            } else if let Some(s) = host.address_secret.as_deref() {
                format!("secret:{s}")
            } else {
                continue; // already errored above
            };
            if !host_keys.insert(key.clone()) {
                let display = key
                    .strip_prefix("addr:")
                    .map(|a| format!("address {a:?}"))
                    .or_else(|| {
                        key.strip_prefix("secret:")
                            .map(|s| format!("address_secret {s:?}"))
                    })
                    .unwrap_or(key);
                return Err(ConfigError::Invalid(format!("duplicate host {display}")));
            }
        }
        let host_addresses: std::collections::HashSet<&str> = self
            .hosts
            .iter()
            .filter(|h| !h.address.trim().is_empty())
            .map(|h| h.address.as_str())
            .collect();

        // Top-level network declarations: each entry must be unique
        // and non-empty. Services can only attach to networks
        // declared here.
        let mut declared_networks: std::collections::HashSet<&str> =
            std::collections::HashSet::new();
        for n in &self.deploy.networks {
            if n.trim().is_empty() {
                return Err(ConfigError::Invalid(
                    "deploy.networks entries must not be empty".into(),
                ));
            }
            if !declared_networks.insert(n.as_str()) {
                return Err(ConfigError::Invalid(format!(
                    "duplicate deploy.networks entry {n:?}"
                )));
            }
        }

        if let Some(SecretsConfig::Age { recipients, .. }) = &self.secrets {
            if recipients.is_empty() {
                // Without recipients, every `yoink secrets edit/seal/rotate`
                // would fail at the encrypt step with a generic "no
                // recipients" error from the sealed module. Catch it at
                // config-load time so the operator sees the actionable
                // message, not the internals.
                return Err(ConfigError::Invalid(
                    "secrets.recipients: must list at least one age public key (age1...) — `yoink secrets key generate` prints one".into(),
                ));
            }
            // Reject typos / malformed keys here too, not when the operator
            // first runs `secrets edit` weeks later.
            for r in recipients {
                crate::sealed::parse_recipient(r).map_err(|e| {
                    ConfigError::Invalid(format!(
                        "secrets.recipients: {r:?} is not a valid age public key: {e}"
                    ))
                })?;
            }
        }

        // Empty services is permitted at load time — operators may
        // bootstrap a project (e.g. `yoink init --create-ssh-key`)
        // and add services later via fragments under `include:`.
        // Commands that need a service call `Config::require_services`
        // at their own boundary.
        // Lower case: DNS names are not case-sensitive, so `api` and
        // `API` would answer to one alias.
        let mut seen_lower = std::collections::HashMap::new();
        let mut seen_names = std::collections::HashSet::new();
        for service in &self.services {
            validate_service_name(&service.name)?;
            seen_names.insert(service.name.as_str());
            if let Some(first) =
                seen_lower.insert(service.name.to_ascii_lowercase(), service.name.as_str())
            {
                return Err(ConfigError::Invalid(if first == service.name {
                    format!("duplicate [[service]] name {:?}", service.name)
                } else {
                    format!(
                        "service names {first:?} and {:?} differ only in case. DNS names are not \
                         case-sensitive, so the two services would have one alias.",
                        service.name
                    )
                }));
            }
            if service.image.trim().is_empty() {
                return Err(ConfigError::Invalid(format!(
                    "service {:?}.image must not be empty",
                    service.name
                )));
            }
            // `tag` is optional in the schema; when absent, the
            // operator must pass it via `--tag` at deploy time. We only
            // reject the explicitly-empty case here (`tag: ""`), which
            // is almost always a typo.
            if service.tag.as_deref().is_some_and(|t| t.trim().is_empty()) {
                return Err(ConfigError::Invalid(format!(
                    "service {:?}.tag is set but empty; remove the field or supply a value",
                    service.name
                )));
            }
            if let Some(subset) = &service.hosts {
                for h in subset {
                    if !host_addresses.contains(h.as_str()) {
                        return Err(ConfigError::Invalid(format!(
                            "service {:?}.hosts references unknown host {h:?}",
                            service.name
                        )));
                    }
                }
            }
            // canonical_domain must be exactly one of `domain:`. Catch
            // the typo case at load time so the renderer doesn't
            // silently skip the redirect.
            if let Some(canonical) = service.canonical_domain.as_deref() {
                let domains: Vec<String> = service
                    .domain
                    .as_ref()
                    .map(DomainSpec::as_list)
                    .unwrap_or_default();
                if !domains.iter().any(|d| d == canonical) {
                    return Err(ConfigError::Invalid(format!(
                        "service {:?}.canonical_domain {canonical:?} must match \
                         one of the entries in `domain:` ({domains:?})",
                        service.name
                    )));
                }
            }
            if service.run.replicas == 0 {
                return Err(ConfigError::Invalid(format!(
                    "service {:?}.run.replicas must be >= 1",
                    service.name
                )));
            }
            if service.run.replicas > 1 && !service.run.publish.is_empty() {
                return Err(ConfigError::Invalid(format!(
                    "service {:?}.run.replicas > 1 is incompatible with publish: \
                     host port bindings are exclusive — only one replica can bind",
                    service.name
                )));
            }
            if let Some(p) = &service.run.healthcheck_path
                && !p.starts_with('/')
            {
                return Err(ConfigError::Invalid(format!(
                    "service {:?}.run.healthcheck_path must start with '/'",
                    service.name
                )));
            }
            if service.run.healthcheck_path.is_some() && service.run.port.is_none() {
                return Err(ConfigError::Invalid(format!(
                    "service {:?}.run.port required when healthcheck_path is set",
                    service.name
                )));
            }
            validate_healthcheck_kind(&service.name, &service.run)?;
            // Parse the values the container spec builder parses, so a
            // bad value fails at load and not inside `yoink up`, after
            // hooks and pulls ran.
            //
            // The synthesized `_proxy` gets its publish list from
            // `proxy.bind:`, so its error names that key.
            let is_proxy = matches!(service.kind, Some(ServiceKind::Proxy));
            if is_proxy && let Err(e) = run_args::parse_port_bindings(&service.run.publish) {
                return Err(ConfigError::Invalid(format!("proxy.bind: {e}")));
            }
            let opts = &service.run.options;
            let checks = [
                (
                    "run.options.memory",
                    opts.memory
                        .as_deref()
                        .and_then(|m| run_args::parse_memory(m).err()),
                ),
                (
                    "run.options.cpus",
                    opts.cpus
                        .as_deref()
                        .and_then(|c| run_args::parse_cpus(c).err()),
                ),
                (
                    "run.publish",
                    if is_proxy {
                        None
                    } else {
                        run_args::parse_port_bindings(&service.run.publish).err()
                    },
                ),
            ];
            if let Some((field, e)) = checks.into_iter().find_map(|(f, e)| e.map(|e| (f, e))) {
                return Err(ConfigError::Invalid(format!(
                    "service {:?}.{field}: {e}",
                    service.name
                )));
            }
            for spec in &service.run.options.devices {
                if let Err(e) = crate::base::run_args::validate_device_spec(spec) {
                    return Err(ConfigError::Invalid(format!(
                        "service {:?}.run.options.devices: {e}",
                        service.name
                    )));
                }
            }
            // A bind whose third field holds no `ro`/`rw` is ambiguous:
            // Docker mounts it read-write, and yoink mounts every other
            // bind read-only. Make the operator choose.
            for bind in &service.run.binds {
                if let Some(opts) = run_args::bind_mode_missing(bind) {
                    return Err(ConfigError::Invalid(bind_without_mode_error(
                        &service.name,
                        bind,
                        opts,
                    )));
                }
            }
            // A `files:` mount is always read-only. `:rw` used to load
            // and then mount read-only without a word; reject it here
            // so `yoink validate` catches it before a deploy does.
            for spec in &service.run.files {
                if has_rw_mode(spec) {
                    return Err(ConfigError::Invalid(format!(
                        "service {:?}.run.files: entry {spec:?} sets `:rw`, but `files:` mounts \
                         are always read-only; use `binds:` or a volume for data the container \
                         must write",
                        service.name
                    )));
                }
                // Docker reads an empty last field as read-write.
                if spec.ends_with(':') {
                    return Err(ConfigError::Invalid(format!(
                        "service {:?}.run.files: entry {spec:?} ends in an empty mode field, \
                         and Docker mounts it read-write; remove the last `:` or end it in `:ro`",
                        service.name
                    )));
                }
            }
            // depends_on validation (refs + duplicates + self). Cycle
            // detection lives in `topo_sort_services` since it needs
            // the full graph anyway.
            let mut seen_deps = std::collections::HashSet::new();
            for dep in &service.depends_on {
                if dep == &service.name {
                    return Err(ConfigError::Invalid(format!(
                        "service {:?}.depends_on lists itself",
                        service.name
                    )));
                }
                if !seen_deps.insert(dep.as_str()) {
                    return Err(ConfigError::Invalid(format!(
                        "service {:?}.depends_on contains duplicate {dep:?}",
                        service.name
                    )));
                }
                // Forward references are fine — every name has been
                // collected into `seen_names` already (this loop's
                // earlier branch).
                if !seen_names.contains(dep.as_str())
                    && !self.services.iter().any(|s| s.name == *dep)
                {
                    return Err(ConfigError::Invalid(format!(
                        "service {:?}.depends_on references unknown service {dep:?}",
                        service.name
                    )));
                }
            }

            if let Some(nets) = &service.networks {
                if nets.is_empty() {
                    return Err(ConfigError::Invalid(format!(
                        "service {:?}.networks is set but empty; remove the field to attach to every \
                         deploy.networks entry",
                        service.name
                    )));
                }
                let mut seen = std::collections::HashSet::new();
                for n in nets {
                    if !declared_networks.contains(n.as_str()) {
                        return Err(ConfigError::Invalid(format!(
                            "service {:?}.networks references undeclared network {n:?} \
                             (declare it under deploy.networks)",
                            service.name
                        )));
                    }
                    if !seen.insert(n.as_str()) {
                        return Err(ConfigError::Invalid(format!(
                            "service {:?}.networks contains duplicate {n:?}",
                            service.name
                        )));
                    }
                }
            }
        }
        self.reject_aliases_of_other_services()?;
        for warning in self
            .dotted_name_warnings()
            .into_iter()
            .chain(self.broad_bind_warnings())
            .chain(self.deprecated_key_warnings())
            .chain(self.service_pre_deploy_warnings())
        {
            tracing::warn!(target: "yoink::config", "{warning}");
        }

        // (depends_on cycle detection deferred to topo_sort_services
        //  which has the full graph in front of it.)

        // Hook shape: container hooks need image+tag, subprocess
        // hooks have neither (they run on the operator's machine
        // with the resolved env merged into a child process).
        for hook in &self.hooks.pre_deploy {
            validate_hook_shape(hook, &format!("hook {:?}", hook.name), &seen_names)?;
        }
        // Post-deploy hooks are new, so they get the full rules in both
        // places: a name, a unique name in their list, the hook shape,
        // and `secrets_profile:` only at the top level (the same place
        // where `pre_deploy` resolves it).
        validate_hook_names(&self.hooks.post_deploy, "hooks.post_deploy")?;
        for hook in &self.hooks.post_deploy {
            validate_hook_shape(
                hook,
                &format!("hooks.post_deploy hook {:?}", hook.name),
                &seen_names,
            )?;
        }
        for service in &self.services {
            let list = format!("service {:?} post_deploy", service.name);
            validate_hook_names(&service.post_deploy, &list)?;
            for hook in &service.post_deploy {
                let subject = format!("{list} hook {:?}", hook.name);
                validate_hook_shape(hook, &subject, &seen_names)?;
                if hook.secrets_profile.is_some() {
                    return Err(ConfigError::Invalid(format!(
                        "{subject} sets `secrets_profile:`, which is only valid on top-level \
                         `hooks.pre_deploy` and `hooks.post_deploy` entries. List the keys in \
                         `secrets:` / `env_from_secrets:` instead."
                    )));
                }
            }
        }

        // A service `pre_deploy` hook gets only the rules without which
        // it cannot run as the config says: an unknown X in `tag: {
        // service: X }` (it fell back to `latest`), `tag:` without
        // `image:` (it ran as a subprocess), and the like. The other
        // rules are warnings, see `service_pre_deploy_warnings`: these
        // configs load today, and their hooks run.
        for service in &self.services {
            for hook in &service.pre_deploy {
                let subject = format!("service {:?} pre_deploy hook {:?}", service.name, hook.name);
                validate_hook_kind(hook, &subject, &seen_names)?;
            }
        }

        // Templates are deliberately not parsed here — minijinja errors
        // surface at fire time as `WebhookFired { ok: false }` so a typo
        // in one template doesn't gate every deploy.
        let mut webhook_names: std::collections::HashSet<&str> = std::collections::HashSet::new();
        for (i, wh) in self.webhooks.iter().enumerate() {
            if wh.name.trim().is_empty() {
                return Err(ConfigError::Invalid(format!(
                    "webhooks[{i}].name must not be empty"
                )));
            }
            if !webhook_names.insert(wh.name.as_str()) {
                return Err(ConfigError::Invalid(format!(
                    "duplicate webhook name {:?}",
                    wh.name
                )));
            }
            if wh.url.trim().is_empty() {
                return Err(ConfigError::Invalid(format!(
                    "webhook {:?}.url must not be empty",
                    wh.name
                )));
            }
            // Full URL parsing happens at fire time, after
            // `${secret:…}` substitution — a sealed value may carry the
            // scheme/host.
            if !(wh.url.starts_with("http://")
                || wh.url.starts_with("https://")
                || wh.url.contains("${secret:"))
            {
                return Err(ConfigError::Invalid(format!(
                    "webhook {:?}.url must be http(s) (got {:?})",
                    wh.name, wh.url
                )));
            }
            if wh.on.is_empty() {
                return Err(ConfigError::Invalid(format!(
                    "webhook {:?}.on must list at least one trigger \
                     (run_started | run_succeeded | run_failed)",
                    wh.name
                )));
            }
            if wh.timeout.is_zero() {
                return Err(ConfigError::Invalid(format!(
                    "webhook {:?}.timeout must be > 0",
                    wh.name
                )));
            }
        }

        Ok(())
    }

    /// Reorder `self.services` so every service appears AFTER every
    /// service in its `depends_on`. Stable: among services whose deps
    /// are all already emitted, the one earliest in the original order
    /// wins. Detects cycles and surfaces them with the names involved.
    ///
    /// Called once at the end of `load_from_path` / `parse_str`, so
    /// every downstream consumer (`reconcile`, `prefetch_images`, the
    /// dashboard, etc.) sees `config.services` in deploy order without
    /// having to know the graph exists.
    fn topo_sort_services(&mut self) -> Result<(), ConfigError> {
        let n = self.services.len();
        if n == 0 {
            return Ok(());
        }

        // Original index for stable tie-breaking.
        let original: std::collections::BTreeMap<String, usize> = self
            .services
            .iter()
            .enumerate()
            .map(|(i, s)| (s.name.clone(), i))
            .collect();

        // Outstanding deps per service (mutated as we emit).
        let mut remaining: Vec<std::collections::BTreeSet<String>> = self
            .services
            .iter()
            .map(|s| s.depends_on.iter().cloned().collect())
            .collect();
        let mut emitted = vec![false; n];
        let mut order: Vec<usize> = Vec::with_capacity(n);

        loop {
            // Pick the earliest-in-original-order service whose deps
            // are all already emitted.
            let next = (0..n).find(|&i| !emitted[i] && remaining[i].is_empty());
            let Some(i) = next else {
                break;
            };
            emitted[i] = true;
            order.push(i);
            let name = self.services[i].name.clone();
            for set in &mut remaining {
                set.remove(&name);
            }
        }

        if order.len() != n {
            // Anything still unemitted is in a cycle. Report the
            // first cycle we can walk so the operator gets a useful
            // pointer instead of "there's a cycle somewhere".
            let stuck: Vec<&str> = (0..n)
                .filter(|&i| !emitted[i])
                .map(|i| self.services[i].name.as_str())
                .collect();
            let cycle = walk_cycle(&self.services, &stuck);
            return Err(ConfigError::Invalid(format!(
                "depends_on cycle detected: {} (services in cycle: {})",
                cycle.join(" → "),
                stuck.join(", "),
            )));
        }

        // Apply the new order.
        let mut sorted: Vec<ServiceConfig> = Vec::with_capacity(n);
        let mut taken = vec![None; n];
        for (slot, src) in self.services.drain(..).enumerate() {
            taken[slot] = Some(src);
        }
        for i in &order {
            sorted.push(taken[*i].take().expect("each index emitted once"));
        }
        self.services = sorted;
        // `original` map is captured for debug-symbol pretty-printing
        // only; binding kept to avoid a "unused" warning loop in case
        // someone later wants to log the before/after.
        let _ = original;
        Ok(())
    }
}

/// Walk one concrete cycle through the `depends_on` graph among a set of
/// services known to be involved in some cycle. Returns names in the
/// order visited, with the start name appearing twice (start … start)
/// so the printed cycle reads naturally.
fn walk_cycle(all: &[ServiceConfig], stuck: &[&str]) -> Vec<String> {
    let stuck_set: std::collections::HashSet<&str> = stuck.iter().copied().collect();
    let by_name: std::collections::HashMap<&str, &ServiceConfig> =
        all.iter().map(|s| (s.name.as_str(), s)).collect();
    let Some(&start) = stuck.first() else {
        return Vec::new();
    };
    let mut path: Vec<String> = vec![start.into()];
    let mut current = start;
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    seen.insert(start.into());
    loop {
        let svc = by_name.get(current).copied();
        let next = svc
            .and_then(|s| s.depends_on.iter().find(|d| stuck_set.contains(d.as_str())))
            .map(String::as_str);
        let Some(next) = next else {
            return path;
        };
        path.push(next.into());
        if !seen.insert(next.into()) {
            return path;
        }
        current = next;
    }
}

impl ServiceConfig {
    /// The set of hosts this service should run on, intersected against
    /// the global [[hosts]] list.
    #[must_use]
    fn applicable_hosts<'a>(&'a self, all: &'a [HostConfig]) -> Vec<&'a HostConfig> {
        match &self.hosts {
            Some(subset) => all
                .iter()
                .filter(|h| subset.iter().any(|addr| addr == &h.address))
                .collect(),
            None => all.iter().collect(),
        }
    }
}

/// The load error for a `run.binds` entry whose third field `opts`
/// holds neither `ro` nor `rw`.
fn bind_without_mode_error(service: &str, bind: &str, opts: &str) -> String {
    if opts.is_empty() {
        format!(
            "service {service:?}.run.binds: bind {bind:?} ends in an empty mode field, and \
             Docker mounts it read-write; add `ro` or `rw` after the last `:`"
        )
    } else {
        format!(
            "service {service:?}.run.binds: bind {bind:?} sets options but no mode; \
             add `ro` or `rw` (e.g. `ro,{opts}` or `rw,{opts}`)"
        )
    }
}

/// The `include:` glob `pattern` as a pattern under `base`. An absolute
/// pattern stays as written. For a relative one, the glob characters in
/// `base` are escaped, so a config directory such as `proj[1]` matches
/// itself literally. The user's pattern is not escaped.
fn glob_under(base: &Path, pattern: &str) -> String {
    if Path::new(pattern).is_absolute() {
        return pattern.to_string();
    }
    let escaped_base = std::path::PathBuf::from(glob::Pattern::escape(&base.to_string_lossy()));
    escaped_base.join(pattern).to_string_lossy().into_owned()
}

fn dest_matched_by_existing_globs(base: &Path, dest: &Path, globs: &[String]) -> bool {
    let abs_dest = if dest.is_absolute() {
        dest.to_path_buf()
    } else {
        base.join(dest)
    };
    globs.iter().any(|pattern| {
        let pat_path = glob_under(base, pattern);
        match glob::Pattern::new(&pat_path) {
            Ok(p) => p.matches_path(&abs_dest),
            Err(_) => false,
        }
    })
}

fn validate_service_name(name: &str) -> Result<(), ConfigError> {
    if name.is_empty() {
        return Err(ConfigError::Invalid(
            "service.name must not be empty".into(),
        ));
    }
    let mut chars = name.chars();
    let first = chars.next().expect("non-empty above");
    if !first.is_ascii_alphanumeric() {
        return Err(ConfigError::Invalid(format!(
            "service.name {name:?} must start with an alphanumeric character"
        )));
    }
    for c in chars {
        if !(c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-')) {
            return Err(ConfigError::Invalid(format!(
                "service.name {name:?} contains invalid character {c:?} (allowed: A-Z a-z 0-9 . _ -)"
            )));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;

    fn lookup<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |name| {
            pairs.iter().find_map(|(k, v)| {
                if *k == name {
                    Some((*v).to_string())
                } else {
                    None
                }
            })
        }
    }

    #[test]
    fn env_expansion_substitutes_braced_var() {
        let out =
            expand_env_vars_with("address: ${HOST_IP}", lookup(&[("HOST_IP", "1.2.3.4")])).unwrap();
        assert_eq!(out, "address: 1.2.3.4");
    }

    #[test]
    fn env_expansion_handles_multiple_and_concatenation() {
        let out = expand_env_vars_with(
            "  - ${HOST_IP}.nip.io\n  - ${OTHER}",
            lookup(&[("HOST_IP", "9.9.9.9"), ("OTHER", "x")]),
        )
        .unwrap();
        assert_eq!(out, "  - 9.9.9.9.nip.io\n  - x");
    }

    #[test]
    fn env_expansion_passes_through_bare_dollar_and_no_braces() {
        // `$HOST_IP` (no braces) and `$$` are left alone — only the
        // unambiguous `${NAME}` form expands.
        let out =
            expand_env_vars_with("price: $5; raw: $HOST_IP", lookup(&[("HOST_IP", "x")])).unwrap();
        assert_eq!(out, "price: $5; raw: $HOST_IP");
    }

    #[test]
    fn env_expansion_unset_var_errors() {
        let err = expand_env_vars_with("addr: ${NOPE}", lookup(&[])).unwrap_err();
        assert!(matches!(err, ConfigError::EnvVarUnset { ref name } if name == "NOPE"));
    }

    #[test]
    fn env_expansion_default_used_when_var_unset() {
        let out = expand_env_vars_with("addr: ${NOPE:-fallback}", lookup(&[])).unwrap();
        assert_eq!(out, "addr: fallback");
    }

    #[test]
    fn env_expansion_default_ignored_when_var_set() {
        let out = expand_env_vars_with(
            "addr: ${HOST_IP:-fallback}",
            lookup(&[("HOST_IP", "1.2.3.4")]),
        )
        .unwrap();
        assert_eq!(out, "addr: 1.2.3.4");
    }

    #[test]
    fn env_expansion_default_can_be_empty() {
        // POSIX shell `${VAR:-}` substitutes empty when unset.
        let out = expand_env_vars_with("addr: ${NOPE:-}", lookup(&[])).unwrap();
        assert_eq!(out, "addr: ");
    }

    #[test]
    fn env_expansion_default_value_is_taken_verbatim() {
        // Default values can contain colons, slashes, dots — anything
        // shell-shaped except the closing `}`. Operators use this for
        // hostnames like `${HOST:-localhost:8080}`.
        let out = expand_env_vars_with("url: ${BASE_URL:-http://localhost:8080/api}", lookup(&[]))
            .unwrap();
        assert_eq!(out, "url: http://localhost:8080/api");
    }

    #[test]
    fn env_expansion_unterminated_brace_errors() {
        let err = expand_env_vars_with("addr: ${HOST", lookup(&[])).unwrap_err();
        assert!(matches!(err, ConfigError::EnvVarSyntax { .. }));
    }

    #[test]
    fn env_expansion_invalid_name_errors() {
        let err = expand_env_vars_with("x: ${1BAD}", lookup(&[("1BAD", "v")])).unwrap_err();
        assert!(matches!(err, ConfigError::EnvVarSyntax { .. }));
        let err = expand_env_vars_with("x: ${HOST-IP}", lookup(&[])).unwrap_err();
        assert!(matches!(err, ConfigError::EnvVarSyntax { .. }));
    }

    #[test]
    fn env_expansion_preserves_utf8() {
        let out = expand_env_vars_with("# tëst — ${V}", lookup(&[("V", "✓")])).unwrap();
        assert_eq!(out, "# tëst — ✓");
    }

    fn minimal() -> &'static str {
        r#"
hosts:
  - address: host-a
    user: deploy

services:
  - name: app-a
    image: registry.example.com/app-a
    tag: latest
    run:
      port: 3000
      healthcheck_path: /health
"#
    }

    /// Round-trip a Config + `ConfigFragment` via `load_from_path`, using a
    /// temp dir so glob expansion against `config_dir` works the same
    /// way it does in production.
    fn write_temp_tree(files: &[(&str, &str)]) -> std::path::PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("yoink-test-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for (rel, body) in files {
            let path = dir.join(rel);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).unwrap();
            }
            std::fs::write(&path, body).unwrap();
        }
        dir
    }

    #[test]
    fn include_glob_appends_services_from_fragments() {
        let dir = write_temp_tree(&[
            (
                "yoink.yaml",
                r#"
deploy:
  networks: [kamal]
hosts:
  - { address: h1, user: root }
include:
  - services/*.yaml
"#,
            ),
            (
                "services/api.yaml",
                r#"
services:
  - name: api
    image: img/api
    tag: v1
    run: { port: 3000, healthcheck_path: /health }
"#,
            ),
            (
                "services/web.yaml",
                r#"
services:
  - name: web
    image: img/web
    tag: v1
    run: { port: 8080, healthcheck_path: /healthz }
hooks:
  pre_deploy:
    - name: migrate
      image: img/api
      tag: { service: api }
      cmd: ["bin/migrate"]
"#,
            ),
        ]);
        let cfg = Config::load_from_path(&dir.join("yoink.yaml")).unwrap();
        let names: Vec<&str> = cfg.services.iter().map(|s| s.name.as_str()).collect();
        // sorted by file name ⇒ api before web
        assert_eq!(names, vec!["api", "web"]);
        assert_eq!(cfg.deploy.networks, vec!["kamal".to_string()]);
        assert_eq!(cfg.hooks.pre_deploy.len(), 1);
        assert_eq!(cfg.hooks.pre_deploy[0].name, "migrate");
    }

    /// Regression: glob characters in the config directory were not
    /// escaped, so a project in `proj[1]` silently skipped its include
    /// fragments, and `include_covers` missed them too.
    #[test]
    fn include_glob_works_in_a_directory_with_glob_characters() {
        let dir = write_temp_tree(&[
            (
                "proj[1]/yoink.yaml",
                r#"
hosts:
  - { address: h1, user: root }
include:
  - services/*.yaml
"#,
            ),
            (
                "proj[1]/services/api.yaml",
                r#"
services:
  - name: api
    image: img/api
    tag: v1
    run: { port: 3000, healthcheck_path: /health }
"#,
            ),
        ]);
        let project = dir.join("proj[1]");
        let cfg = Config::load_from_path(&project.join("yoink.yaml")).unwrap();
        let names: Vec<&str> = cfg.services.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, vec!["api"]);
        assert!(cfg.include_covers(&project.join("services/web.yaml")));
        assert!(cfg.include_covers(Path::new("services/web.yaml")));
    }

    #[test]
    fn include_glob_merges_hosts_from_fragments() {
        let dir = write_temp_tree(&[
            (
                "yoink.yaml",
                r#"
deploy:
  networks: [yoink]
hosts:
  - { address: prod-1, user: deploy }
services:
  - name: a
    image: img
    tag: v1
    run: {}
include:
  - hosts/*.yaml
"#,
            ),
            (
                "hosts/scratch.yaml",
                r#"
hosts:
  - address: 1.2.3.4
    user: root
    ssh_key_secret: DEPLOY_SSH_KEY
"#,
            ),
        ]);
        let cfg = Config::load_from_path(&dir.join("yoink.yaml")).unwrap();
        let addrs: Vec<&str> = cfg.hosts.iter().map(|h| h.address.as_str()).collect();
        assert_eq!(addrs, vec!["prod-1", "1.2.3.4"]);
        let scratch = cfg.hosts.iter().find(|h| h.address == "1.2.3.4").unwrap();
        assert_eq!(scratch.user, "root");
        assert_eq!(scratch.ssh_key_secret.as_deref(), Some("DEPLOY_SSH_KEY"));
    }

    #[test]
    fn duplicate_host_address_across_files_is_rejected() {
        let dir = write_temp_tree(&[
            (
                "yoink.yaml",
                r#"
hosts:
  - { address: 1.2.3.4, user: root }
services:
  - name: a
    image: img
    tag: v1
    run: {}
include:
  - hosts/*.yaml
"#,
            ),
            (
                "hosts/dupe.yaml",
                r#"
hosts:
  - { address: 1.2.3.4, user: deploy }
"#,
            ),
        ]);
        let err = Config::load_from_path(&dir.join("yoink.yaml")).unwrap_err();
        assert!(
            format!("{err}").contains("duplicate host address"),
            "got: {err}"
        );
    }

    #[test]
    fn host_address_secret_only_loads_ok() {
        let dir = write_temp_tree(&[(
            "yoink.yaml",
            r#"
deploy:
  networks: [main]
hosts:
  - { address_secret: PROD_HOST_IP, user: deploy }
secrets:
  provider: age
  recipients: [age1lvc8nwnhjruuaagj99nj3zp0djh7m7tvqs055yfl8mjcahxuvu4sn954gy]
"#,
        )]);
        let cfg = Config::load_from_path(&dir.join("yoink.yaml")).expect("loads");
        assert_eq!(cfg.hosts.len(), 1);
        assert_eq!(cfg.hosts[0].address_secret.as_deref(), Some("PROD_HOST_IP"));
        assert!(cfg.hosts[0].address.is_empty());
        assert!(cfg.any_host_address_sealed());
    }

    #[test]
    fn host_with_neither_address_nor_secret_is_rejected() {
        let dir = write_temp_tree(&[(
            "yoink.yaml",
            r#"
deploy:
  networks: [main]
hosts:
  - { user: deploy }
"#,
        )]);
        let err = Config::load_from_path(&dir.join("yoink.yaml")).unwrap_err();
        let msg = format!("{err}");
        assert!(
            msg.contains("hosts[0]") && msg.contains("address") && msg.contains("address_secret"),
            "got: {err}"
        );
    }

    #[test]
    fn host_with_both_address_and_secret_is_rejected() {
        let dir = write_temp_tree(&[(
            "yoink.yaml",
            r#"
deploy:
  networks: [main]
hosts:
  - { address: 1.2.3.4, address_secret: PROD_HOST_IP, user: deploy }
secrets:
  provider: age
  recipients: [age1lvc8nwnhjruuaagj99nj3zp0djh7m7tvqs055yfl8mjcahxuvu4sn954gy]
"#,
        )]);
        let err = Config::load_from_path(&dir.join("yoink.yaml")).unwrap_err();
        let msg = format!("{err}");
        assert!(msg.contains("mutually exclusive"), "got: {err}");
    }

    #[test]
    fn duplicate_address_secret_across_hosts_is_rejected() {
        let dir = write_temp_tree(&[(
            "yoink.yaml",
            r#"
deploy:
  networks: [main]
hosts:
  - { address_secret: SHARED_KEY, user: deploy }
  - { address_secret: SHARED_KEY, user: deploy }
secrets:
  provider: age
  recipients: [age1lvc8nwnhjruuaagj99nj3zp0djh7m7tvqs055yfl8mjcahxuvu4sn954gy]
"#,
        )]);
        let err = Config::load_from_path(&dir.join("yoink.yaml")).unwrap_err();
        let msg = format!("{err}");
        assert!(msg.contains("duplicate"), "got: {err}");
    }

    /// A mistyped `--host` gave an empty host list, so `yoink pull`,
    /// `networks`, `volumes` and `lock release` did nothing and exited 0.
    #[test]
    fn require_fleet_matching_rejects_an_unknown_host() {
        let cfg = Config::parse_str(
            "hosts:\n  - { address: web-1, user: root }\n  - { address: web-2, user: root }\nservices: []\n",
        )
        .unwrap();
        let err = cfg.require_fleet_matching(Some("web-3")).unwrap_err();
        let msg = err.to_string();
        assert_eq!(msg, "unknown --host \"web-3\"; known: web-1, web-2");
        let one = cfg.require_fleet_matching(Some("web-2")).unwrap();
        assert_eq!(one.len(), 1);
        assert_eq!(one[0].address, "web-2");
        assert_eq!(cfg.require_fleet_matching(None).unwrap().len(), 2);
    }

    /// The known-hosts list showed `address`, which is blank for a host
    /// with `address_secret:` before resolution and the sealed value
    /// after it.
    #[test]
    fn require_fleet_matching_does_not_list_sealed_addresses() {
        let mut cfg = Config::parse_str(
            "hosts:\n  - { address: web-1, user: root }\n  - { address_secret: PROD_HOST, user: root }\nservices: []\n",
        )
        .unwrap();
        let expected = "unknown --host \"web-3\"; known: web-1, <address_secret: PROD_HOST>";
        let err = cfg.require_fleet_matching(Some("web-3")).unwrap_err();
        // Before resolution the --host can be the sealed address.
        assert_eq!(
            err.to_string(),
            format!(
                "{expected}. yoink could not resolve the sealed address of \
                 <address_secret: PROD_HOST>: the secrets bundle did not load, or it does \
                 not have the key"
            )
        );
        // After resolution the address is the secret value.
        cfg.hosts[1].address = "10.0.0.7".into();
        let err = cfg.require_fleet_matching(Some("web-3")).unwrap_err();
        assert_eq!(err.to_string(), expected);
        assert!(!err.to_string().contains("10.0.0.7"));
    }

    /// The error said "invalid config: …" for a wrong flag, and gave an
    /// empty "known:" list when the config declares no hosts.
    #[test]
    fn require_fleet_matching_names_the_flag_and_handles_no_hosts() {
        let cfg = Config::parse_str("hosts: []\nservices: []\n").unwrap();
        let err = cfg.require_fleet_matching(Some("web-1")).unwrap_err();
        assert!(matches!(err, ConfigError::UnknownHost { .. }), "got: {err}");
        assert_eq!(
            err.to_string(),
            "unknown --host \"web-1\"; no hosts declared"
        );
    }

    #[test]
    fn resolve_host_addresses_populates_from_bundle() {
        use crate::base::bundle::SecretsBundle;
        let dir = write_temp_tree(&[(
            "yoink.yaml",
            r#"
deploy:
  networks: [main]
hosts:
  - { address_secret: PROD_HOST_IP, user: deploy }
secrets:
  provider: age
  recipients: [age1lvc8nwnhjruuaagj99nj3zp0djh7m7tvqs055yfl8mjcahxuvu4sn954gy]
"#,
        )]);
        let mut cfg = Config::load_from_path(&dir.join("yoink.yaml")).unwrap();
        let mut values = std::collections::BTreeMap::new();
        values.insert(
            "PROD_HOST_IP".to_string(),
            zeroize::Zeroizing::new("10.0.0.42".to_string()),
        );
        let bundle = SecretsBundle::new(values);
        cfg.resolve_host_addresses(Some(&bundle)).expect("resolves");
        assert_eq!(cfg.hosts[0].address, "10.0.0.42");
    }

    #[test]
    fn resolve_host_addresses_errors_on_missing_key() {
        use crate::base::bundle::SecretsBundle;
        let dir = write_temp_tree(&[(
            "yoink.yaml",
            r#"
deploy:
  networks: [main]
hosts:
  - { address_secret: NOT_IN_BUNDLE, user: deploy }
secrets:
  provider: age
  recipients: [age1lvc8nwnhjruuaagj99nj3zp0djh7m7tvqs055yfl8mjcahxuvu4sn954gy]
"#,
        )]);
        let mut cfg = Config::load_from_path(&dir.join("yoink.yaml")).unwrap();
        let bundle = SecretsBundle::default();
        let err = cfg.resolve_host_addresses(Some(&bundle)).unwrap_err();
        let msg = format!("{err}");
        assert!(
            msg.contains("NOT_IN_BUNDLE") && msg.contains("not found"),
            "got: {err}"
        );
    }

    #[test]
    fn resolve_host_addresses_errors_when_no_bundle_available() {
        let dir = write_temp_tree(&[(
            "yoink.yaml",
            r#"
deploy:
  networks: [main]
hosts:
  - { address_secret: PROD_HOST_IP, user: deploy }
secrets:
  provider: age
  recipients: [age1lvc8nwnhjruuaagj99nj3zp0djh7m7tvqs055yfl8mjcahxuvu4sn954gy]
"#,
        )]);
        let mut cfg = Config::load_from_path(&dir.join("yoink.yaml")).unwrap();
        let err = cfg.resolve_host_addresses(None).unwrap_err();
        let msg = format!("{err}");
        assert!(
            msg.contains("PROD_HOST_IP") && msg.contains("requires a sealed-secrets bundle"),
            "got: {err}"
        );
    }

    #[test]
    fn resolve_host_addresses_is_noop_for_literal_hosts() {
        let dir = write_temp_tree(&[(
            "yoink.yaml",
            r#"
deploy:
  networks: [main]
hosts:
  - { address: 1.2.3.4, user: root }
"#,
        )]);
        let mut cfg = Config::load_from_path(&dir.join("yoink.yaml")).unwrap();
        // Literal-only fleet — resolve should be a no-op even with no bundle.
        cfg.resolve_host_addresses(None).expect("noop ok");
        assert_eq!(cfg.hosts[0].address, "1.2.3.4");
        assert!(!cfg.any_host_address_sealed());
    }

    /// Regression: when `Config::load_from_path` is called with a
    /// bare filename like `"yoink.yaml"`, `path.parent()` returns
    /// `Some("")` — an empty `PathBuf` — and `config_dir` lands as
    /// `Some(empty)`. Joining that empty base with a relative include
    /// pattern produced `services/*.yaml` (no `./` prefix), which the
    /// `glob` crate matched on darwin but not on linux/glibc. The fix
    /// is to treat an empty `config_dir` the same as `None` and fall
    /// back to `.` so the joined pattern is always cwd-anchored.
    /// See issue #79.
    #[test]
    fn include_glob_resolves_when_config_dir_is_empty() {
        struct CwdGuard(std::path::PathBuf);
        impl Drop for CwdGuard {
            fn drop(&mut self) {
                let _ = std::env::set_current_dir(&self.0);
            }
        }
        let dir = write_temp_tree(&[
            (
                "yoink.yaml",
                r#"
hosts:
  - { address: h1, user: root }
include:
  - services/*.yaml
"#,
            ),
            (
                "services/api.yaml",
                r#"
services:
  - name: api
    image: img/api
    tag: v1
    run: { port: 3000, healthcheck_path: /health }
"#,
            ),
        ]);
        // Run the fragment-merge from inside the temp dir with the
        // exact "bare filename" config path that operators type into
        // their shell. `set_current_dir` is process-global so this
        // test must not run alongside others that also tweak cwd —
        // none currently do. RAII guard restores even on panic so a
        // load failure can't leave the test runner with a dangling cwd.
        let _guard = CwdGuard(std::env::current_dir().unwrap());
        std::env::set_current_dir(&dir).unwrap();
        let cfg = Config::load_from_path(std::path::Path::new("yoink.yaml")).unwrap();
        let names: Vec<&str> = cfg.services.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, vec!["api"]);
    }

    #[test]
    fn include_glob_with_zero_matches_is_ok() {
        let dir = write_temp_tree(&[(
            "yoink.yaml",
            r#"
hosts:
  - { address: h1, user: root }
services:
  - name: a
    image: img
    tag: v1
    run: {}
include:
  - "missing/*.yaml"
"#,
        )]);
        let cfg = Config::load_from_path(&dir.join("yoink.yaml")).unwrap();
        assert_eq!(cfg.services.len(), 1);
    }

    #[test]
    fn duplicate_service_across_files_is_rejected() {
        let dir = write_temp_tree(&[
            (
                "yoink.yaml",
                r#"
hosts:
  - { address: h1, user: root }
services:
  - name: dupe
    image: img
    tag: v1
    run: {}
include:
  - "fragments/*.yaml"
"#,
            ),
            (
                "fragments/dupe.yaml",
                r#"
services:
  - name: dupe
    image: img
    tag: v2
    run: {}
"#,
            ),
        ]);
        let err = Config::load_from_path(&dir.join("yoink.yaml")).unwrap_err();
        assert!(format!("{err}").contains("dupe"), "got: {err}");
    }

    #[test]
    fn malformed_age_recipient_rejected_at_load() {
        let yaml = r#"
hosts:
  - { address: h1, user: root }
secrets:
  provider: age
  recipients: [age1notreal]
services:
  - name: api
    image: img
    tag: v1
    run: {}
"#;
        let err = Config::parse_str(yaml).unwrap_err();
        let msg = format!("{err}");
        assert!(
            msg.contains("age1notreal") && msg.contains("not a valid age public key"),
            "got: {msg}"
        );
    }

    #[test]
    fn canonical_domain_must_match_a_domain_entry() {
        let yaml = r#"
hosts:
  - { address: h1, user: root }
services:
  - name: web
    image: img
    tag: v1
    domain: [example.com, www.example.com]
    canonical_domain: typo.example.com
    tls: off
    run: { port: 8080, healthcheck_path: / }
"#;
        let err = Config::parse_str(yaml).unwrap_err();
        let msg = format!("{err}");
        assert!(
            msg.contains("canonical_domain") && msg.contains("typo.example.com"),
            "got: {msg}"
        );
    }

    #[test]
    fn canonical_domain_matching_one_entry_passes() {
        let yaml = r#"
hosts:
  - { address: h1, user: root }
services:
  - name: web
    image: img
    tag: v1
    domain: [example.com, www.example.com]
    canonical_domain: example.com
    tls: off
    run: { port: 8080, healthcheck_path: / }
"#;
        Config::parse_str(yaml).unwrap();
    }

    #[test]
    fn parses_minimal() {
        let c = Config::parse_str(minimal()).unwrap();
        assert_eq!(c.deploy.networks, vec!["yoink".to_string()]);
        assert_eq!(c.hosts.len(), 1);
        assert_eq!(c.services.len(), 1);
        assert_eq!(c.services[0].name, "app-a");
        assert_eq!(c.services[0].tag.as_deref(), Some("latest"));
        assert_eq!(c.services[0].run.port, Some(3000));
        assert_eq!(
            c.services[0].run.healthcheck_path.as_deref(),
            Some("/health")
        );
        assert!(c.hooks.pre_deploy.is_empty());
    }

    #[test]
    fn parses_multiple_services() {
        let s = r#"
hosts:
  - { address: host-a, user: root }

services:
  - name: api
    image: registry/bt-api
    tag: a1b2c3d
    run:
      port: 8080
      healthcheck_path: /health
  - name: caddy
    image: caddy
    tag: 2-alpine
    run:
      publish: ["80:80", "443:443"]
      binds: ["/root/certs:/certs:ro"]
      volumes: ["caddy-data:/data"]
      options:
        cap_drop: [ALL]
        cap_add: [NET_BIND_SERVICE]
"#;
        let c = Config::parse_str(s).unwrap();
        assert_eq!(c.services.len(), 2);
        assert_eq!(c.services[0].name, "api");
        assert_eq!(c.services[1].name, "caddy");
        assert_eq!(c.services[1].run.publish, vec!["80:80", "443:443"]);
        assert_eq!(c.services[1].run.binds, vec!["/root/certs:/certs:ro"]);
        assert_eq!(c.services[1].run.volumes, vec!["caddy-data:/data"]);
        assert_eq!(c.services[1].run.options.cap_drop, vec!["ALL"]);
        assert!(c.services[1].run.healthcheck_path.is_none());
    }

    #[test]
    fn parses_pre_deploy_hooks() {
        let s = r#"
hosts:
  - { address: h, user: u }

services:
  - name: api
    image: i
    tag: v1
    run: { port: 8080, healthcheck_path: /h }

hooks:
  pre_deploy:
    - name: bt-migrate
      image: registry/bt-api
      tag: { service: api }
      entrypoint: [/usr/local/bin/bt-migrate]
      secrets: [DATABASE_MIGRATE_URL]
    - name: auth-migrate
      image: registry/bt-web
      tag: latest
      entrypoint: [node]
      cmd: [/app/dist/server/migrate.js]
"#;
        let c = Config::parse_str(s).unwrap();
        assert_eq!(c.hooks.pre_deploy.len(), 2);
        assert_eq!(c.hooks.pre_deploy[0].name, "bt-migrate");
        assert!(matches!(
            c.hooks.pre_deploy[0].tag,
            Some(HookTag::Ref { ref service }) if service == "api"
        ));
        assert!(matches!(
            c.hooks.pre_deploy[1].tag,
            Some(HookTag::Literal(ref t)) if t == "latest"
        ));
    }

    #[test]
    fn rejects_unknown_top_level_field() {
        let bad = format!("{}\nzomg: true\n", minimal());
        let err = Config::parse_str(&bad).unwrap_err();
        assert!(matches!(err, ConfigError::Parse(_)));
    }

    #[test]
    fn rejects_duplicate_service_names() {
        let s = r#"
hosts:
  - { address: h, user: u }

services:
  - name: api
    image: i
    tag: v1
    run: { port: 8080, healthcheck_path: /h }
  - name: api
    image: i
    tag: v2
    run: { port: 8081, healthcheck_path: /h }
"#;
        let err = Config::parse_str(s).unwrap_err();
        assert!(matches!(err, ConfigError::Invalid(s) if s.contains("duplicate")));
    }

    /// The service name is a network alias of every service container.
    /// An alias equal to the name of a different service (or the proxy)
    /// would answer for that service too.
    #[test]
    fn rejects_a_network_alias_that_names_another_service() {
        let yaml = |alias: &str| {
            format!(
                "hosts: [{{ address: h, user: u }}]\nservices:\n  - name: api\n    image: i\n    \
                 tag: v1\n    run: {{ port: 8080, options: {{ network_aliases: [{alias}] }} }}\n  \
                 - name: worker\n    image: i\n    tag: v1\n    run: {{}}\n"
            )
        };
        // DNS names are not case-sensitive: `Worker` is `worker`.
        for alias in ["worker", "yoink-proxy", "Worker", "YOINK-PROXY"] {
            let msg = Config::parse_str(&yaml(alias))
                .expect_err(alias)
                .to_string();
            assert!(
                msg.contains(&format!(
                    "service \"api\": run.options.network_aliases lists \"{alias}\", the name of \
                     another service"
                )),
                "got: {msg}"
            );
        }
        // Its own name and a free name are fine.
        Config::parse_str(&yaml("api")).expect("own name");
        Config::parse_str(&yaml("API")).expect("own name in upper case");
        Config::parse_str(&yaml("backend")).expect("free name");
    }

    /// Two service names that differ only in case have one DNS alias:
    /// DNS names are not case-sensitive. Config load rejects them.
    #[test]
    fn rejects_service_names_that_differ_only_in_case() {
        let msg = Config::parse_str(
            "hosts: [{ address: h, user: u }]\nservices:\n  - name: api\n    image: i\n    \
             tag: v1\n    run: {}\n  - name: API\n    image: i\n    tag: v1\n    run: {}\n",
        )
        .expect_err("case-only difference")
        .to_string();
        assert!(
            msg.contains("service names \"api\" and \"API\" differ only in case"),
            "got: {msg}"
        );
    }

    /// A service name with a dot (`auth.example.com`) is valid, but it
    /// is not a DNS alias: it would hide the public hostname on the
    /// network. Config load warns and names `network_aliases`.
    #[test]
    fn dotted_service_name_is_not_an_alias_and_warns() {
        let cfg = Config::parse_str(
            "hosts: [{ address: h, user: u }]\nservices:\n  - name: auth.example.com\n    \
             image: i\n    tag: v1\n    run: {}\n  - name: api\n    image: i\n    tag: v1\n    \
             run: {}\n",
        )
        .expect("a dotted name is valid");
        let auth = cfg.service("auth.example.com").unwrap();
        assert_eq!(auth.name_alias(), None);
        assert_eq!(cfg.service("api").unwrap().name_alias(), Some("api"));
        assert_eq!(
            cfg.dotted_name_warnings(),
            [
                "service \"auth.example.com\": the service name is not a DNS alias, because it \
              contains a dot. To give it an alias, set run.options.network_aliases (for example \
              [\"auth\"])."
            ]
        );
    }

    /// `deploy.keep_generations` defaults to 1 with and without a
    /// `deploy:` block, accepts 0 to 20, and needs no `networks` next
    /// to it. `networks: []` is still an error.
    #[test]
    fn keep_generations_default_bounds_and_networks() {
        let base = "hosts: [{ address: h, user: u }]\nservices:\n  - name: api\n    \
                    image: i\n    tag: v1\n    run: {}\n";
        let cfg = Config::parse_str(base).unwrap();
        assert_eq!(cfg.deploy.keep_generations, 1);
        assert_eq!(cfg.deploy.networks, ["yoink"]);

        let with_networks = format!("deploy:\n  networks: [app]\n{base}");
        let cfg = Config::parse_str(&with_networks).unwrap();
        assert_eq!(cfg.deploy.keep_generations, 1);
        assert_eq!(cfg.deploy.networks, ["app"]);

        for n in [0u8, 3, MAX_KEEP_GENERATIONS] {
            let only_keep = format!("deploy:\n  keep_generations: {n}\n{base}");
            let cfg = Config::parse_str(&only_keep).unwrap();
            assert_eq!(cfg.deploy.keep_generations, n);
            assert_eq!(cfg.deploy.networks, ["yoink"]);
        }

        let too_many = format!("deploy:\n  keep_generations: 21\n{base}");
        let err = Config::parse_str(&too_many).unwrap_err().to_string();
        assert!(
            err.contains("deploy.keep_generations must be between 0 and 20, got 21"),
            "{err}"
        );
        for bad in ["-1", "300", "two"] {
            let cfg = format!("deploy:\n  keep_generations: {bad}\n{base}");
            assert!(Config::parse_str(&cfg).is_err(), "{bad} must not parse");
        }

        let empty = format!("deploy:\n  networks: []\n{base}");
        let err = Config::parse_str(&empty).unwrap_err().to_string();
        assert!(err.contains("at least one network"), "{err}");
    }

    /// `deploy.strategy` and `deploy.on_failure` parse, but nothing
    /// reads them. A config that sets them still loads, with one
    /// warning for each key. A config without them gets no warning.
    #[test]
    fn deprecated_deploy_keys_load_and_warn() {
        let base = "hosts: [{ address: h, user: u }]\nservices:\n  - name: api\n    \
                    image: i\n    tag: v1\n    run: {}\n";
        let cfg = Config::parse_str(base).unwrap();
        assert!(cfg.deprecated_key_warnings().is_empty());

        let both = format!(
            "deploy:\n  networks: [yoink]\n  strategy: rolling\n  on_failure: continue\n{base}"
        );
        let cfg = Config::parse_str(&both).expect("the deprecated keys still parse");
        assert_eq!(cfg.deploy.strategy, Some(Strategy::Rolling));
        assert_eq!(cfg.deploy.on_failure, Some(OnFailure::Continue));
        assert_eq!(
            cfg.deprecated_key_warnings(),
            [
                "`deploy.strategy` has no effect and will be removed in a later release; \
                 remove it from the config",
                "`deploy.on_failure` has no effect and will be removed in a later release; \
                 remove it from the config",
            ]
        );

        // The default value set explicitly is still a set key.
        let one = format!("deploy:\n  networks: [yoink]\n  on_failure: halt\n{base}");
        let warnings = Config::parse_str(&one).unwrap().deprecated_key_warnings();
        assert_eq!(warnings.len(), 1);
        assert!(
            warnings[0].starts_with("`deploy.on_failure`"),
            "{warnings:?}"
        );

        // A value outside the enum is still a parse error.
        let bad = format!("deploy:\n  networks: [yoink]\n  strategy: canary\n{base}");
        assert!(Config::parse_str(&bad).is_err());
    }

    #[test]
    fn empty_services_is_valid_at_load_time() {
        // Symmetric to `empty_hosts_is_valid_at_load_time`. Operators
        // bootstrapping a project may have an empty service list briefly.
        let s = "hosts:\n  - { address: h, user: u }\nservices: []\n";
        let cfg = Config::parse_str(s).expect("empty services should parse cleanly");
        assert!(cfg.services.is_empty());
        let err = cfg.require_services().unwrap_err();
        let msg = format!("{err}");
        assert!(msg.contains("no services configured"), "got: {msg}");
    }

    #[test]
    fn empty_hosts_is_valid_at_load_time() {
        // Operators may have a config without hosts during bootstrap
        // (init → provision → `yoink hosts add`). Load-time validation
        // accepts the empty fleet; commands that need a host call
        // `Config::require_hosts` themselves.
        let s = r#"
hosts: []
services:
  - { name: x, image: i, tag: v1, run: { port: 1 } }
"#;
        let cfg = Config::parse_str(s).expect("empty hosts should parse cleanly");
        assert!(cfg.hosts.is_empty());
        let err = cfg.require_hosts().unwrap_err();
        let msg = format!("{err}");
        assert!(msg.contains("no hosts configured"), "got: {msg}");
    }

    #[test]
    fn rejects_healthcheck_path_without_port() {
        let s = r#"
hosts:
  - { address: h, user: u }
services:
  - name: x
    image: i
    tag: v1
    run: { healthcheck_path: /h }
"#;
        let err = Config::parse_str(s).unwrap_err();
        assert!(matches!(err, ConfigError::Invalid(m) if m.contains("port required")));
    }

    fn parse_run(run: &str) -> Result<Config, ConfigError> {
        Config::parse_str(&format!(
            "hosts:\n  - {{ address: h, user: u }}\nservices:\n  - {{ name: x, image: i, tag: v1, run: {run} }}\n"
        ))
    }

    #[test]
    fn healthcheck_cmd_needs_no_port() {
        let cfg = parse_run(r#"{ healthcheck_cmd: ["pg_isready", "-U", "postgres"] }"#).unwrap();
        let run = &cfg.services[0].run;
        assert_eq!(
            run.healthcheck_cmd.as_deref(),
            Some(
                ["pg_isready", "-U", "postgres"]
                    .map(String::from)
                    .as_slice()
            )
        );
        assert_eq!(run.port, None);
        assert_eq!(run.healthcheck, None);
    }

    #[test]
    fn healthcheck_docker_parses() {
        let cfg = parse_run("{ healthcheck: docker }").unwrap();
        assert_eq!(
            cfg.services[0].run.healthcheck,
            Some(HealthcheckMode::Docker)
        );
        assert!(parse_run("{ healthcheck: http }").is_err());
    }

    /// `healthcheck_path: null` means no path, as before. It is not an
    /// explicit path, so it combines with a command.
    #[test]
    fn null_healthcheck_path_combines_with_a_command() {
        let cfg = parse_run(r#"{ port: 5432, healthcheck_path: null, healthcheck_cmd: ["true"] }"#)
            .unwrap();
        assert_eq!(cfg.services[0].run.healthcheck_path, None);
    }

    /// Regression: `healthcheck_path` with a command or Docker health
    /// was an error, so the Caddy active health check moved to `/`.
    #[test]
    fn healthcheck_path_combines_with_a_command_or_docker_health() {
        for run in [
            r#"{ port: 80, healthcheck_path: /h, healthcheck_cmd: ["true"] }"#,
            "{ port: 80, healthcheck_path: /h, healthcheck: docker }",
        ] {
            let cfg = parse_run(run).unwrap_or_else(|e| panic!("{run}: {e}"));
            assert_eq!(cfg.services[0].run.healthcheck_path.as_deref(), Some("/h"));
        }
    }

    #[test]
    fn rejects_a_command_with_docker_health() {
        let run = r#"{ healthcheck_cmd: ["true"], healthcheck: docker }"#;
        let err = parse_run(run).unwrap_err();
        assert!(
            matches!(&err, ConfigError::Invalid(m)
                if m.contains("healthcheck_cmd and healthcheck") && m.contains("set only one")),
            "got {err}"
        );
    }

    #[test]
    fn rejects_empty_healthcheck_cmd() {
        for run in ["{ healthcheck_cmd: [] }", r#"{ healthcheck_cmd: [""] }"#] {
            let err = parse_run(run).unwrap_err();
            assert!(
                matches!(&err, ConfigError::Invalid(m) if m.contains("healthcheck_cmd must name a program")),
                "{run}: got {err}"
            );
        }
    }

    fn config_with_bind(bind: &str) -> String {
        format!(
            r#"
hosts:
  - {{ address: h, user: u }}
services:
  - name: db
    image: i
    tag: v1
    run:
      binds:
        - "{bind}"
"#
        )
    }

    /// Regression: a bind with options but no mode (`:Z`) loaded and
    /// was mounted read-only, while Docker reads it as read-write. It
    /// is now a load error that names the service and the bind.
    #[test]
    fn rejects_a_bind_with_options_but_no_mode() {
        for (bind, opts) in [
            ("/srv/pg:/data:Z", "Z"),
            ("/srv/pg:/data:z", "z"),
            ("/srv/pg:/data:rshared", "rshared"),
            ("/srv/pg:/data:nocopy", "nocopy"),
            ("/srv/pg:/data:Z,rshared", "Z,rshared"),
        ] {
            let err = Config::parse_str(&config_with_bind(bind)).unwrap_err();
            assert_eq!(
                err.to_string(),
                format!(
                    "invalid config: service \"db\".run.binds: bind \"{bind}\" sets options but \
                     no mode; add `ro` or `rw` (e.g. `ro,{opts}` or `rw,{opts}`)"
                )
            );
        }
    }

    /// An empty third field (`${VAR:-}` expanded to nothing) is read
    /// as read-write by Docker. It is a load error too.
    #[test]
    fn rejects_a_bind_with_an_empty_mode_field() {
        let err = parse_via_temp(&config_with_bind("/etc/app:/etc/app:")).unwrap_err();
        assert_eq!(
            err.to_string(),
            "invalid config: service \"db\".run.binds: bind \"/etc/app:/etc/app:\" ends in an \
             empty mode field, and Docker mounts it read-write; add `ro` or `rw` after the last `:`"
        );
    }

    #[test]
    fn accepts_binds_with_a_mode_or_no_third_field() {
        for bind in [
            "/srv/pg:/data",
            "/srv/pg:/data:ro",
            "/srv/pg:/data:rw",
            "/srv/pg:/data:ro,Z",
            "/srv/pg:/data:Z,rw",
        ] {
            Config::parse_str(&config_with_bind(bind)).unwrap();
        }
    }

    fn config_with_files_entry(entry: &str) -> String {
        format!(
            r#"
hosts:
  - {{ address: h, user: u }}
services:
  - name: api
    image: i
    tag: v1
    run:
      files:
        - "{entry}"
"#
        )
    }

    #[test]
    fn rejects_rw_on_a_files_entry() {
        let s = config_with_files_entry("./data.json:/app/data.json:rw");
        let err = Config::parse_str(&s).unwrap_err();
        assert_eq!(
            err.to_string(),
            "invalid config: service \"api\".run.files: entry \"./data.json:/app/data.json:rw\" \
             sets `:rw`, but `files:` mounts are always read-only; use `binds:` or a volume for \
             data the container must write"
        );
    }

    /// Regression: only a spec that ended in exactly `:rw` was
    /// rejected, so `:rw,Z` loaded and mounted writable. Any `rw`
    /// token in the options is now rejected.
    #[test]
    fn rejects_an_rw_token_among_the_options_of_a_files_entry() {
        for entry in [
            "./app.conf:/etc/app.conf:rw,Z",
            "./app.conf:/etc/app.conf:Z,rw",
        ] {
            let err = Config::parse_str(&config_with_files_entry(entry)).unwrap_err();
            assert!(
                matches!(&err, ConfigError::Invalid(m) if m.contains("sets `:rw`")),
                "{entry}: {err}"
            );
        }
        for entry in [
            "./app.conf:/etc/app.conf",
            "./app.conf:/etc/app.conf:ro",
            "./app.conf:/etc/app.conf:ro,Z",
            "./app.conf:/etc/app.conf:Z",
        ] {
            Config::parse_str(&config_with_files_entry(entry)).unwrap();
        }
    }

    /// An empty last field mounts read-write in Docker, so a `files:`
    /// entry like that is rejected too.
    #[test]
    fn rejects_an_empty_mode_field_on_a_files_entry() {
        let err =
            Config::parse_str(&config_with_files_entry("./app.conf:/etc/app.conf:")).unwrap_err();
        assert!(
            matches!(&err, ConfigError::Invalid(m) if m.contains("empty mode field")),
            "{err}"
        );
    }

    /// Same check through `Config::load_from_path`, the path that
    /// `yoink validate` and every deploy command load the config with.
    #[test]
    fn load_from_path_rejects_rw_on_a_files_entry() {
        let s = config_with_files_entry("./data.json:/app/data.json:rw");
        let err = parse_via_temp(&s).unwrap_err();
        assert!(
            matches!(&err, ConfigError::Invalid(m)
                if m.contains("service \"api\".run.files") && m.contains("always read-only")),
            "{err}"
        );
    }

    #[test]
    fn accepts_files_entry_with_no_mode_and_with_ro() {
        Config::parse_str(&config_with_files_entry("./c.yaml:/etc/c.yaml")).unwrap();
        Config::parse_str(&config_with_files_entry("./c.yaml:/etc/c.yaml:ro")).unwrap();
    }

    #[test]
    fn rejects_unknown_secret_provider() {
        let s = r#"
hosts:
  - { address: h, user: u }

services:
  - name: x
    image: i
    tag: v1
    run: { port: 1 }

secrets:
  provider: vault
  project_id: p
  environment: prod
"#;
        // `SecretsConfig` is a tagged enum (`#[serde(tag = "provider")]`);
        // an unknown discriminator like "vault" fails during serde
        // deserialization, so this surfaces as a Parse error (not a
        // post-parse validate error). Either branch confirms bogus
        // providers don't load — the test only cares that they don't.
        let err = Config::parse_str(s).unwrap_err();
        assert!(matches!(
            err,
            ConfigError::Parse(_) | ConfigError::Invalid(_)
        ));
    }

    #[test]
    fn rejects_hook_tag_ref_to_unknown_service() {
        let s = r#"
hosts:
  - { address: h, user: u }

services:
  - name: api
    image: i
    tag: v1
    run: { port: 1 }

hooks:
  pre_deploy:
    - name: x
      image: i
      tag: { service: nope }
"#;
        let err = Config::parse_str(s).unwrap_err();
        assert!(matches!(err, ConfigError::Invalid(m) if m.contains("references unknown service")));
    }

    /// Service-scoped hooks get the same check: a typo used to load
    /// and then resolve to `latest` at deploy time.
    #[test]
    fn rejects_service_hook_tag_ref_to_unknown_service() {
        let config = |target: &str| {
            format!(
                r"
hosts:
  - {{ address: h, user: u }}

services:
  - name: migrations
    image: m
    tag: v1
    run: {{ port: 1 }}
  - name: api
    image: i
    tag: v1
    run: {{ port: 1 }}
    pre_deploy:
      - name: x
        image: m
        tag: {{ service: {target} }}
"
            )
        };
        let err = Config::parse_str(&config("migratoins")).unwrap_err();
        assert!(matches!(
            err,
            ConfigError::Invalid(m)
                if m.contains("service \"api\" pre_deploy hook \"x\".tag references unknown service \"migratoins\"")
        ));
        // A later-declared or earlier-declared known service is fine.
        Config::parse_str(&config("migrations")).unwrap();
        Config::parse_str(&config("api")).unwrap();
    }

    /// Config load checks `proxy.bind:` with the publish parser and
    /// names the key in the error. Before bracketed IPv6 parsed, the
    /// synthesized `_proxy` was not checked, so a bad bind failed only
    /// at deploy.
    #[test]
    fn proxy_bind_is_checked_at_load() {
        let config = |bind: &str| {
            format!(
                r#"
hosts:
  - {{ address: host-a, user: u }}
proxy: {{ bind: "{bind}", email: ops@example.com }}
services:
  - name: api
    image: i
    tag: v1
    domain: api.example.com
    run: {{ port: 3000 }}
"#
            )
        };
        for bind in ["[::1]", "127.0.0.1", "100.64.0.1"] {
            Config::parse_str(&config(bind)).unwrap_or_else(|e| panic!("{bind}: {e}"));
        }
        for (bind, want) in [("::1", "in brackets"), ("tailnet", "invalid publish spec")] {
            let err = Config::parse_str(&config(bind)).unwrap_err().to_string();
            assert!(
                err.starts_with("invalid config: proxy.bind: "),
                "{bind}: {err}"
            );
            assert!(err.contains(want), "{bind}: {err}");
        }
    }

    /// Regression: `run.options.memory`, `run.options.cpus` and
    /// `run.publish` were parsed only by the container spec builder,
    /// so a bad value failed inside `yoink up` after hooks and pulls.
    #[test]
    fn bad_run_option_values_fail_at_load() {
        let with = |line: &str| {
            format!(
                r#"
hosts:
  - {{ address: host-a, user: u }}
services:
  - name: x
    image: i
    tag: v1
    run:
      port: 1
      {line}
"#
            )
        };
        for (line, field) in [
            ("options: { memory: 512MB }", "run.options.memory"),
            ("options: { memory: -512m }", "run.options.memory"),
            ("options: { cpus: lots }", "run.options.cpus"),
            ("publish: [\"80\"]", "run.publish"),
        ] {
            let err = Config::parse_str(&with(line)).unwrap_err().to_string();
            assert!(err.contains(field), "{line}: {err}");
        }
        for line in [
            "options: { memory: 512m, cpus: \"1.5\" }",
            "options: { memory: \"0\" }",
            "publish: [\"127.0.0.1:8080:80/tcp\"]",
        ] {
            Config::parse_str(&with(line)).unwrap_or_else(|e| panic!("{line}: {e}"));
        }
    }

    #[test]
    fn applicable_hosts_filters_subset() {
        let s = r#"
hosts:
  - { address: host-a, user: u }
  - { address: host-b, user: u }

services:
  - name: x
    image: i
    tag: v1
    hosts: [host-a]
    run: { port: 1 }
"#;
        let c = Config::parse_str(s).unwrap();
        let applicable = c.services[0].applicable_hosts(&c.hosts);
        assert_eq!(applicable.len(), 1);
        assert_eq!(applicable[0].address, "host-a");
    }

    fn cfg_with_services(spec: &[(&str, &[&str])]) -> Config {
        use std::fmt::Write as _;
        let mut s = String::from("hosts:\n  - { address: h, user: u }\nservices:\n");
        for (name, deps) in spec {
            let _ = write!(
                s,
                "  - name: {name}\n    image: i\n    tag: v\n    run: {{ port: 1 }}\n",
            );
            if !deps.is_empty() {
                s.push_str("    depends_on: [");
                s.push_str(&deps.join(", "));
                s.push_str("]\n");
            }
        }
        Config::parse_str(&s).expect("config must parse")
    }

    #[test]
    fn normalize_splits_inline_digest_into_image_and_tag() {
        let s = r#"
hosts:
  - { address: h, user: u }
services:
  - name: api
    image: registry.example.com/bt-api@sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef
    run: { port: 1 }
"#;
        let cfg = Config::parse_str(s).expect("config must parse");
        let svc = &cfg.services[0];
        assert_eq!(svc.image, "registry.example.com/bt-api");
        assert_eq!(
            svc.tag.as_deref(),
            Some("sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef")
        );
    }

    #[test]
    fn normalize_rejects_inline_digest_when_tag_already_set() {
        let s = r#"
hosts:
  - { address: h, user: u }
services:
  - name: api
    image: registry.example.com/bt-api@sha256:abcd
    tag: sha256:ef01
    run: { port: 1 }
"#;
        let err = Config::parse_str(s).unwrap_err();
        assert!(matches!(err, ConfigError::Invalid(s) if s.contains("pick one form")));
    }

    #[test]
    fn normalize_rejects_non_sha256_inline_digest() {
        let s = r#"
hosts:
  - { address: h, user: u }
services:
  - name: api
    image: registry.example.com/bt-api@latest
    run: { port: 1 }
"#;
        let err = Config::parse_str(s).unwrap_err();
        assert!(matches!(err, ConfigError::Invalid(s) if s.contains("only `@sha256:")));
    }

    #[test]
    fn topo_sort_preserves_order_when_no_deps() {
        let cfg = cfg_with_services(&[("a", &[]), ("b", &[]), ("c", &[])]);
        let names: Vec<&str> = cfg.services.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, vec!["a", "b", "c"]);
    }

    #[test]
    fn topo_sort_orders_dependents_after_dependencies() {
        // Declared order: api, redis, otel; api depends on the other two.
        // Sort should place redis + otel BEFORE api.
        let cfg = cfg_with_services(&[("api", &["redis", "otel"]), ("redis", &[]), ("otel", &[])]);
        let names: Vec<&str> = cfg.services.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names[2], "api");
        assert!(names[..2].contains(&"redis"));
        assert!(names[..2].contains(&"otel"));
    }

    #[test]
    fn topo_sort_is_stable_for_independent_services() {
        // pgadmin and redis have no deps; pgadmin appears first in
        // config, so it must stay first.
        let cfg = cfg_with_services(&[("pgadmin", &[]), ("redis", &[]), ("api", &["redis"])]);
        let names: Vec<&str> = cfg.services.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, vec!["pgadmin", "redis", "api"]);
    }

    #[test]
    fn topo_sort_rejects_cycles() {
        // a → b → a
        let err = std::panic::catch_unwind(|| cfg_with_services(&[("a", &["b"]), ("b", &["a"])]));
        assert!(err.is_err(), "expected parse failure for cycle");
    }

    #[test]
    fn rejects_unknown_depends_on_reference() {
        let s = r#"
hosts:
  - { address: h, user: u }
services:
  - name: a
    image: i
    tag: v
    depends_on: [ghost]
    run: { port: 1 }
"#;
        let err = Config::parse_str(s).unwrap_err();
        assert!(matches!(err, ConfigError::Invalid(s) if s.contains("unknown service")));
    }

    #[test]
    fn rejects_self_dependency() {
        let s = r#"
hosts:
  - { address: h, user: u }
services:
  - name: a
    image: i
    tag: v
    depends_on: [a]
    run: { port: 1 }
"#;
        let err = Config::parse_str(s).unwrap_err();
        assert!(matches!(err, ConfigError::Invalid(s) if s.contains("itself")));
    }

    #[test]
    fn parses_examples_yoink_yaml() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .join("examples/yoink.yaml");
        let _ = Config::load_from_path(&path).expect("examples/yoink.yaml must parse");
    }

    #[test]
    fn run_options_default_runs_as_non_root() {
        // The whole hardened-defaults profile in one assertion. If
        // any of these flip silently the security-defaults docs and
        // the actual runtime drift apart.
        let opts = RunOptions::default();
        assert_eq!(opts.user.as_deref(), Some("65534:65534"));
        assert_eq!(opts.cap_drop, vec!["ALL"]);
        assert_eq!(opts.security_opt, vec!["no-new-privileges:true"]);
        assert!(opts.read_only);
        assert!(opts.init);
        assert_eq!(opts.pids_limit, Some(1024));
        assert!(opts.devices.is_empty());
    }

    #[test]
    fn devices_validate_rejects_relative_host_path() {
        let s = r#"
hosts:
  - { address: h, user: u }
services:
  - name: media
    image: jellyfin/jellyfin
    tag: v1
    run:
      port: 8096
      options:
        devices: ["dev/fuse"]
"#;
        let err = Config::parse_str(s).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("invalid device spec") && msg.contains("dev/fuse"),
            "expected device-spec rejection, got: {msg}",
        );
    }

    #[test]
    fn devices_validate_rejects_bad_perms() {
        let s = r#"
hosts:
  - { address: h, user: u }
services:
  - name: media
    image: jellyfin/jellyfin
    tag: v1
    run:
      port: 8096
      options:
        devices: ["/dev/fuse:/dev/fuse:rwx"]
"#;
        let err = Config::parse_str(s).unwrap_err();
        assert!(err.to_string().contains("invalid device spec"));
    }

    #[test]
    fn devices_round_trip_through_yaml() {
        let s = r#"
hosts:
  - { address: h, user: u }
services:
  - name: media
    image: jellyfin/jellyfin
    tag: v1
    run:
      port: 8096
      options:
        devices:
          - /dev/dri
          - /dev/fuse:/dev/fuse:rwm
"#;
        let c = Config::parse_str(s).unwrap();
        assert_eq!(
            c.services[0].run.options.devices,
            vec![
                "/dev/dri".to_string(),
                "/dev/fuse:/dev/fuse:rwm".to_string()
            ],
        );
    }

    #[test]
    fn services_inherit_non_root_default_when_user_unset() {
        let s = r#"
hosts:
  - { address: h, user: u }
services:
  - name: api
    image: i
    tag: v1
    run: { port: 8080 }
"#;
        let c = Config::parse_str(s).unwrap();
        assert_eq!(
            c.services[0].run.options.user.as_deref(),
            Some("65534:65534")
        );
    }

    #[test]
    fn services_can_override_user_to_root() {
        let s = r#"
hosts:
  - { address: h, user: u }
services:
  - name: otel
    image: i
    tag: v1
    run:
      port: 13133
      options:
        user: "0:0"
"#;
        let c = Config::parse_str(s).unwrap();
        assert_eq!(c.services[0].run.options.user.as_deref(), Some("0:0"));
    }

    #[test]
    fn any_service_requires_pull_false_when_all_buildable() {
        let s = r#"
hosts:
  - { address: h, user: u }
services:
  - name: api
    image: api
    tag: dev
    build: { context: . }
    run: { port: 8080, healthcheck_path: / }
  - name: web
    image: web
    tag: dev
    build: { context: . }
    run: { port: 3000, healthcheck_path: / }
"#;
        let c = Config::parse_str(s).unwrap();
        assert!(!c.any_service_requires_pull());
    }

    #[test]
    fn any_service_requires_pull_true_with_one_pulled() {
        let s = r#"
hosts:
  - { address: h, user: u }
services:
  - name: api
    image: api
    tag: dev
    build: { context: . }
    run: { port: 8080, healthcheck_path: / }
  - name: db
    image: postgres
    tag: "16"
    run: { port: 5432, healthcheck_path: / }
"#;
        let c = Config::parse_str(s).unwrap();
        assert!(c.any_service_requires_pull());
    }

    #[test]
    fn requires_configured_registry_true_when_image_is_on_configured_server() {
        let s = r#"
hosts:
  - { address: h, user: u }
registry:
  server: ghcr.io
  username_secret: U
  password_secret: P
secrets:
  provider: command
  command: ["sh", "-c", "echo X=1"]
services:
  - name: api
    image: ghcr.io/me/api
    tag: v1
    run: { port: 8080, healthcheck_path: / }
"#;
        let c = Config::parse_str(s).unwrap();
        assert!(c.requires_configured_registry());
    }

    #[test]
    fn requires_configured_registry_false_when_image_is_on_different_registry() {
        let s = r#"
hosts:
  - { address: h, user: u }
registry:
  server: 4db05qgnlk.registry.depot.dev
  username_secret: U
  password_secret: P
secrets:
  provider: command
  command: ["sh", "-c", "echo X=1"]
services:
  - name: db
    image: postgres
    tag: "16"
    run: { port: 5432, healthcheck_path: / }
  - name: vendor
    image: ghcr.io/u/vendor
    tag: v1
    run: { port: 9000, healthcheck_path: / }
"#;
        let c = Config::parse_str(s).unwrap();
        assert!(!c.requires_configured_registry());
    }

    #[test]
    fn requires_configured_registry_false_when_only_buildable_uses_server() {
        let s = r#"
hosts:
  - { address: h, user: u }
registry:
  server: ghcr.io
  username_secret: U
  password_secret: P
secrets:
  provider: command
  command: ["sh", "-c", "echo X=1"]
services:
  - name: api
    image: ghcr.io/me/api
    tag: v1
    build: { context: . }
    run: { port: 8080, healthcheck_path: / }
"#;
        let c = Config::parse_str(s).unwrap();
        // Buildable services don't drive a pull, so the configured
        // registry's creds are never used.
        assert!(!c.requires_configured_registry());
        // And nothing requires a pull at all.
        assert!(!c.any_service_requires_pull());
    }

    // -- multiple registries ------------------------------------------

    /// Config with one ghcr.io service and the given registry YAML.
    fn config_with_registry_yaml(registry_yaml: &str) -> String {
        format!(
            r#"
hosts:
  - {{ address: h, user: u }}
{registry_yaml}
services:
  - name: api
    image: ghcr.io/me/api
    tag: v1
    run: {{ port: 8080, healthcheck_path: / }}
"#
        )
    }

    #[test]
    fn registries_list_parses_and_is_yielded_in_order() {
        let c = Config::parse_str(&config_with_registry_yaml(
            r"registries:
  - server: ghcr.io
    username_secret: GHCR_USER
    password_secret: GHCR_TOKEN
  - server: quay.io
    username_secret: QUAY_USER
    password_secret: QUAY_TOKEN",
        ))
        .unwrap();
        assert!(c.registry.is_none());
        let servers: Vec<&str> = c
            .configured_registries()
            .map(|r| r.server.as_str())
            .collect();
        assert_eq!(servers, ["ghcr.io", "quay.io"]);
        let quay = c.configured_registries().nth(1).unwrap();
        assert_eq!(quay.username_secret, "QUAY_USER");
        assert_eq!(quay.password_secret, "QUAY_TOKEN");
        assert!(c.requires_configured_registry());
    }

    #[test]
    fn single_registry_block_is_a_one_entry_list() {
        let c = Config::parse_str(&config_with_registry_yaml(
            r"registry:
  server: ghcr.io
  username_secret: U
  password_secret: P",
        ))
        .unwrap();
        assert!(c.registries.is_empty());
        let servers: Vec<&str> = c
            .configured_registries()
            .map(|r| r.server.as_str())
            .collect();
        assert_eq!(servers, ["ghcr.io"]);
    }

    #[test]
    fn no_registry_fields_yield_no_registries() {
        let c = Config::parse_str(&config_with_registry_yaml("")).unwrap();
        assert_eq!(c.configured_registries().count(), 0);
        assert!(!c.requires_configured_registry());
    }

    #[test]
    fn registry_and_registries_together_are_rejected() {
        let err = Config::parse_str(&config_with_registry_yaml(
            r"registry:
  server: ghcr.io
  username_secret: U
  password_secret: P
registries:
  - server: quay.io
    username_secret: U2
    password_secret: P2",
        ))
        .unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("`registry:` and `registries:` are mutually exclusive"),
            "{msg}"
        );
    }

    #[test]
    fn duplicate_registry_servers_are_rejected() {
        for (a, b) in [
            ("ghcr.io", "ghcr.io"),
            ("ghcr.io", "https://GHCR.io/"),
            ("ghcr.io", "ghcr.io:443"),
            ("docker.io", "index.docker.io"),
            ("registry-1.docker.io", "https://index.docker.io/v1/"),
        ] {
            let err = Config::parse_str(&config_with_registry_yaml(&format!(
                r"registries:
  - server: {a}
    username_secret: U
    password_secret: P
  - server: {b}
    username_secret: U2
    password_secret: P2"
            )))
            .unwrap_err();
            let msg = err.to_string();
            assert!(msg.contains("are the same registry"), "{a} / {b}: {msg}");
            assert!(msg.contains(a) && msg.contains(b), "{a} / {b}: {msg}");
        }
    }

    #[test]
    fn registries_entry_rejects_unknown_fields() {
        let err = Config::parse_str(&config_with_registry_yaml(
            r"registries:
  - server: ghcr.io
    username_secret: U
    password_secret: P
    helper: osxkeychain",
        ))
        .unwrap_err();
        assert!(matches!(err, ConfigError::Parse(_)), "{err}");
    }

    #[test]
    fn registries_is_rejected_in_an_include_fragment() {
        let err = yaml_serde::from_str::<ConfigFragment>(
            r"registries:
  - server: ghcr.io
    username_secret: U
    password_secret: P
",
        )
        .unwrap_err();
        assert!(err.to_string().contains("registries"), "{err}");
    }

    // -- secrets profiles ---------------------------------------------

    /// Build a yoink.yaml string with a configurable `terraform-backblaze`
    /// profile (control whether it has an `unset:` line) and an
    /// arbitrary `pre_deploy` hooks block. Replaces a fragile
    /// `.replace("…unset…", "")` pattern in earlier tests.
    fn config_with_profiles_yaml(extra_hook: &str, with_unset: bool) -> String {
        let unset_line = if with_unset {
            "      unset: [B2_ENDPOINT, B2_BUCKET_NAME]\n"
        } else {
            ""
        };
        format!(
            r#"
deploy:
  networks: [smoke]
hosts:
  - {{ address: h1, user: root }}
services:
  - name: app
    image: nginx
    tag: "1"
    run: {{ port: 80, healthcheck_path: / }}
secrets:
  provider: age
  recipients: [age1lvc8nwnhjruuaagj99nj3zp0djh7m7tvqs055yfl8mjcahxuvu4sn954gy]
  profiles:
    terraform-backblaze:
      include: [TFSTATE_B2_KEY_ID, TFSTATE_B2_APPLICATION_KEY,
                B2_APPLICATION_KEY_ID, B2_APPLICATION_KEY]
      rename:
        TFSTATE_B2_KEY_ID:          AWS_ACCESS_KEY_ID
        TFSTATE_B2_APPLICATION_KEY: AWS_SECRET_ACCESS_KEY
        B2_APPLICATION_KEY_ID:      TF_VAR_b2_application_key_id
        B2_APPLICATION_KEY:         TF_VAR_b2_application_key
{unset_line}    needs-unset:
      include: [FOO]
      unset: [PARENT_LEAK]
hooks:
  pre_deploy:
{extra_hook}
"#
        )
    }

    fn parse_via_temp(yaml: &str) -> Result<Config, ConfigError> {
        let dir = write_temp_tree(&[("yoink.yaml", yaml)]);
        Config::load_from_path(&dir.join("yoink.yaml"))
    }

    #[test]
    fn profiles_round_trip_through_load() {
        let cfg = parse_via_temp(&config_with_profiles_yaml("", true)).unwrap();
        let Some(SecretsConfig::Age { profiles, .. }) = &cfg.secrets else {
            panic!("expected age secrets");
        };
        assert!(profiles.contains_key("terraform-backblaze"));
        let p = &profiles["terraform-backblaze"];
        assert_eq!(p.include.len(), 4);
        assert_eq!(
            p.rename.get("TFSTATE_B2_KEY_ID").map(String::as_str),
            Some("AWS_ACCESS_KEY_ID")
        );
        assert_eq!(
            p.unset,
            vec!["B2_ENDPOINT".to_string(), "B2_BUCKET_NAME".into()]
        );
    }

    #[test]
    fn profile_rename_target_must_be_env_var_safe() {
        let yaml = r#"
deploy:
  networks: [n]
hosts:
  - { address: h, user: root }
services:
  - name: a
    image: i
    tag: v1
    run: {}
secrets:
  provider: age
  recipients: [age1lvc8nwnhjruuaagj99nj3zp0djh7m7tvqs055yfl8mjcahxuvu4sn954gy]
  profiles:
    bad:
      include: [FOO]
      rename:
        FOO: aws-access-key
"#;
        let err = parse_via_temp(yaml).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("not a valid env var name"),
            "expected env-var-name error, got: {msg}"
        );
    }

    #[test]
    fn profile_rename_target_collision_rejected() {
        let yaml = r#"
deploy:
  networks: [n]
hosts:
  - { address: h, user: root }
services:
  - name: a
    image: i
    tag: v1
    run: {}
secrets:
  provider: age
  recipients: [age1lvc8nwnhjruuaagj99nj3zp0djh7m7tvqs055yfl8mjcahxuvu4sn954gy]
  profiles:
    bad:
      include: [FOO, BAR]
      rename:
        FOO: AWS_ACCESS_KEY_ID
        BAR: AWS_ACCESS_KEY_ID
"#;
        let err = parse_via_temp(yaml).unwrap_err();
        assert!(err.to_string().contains("appears twice"));
    }

    #[test]
    fn profile_rename_source_must_be_in_include() {
        let yaml = r#"
deploy:
  networks: [n]
hosts:
  - { address: h, user: root }
services:
  - name: a
    image: i
    tag: v1
    run: {}
secrets:
  provider: age
  recipients: [age1lvc8nwnhjruuaagj99nj3zp0djh7m7tvqs055yfl8mjcahxuvu4sn954gy]
  profiles:
    bad:
      include: [FOO]
      rename:
        BAR: AWS_ACCESS_KEY_ID
"#;
        let err = parse_via_temp(yaml).unwrap_err();
        assert!(err.to_string().contains("not in `include`"));
    }

    #[test]
    fn profile_name_must_be_kebab_case() {
        let yaml = r#"
deploy:
  networks: [n]
hosts:
  - { address: h, user: root }
services:
  - name: a
    image: i
    tag: v1
    run: {}
secrets:
  provider: age
  recipients: [age1lvc8nwnhjruuaagj99nj3zp0djh7m7tvqs055yfl8mjcahxuvu4sn954gy]
  profiles:
    "Bad Profile":
      include: [FOO]
"#;
        let err = parse_via_temp(yaml).unwrap_err();
        assert!(err.to_string().contains("[a-z0-9-]"));
    }

    #[test]
    fn old_yaml_without_profiles_block_parses_unchanged() {
        let yaml = r#"
deploy:
  networks: [n]
hosts:
  - { address: h, user: root }
services:
  - name: a
    image: i
    tag: v1
    run: {}
secrets:
  provider: age
  recipients: [age1lvc8nwnhjruuaagj99nj3zp0djh7m7tvqs055yfl8mjcahxuvu4sn954gy]
"#;
        let cfg = parse_via_temp(yaml).unwrap();
        let Some(SecretsConfig::Age { profiles, .. }) = &cfg.secrets else {
            panic!("expected age secrets");
        };
        assert!(profiles.is_empty());
    }

    // -- hook desugar -------------------------------------------------

    #[test]
    fn hook_secrets_profile_desugars_into_secrets_and_renames() {
        let hook = r#"
    - name: cf-tf
      image: hashicorp/terraform
      tag: "1.9"
      cmd: ["apply"]
      secrets_profile: terraform-backblaze
"#;
        // The referenced profile must NOT carry an `unset:` line —
        // hooks can't honor it. This test exercises the happy
        // desugar path.
        let yaml = config_with_profiles_yaml(hook, false);
        let cfg = parse_via_temp(&yaml).unwrap();
        let h = &cfg.hooks.pre_deploy[0];
        // After desugar, the field still carries the original profile
        // name — the subprocess runner re-reads it to apply the
        // profile's `unset` list at hook-run time. The
        // `include`/`rename` halves of the profile have already been
        // merged into `secrets` / `env_from_secrets`.
        assert_eq!(h.secrets_profile.as_deref(), Some("terraform-backblaze"));
        // Include set merged into `secrets`.
        for key in [
            "TFSTATE_B2_KEY_ID",
            "TFSTATE_B2_APPLICATION_KEY",
            "B2_APPLICATION_KEY_ID",
            "B2_APPLICATION_KEY",
        ] {
            assert!(h.secrets.iter().any(|s| s == key), "missing {key}");
        }
        // Rename merged into env_from_secrets ({env_name: bundle_key}).
        assert_eq!(
            h.env_from_secrets
                .get("AWS_ACCESS_KEY_ID")
                .map(String::as_str),
            Some("TFSTATE_B2_KEY_ID")
        );
        assert_eq!(
            h.env_from_secrets
                .get("TF_VAR_b2_application_key")
                .map(String::as_str),
            Some("B2_APPLICATION_KEY")
        );
    }

    #[test]
    fn hook_explicit_env_from_secrets_wins_over_profile() {
        let hook = r#"
    - name: cf-tf
      image: hashicorp/terraform
      tag: "1.9"
      cmd: ["apply"]
      secrets_profile: terraform-backblaze
      env_from_secrets:
        AWS_ACCESS_KEY_ID: SOMETHING_ELSE
"#;
        let yaml = config_with_profiles_yaml(hook, false);
        let cfg = parse_via_temp(&yaml).unwrap();
        let h = &cfg.hooks.pre_deploy[0];
        // Operator's explicit mapping survives the merge.
        assert_eq!(
            h.env_from_secrets
                .get("AWS_ACCESS_KEY_ID")
                .map(String::as_str),
            Some("SOMETHING_ELSE")
        );
    }

    #[test]
    fn hook_referencing_unknown_profile_rejected() {
        let hook = r#"
    - name: cf-tf
      image: hashicorp/terraform
      tag: "1.9"
      cmd: ["apply"]
      secrets_profile: does-not-exist
"#;
        let yaml = config_with_profiles_yaml(hook, true);
        let err = parse_via_temp(&yaml).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("does-not-exist"), "got: {msg}");
        assert!(msg.contains("known:"));
    }

    #[test]
    fn hook_referencing_profile_with_unset_rejected() {
        let hook = r#"
    - name: tf
      image: hashicorp/terraform
      tag: "1.9"
      cmd: ["apply"]
      secrets_profile: needs-unset
"#;
        let yaml = config_with_profiles_yaml(hook, true);
        let err = parse_via_temp(&yaml).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("container hook"), "got: {msg}");
        assert!(msg.contains("subprocess hook"), "got: {msg}");
    }

    // -- subprocess hooks --------------------------------------------

    #[test]
    fn subprocess_hook_with_no_image_no_tag_parses() {
        let yaml = r#"
deploy:
  networks: [n]
hosts: [{ address: h, user: root }]
services:
  - name: a
    image: i
    tag: v1
    run: {}
hooks:
  pre_deploy:
    - name: tf
      cmd: ["terraform", "apply", "-auto-approve"]
"#;
        let cfg = parse_via_temp(yaml).unwrap();
        let h = &cfg.hooks.pre_deploy[0];
        assert!(h.is_subprocess());
        assert!(h.image.is_none());
        assert!(h.tag.is_none());
    }

    #[test]
    fn container_hook_missing_tag_rejected() {
        let yaml = r#"
deploy:
  networks: [n]
hosts: [{ address: h, user: root }]
services:
  - name: a
    image: i
    tag: v1
    run: {}
hooks:
  pre_deploy:
    - name: tf
      image: hashicorp/terraform
      cmd: ["apply"]
"#;
        let err = parse_via_temp(yaml).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("image:"), "got: {msg}");
        assert!(msg.contains("no `tag:`"), "got: {msg}");
    }

    #[test]
    fn subprocess_hook_with_entrypoint_rejected() {
        let yaml = r#"
deploy:
  networks: [n]
hosts: [{ address: h, user: root }]
services:
  - name: a
    image: i
    tag: v1
    run: {}
hooks:
  pre_deploy:
    - name: tf
      entrypoint: ["sh", "-c"]
      cmd: ["terraform apply"]
"#;
        let err = parse_via_temp(yaml).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("entrypoint"), "got: {msg}");
        assert!(msg.contains("container concept"), "got: {msg}");
    }

    #[test]
    fn subprocess_hook_with_no_cmd_rejected() {
        let yaml = r#"
deploy:
  networks: [n]
hosts: [{ address: h, user: root }]
services:
  - name: a
    image: i
    tag: v1
    run: {}
hooks:
  pre_deploy:
    - name: tf
"#;
        let err = parse_via_temp(yaml).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("no `cmd:`"), "got: {msg}");
    }

    #[test]
    fn container_hook_with_working_dir_rejected() {
        let yaml = r#"
deploy:
  networks: [n]
hosts: [{ address: h, user: root }]
services:
  - name: a
    image: i
    tag: v1
    run: {}
hooks:
  pre_deploy:
    - name: tf
      image: hashicorp/terraform
      tag: "1.9"
      working_dir: terraform/cf
      cmd: ["apply"]
"#;
        let err = parse_via_temp(yaml).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("working_dir"), "got: {msg}");
        assert!(msg.contains("subprocess"), "got: {msg}");
    }

    #[test]
    fn subprocess_hook_accepts_profile_with_unset() {
        let hook = r#"
    - name: tf
      cmd: ["terraform", "apply"]
      secrets_profile: needs-unset
"#;
        let yaml = config_with_profiles_yaml(hook, true);
        // Subprocess hook references a profile that has `unset:` —
        // legal, since the subprocess inherits the parent env and
        // yoink calls `Command::env_remove(KEY)` for each entry.
        let cfg = parse_via_temp(&yaml).unwrap();
        let h = &cfg.hooks.pre_deploy[0];
        assert!(h.is_subprocess());
        assert!(h.secrets.iter().any(|s| s == "FOO"));
        // Profile reference is preserved so the runner can re-read
        // the `unset:` list at hook-run time.
        assert_eq!(h.secrets_profile.as_deref(), Some("needs-unset"));
    }

    #[test]
    fn host_from_config_carries_port_and_keeps_address() {
        let cfg = Config::parse_str(
            "hosts:\n  - { address: h1, port: 2200, user: deploy }\nservices: []\n",
        )
        .expect("parse");
        let h = Host::from(&cfg.hosts[0]);
        assert_eq!(
            h,
            Host {
                user: "deploy".into(),
                address: "h1".into(),
                port: Some(2200),
            }
        );
    }

    #[test]
    fn host_port_field_parses_and_defaults_to_none() {
        let cfg = Config::parse_str(
            "hosts:\n  - { address: h1, port: 2200, user: u }\n  - { address: h2, user: u }\nservices: []\n",
        )
        .expect("parse");
        assert_eq!(cfg.hosts[0].address, "h1");
        assert_eq!(cfg.hosts[0].port, Some(2200));
        assert_eq!(cfg.hosts[1].port, None);
    }

    #[test]
    fn address_with_port_is_rejected_and_points_at_port_field() {
        // The exact shape `yoink hosts add --address 100.122.184.6:2200`
        // used to write.
        for addr in [
            "100.122.184.6:2200",
            "prod-eu-1:2200",
            "\"[2001:db8::1]:2200\"",
        ] {
            let s = format!("hosts:\n  - {{ address: {addr}, user: root }}\nservices: []\n");
            let msg = format!("{}", Config::parse_str(&s).unwrap_err());
            assert!(msg.contains("hosts[0].address"), "got: {msg}");
            assert!(msg.contains("includes a port"), "got: {msg}");
            assert!(msg.contains("`port: 2200`"), "got: {msg}");
        }
        let msg = format!(
            "{}",
            Config::parse_str(
                "hosts:\n  - { address: 100.122.184.6:2200, user: root }\nservices: []\n"
            )
            .unwrap_err()
        );
        assert!(msg.contains("`address: 100.122.184.6`"), "got: {msg}");
    }

    #[test]
    fn address_with_port_is_rejected_even_when_port_is_set() {
        let s = "hosts:\n  - { address: h:2200, port: 2200, user: root }\nservices: []\n";
        let msg = format!("{}", Config::parse_str(s).unwrap_err());
        assert!(msg.contains("includes a port"), "got: {msg}");
    }

    #[test]
    fn bare_ipv6_address_is_not_mistaken_for_a_port() {
        let s = "hosts:\n  - { address: \"2001:db8::22\", user: root }\nservices: []\n";
        let cfg = Config::parse_str(s).expect("bare ipv6 loads");
        assert_eq!(cfg.hosts[0].address, "2001:db8::22");
        assert_eq!(cfg.hosts[0].port, None);
    }

    #[test]
    fn host_port_zero_is_rejected() {
        let s = "hosts:\n  - { address: h, port: 0, user: root }\nservices: []\n";
        let msg = format!("{}", Config::parse_str(s).unwrap_err());
        assert!(msg.contains("hosts[0].port"), "got: {msg}");
    }

    #[test]
    fn local_host_with_port_loads() {
        let s = "hosts:\n  - { address: local, port: 2200, user: u }\nservices: []\n";
        let cfg = Config::parse_str(s).expect("local + port loads");
        assert_eq!(cfg.hosts[0].port, Some(2200));
    }

    #[test]
    fn sealed_address_with_port_is_rejected_without_leaking_it() {
        use crate::base::bundle::SecretsBundle;
        let dir = write_temp_tree(&[(
            "yoink.yaml",
            r#"
deploy:
  networks: [main]
hosts:
  - { address_secret: PROD_HOST_IP, user: deploy }
secrets:
  provider: age
  recipients: [age1lvc8nwnhjruuaagj99nj3zp0djh7m7tvqs055yfl8mjcahxuvu4sn954gy]
"#,
        )]);
        let mut cfg = Config::load_from_path(&dir.join("yoink.yaml")).unwrap();
        let mut values = std::collections::BTreeMap::new();
        values.insert(
            "PROD_HOST_IP".to_string(),
            zeroize::Zeroizing::new("10.0.0.42:2200".to_string()),
        );
        let bundle = SecretsBundle::new(values);
        let msg = format!("{}", cfg.resolve_host_addresses(Some(&bundle)).unwrap_err());
        assert!(msg.contains("PROD_HOST_IP"), "got: {msg}");
        assert!(msg.contains("`port: 2200`"), "got: {msg}");
        assert!(!msg.contains("10.0.0.42"), "address leaked: {msg}");
        // The hint must keep the address sealed, not move it into a
        // plaintext `address:`.
        assert!(msg.contains("next to `address_secret:`"), "got: {msg}");
        assert!(!msg.contains("`address: "), "got: {msg}");
    }

    // -- post-deploy hooks --------------------------------------------

    /// A config with `api` and the `post_deploy` YAML in `top` (under
    /// `hooks:`) and `service` (under the service).
    fn post_deploy_yaml(top: &str, service: &str) -> String {
        format!(
            r#"
hosts:
  - {{ address: h1, user: root }}
services:
  - name: api
    image: registry.example.com/api
    tag: v1
    run: {{ port: 80 }}
    post_deploy:{service}
hooks:
  post_deploy:{top}
"#
        )
    }

    fn post_deploy_error(top: &str, service: &str) -> String {
        Config::parse_str(&post_deploy_yaml(top, service))
            .unwrap_err()
            .to_string()
    }

    #[test]
    fn post_deploy_hooks_parse_in_both_places() {
        let cfg = Config::parse_str(&post_deploy_yaml(
            r#"
    - name: notify
      cmd: ["./notify.sh"]"#,
            r#"
      - name: smoke
        image: registry.example.com/api
        tag: { service: api }
        cmd: ["bin/smoke"]"#,
        ))
        .unwrap();
        assert_eq!(cfg.hooks.post_deploy[0].name, "notify");
        assert!(cfg.hooks.post_deploy[0].is_subprocess());
        let api = cfg.service("api").unwrap();
        assert_eq!(api.post_deploy[0].name, "smoke");
        assert_eq!(
            api.post_deploy[0].tag,
            Some(HookTag::Ref {
                service: "api".into()
            })
        );
        assert!(api.pre_deploy.is_empty());
    }

    /// A config without `post_deploy` keeps its meaning: both lists are
    /// empty.
    #[test]
    fn post_deploy_defaults_to_empty() {
        let cfg = Config::parse_str(
            r"
hosts:
  - { address: h1, user: root }
services:
  - name: api
    image: registry.example.com/api
    tag: v1
    run: { port: 80 }
",
        )
        .unwrap();
        assert!(cfg.hooks.post_deploy.is_empty());
        assert!(cfg.services[0].post_deploy.is_empty());
    }

    #[test]
    fn post_deploy_hook_shape_rules_apply_in_both_places() {
        let image_no_tag = r"
    - name: x
      image: registry.example.com/api
      cmd: [x]";
        let err = post_deploy_error(image_no_tag, " []");
        assert!(err.contains("hooks.post_deploy hook \"x\""), "{err}");
        assert!(err.contains("no `tag:`"), "{err}");

        let tag_no_image = r#"
      - name: y
        tag: "1"
        cmd: [y]"#;
        let err = post_deploy_error(" []", tag_no_image);
        assert!(
            err.contains("service \"api\" post_deploy hook \"y\""),
            "{err}"
        );
        assert!(err.contains("no `image:`"), "{err}");

        let no_cmd = r"
    - name: z";
        let err = post_deploy_error(no_cmd, " []");
        assert!(err.contains("no `cmd:`"), "{err}");

        let unknown_ref = r"
      - name: r
        image: registry.example.com/api
        tag: { service: nope }
        cmd: [r]";
        let err = post_deploy_error(" []", unknown_ref);
        assert!(err.contains("unknown service \"nope\""), "{err}");

        let workdir_on_container = r#"
    - name: w
      image: registry.example.com/api
      tag: "1"
      working_dir: infra
      cmd: [w]"#;
        let err = post_deploy_error(workdir_on_container, " []");
        assert!(err.contains("`working_dir:`"), "{err}");
    }

    #[test]
    fn post_deploy_hook_names_must_be_set_and_unique() {
        let empty = r#"
    - name: ""
      cmd: [x]"#;
        let err = post_deploy_error(empty, " []");
        assert!(
            err.contains("hooks.post_deploy[0].name must not be empty"),
            "{err}"
        );

        let twice = r"
      - name: smoke
        cmd: [a]
      - name: smoke
        cmd: [b]";
        let err = post_deploy_error(" []", twice);
        assert!(
            err.contains("service \"api\" post_deploy has two hooks named \"smoke\""),
            "{err}"
        );
    }

    /// A pre- and a post-deploy hook can have the same name: they run
    /// one after the other, never at the same time.
    #[test]
    fn post_deploy_hook_can_reuse_a_pre_deploy_name() {
        let yaml = post_deploy_yaml(
            r"
    - name: migrate
      cmd: [b]
  pre_deploy:
    - name: migrate
      cmd: [a]",
            " []",
        );
        let cfg = Config::parse_str(&yaml).unwrap();
        assert_eq!(cfg.hooks.pre_deploy[0].name, "migrate");
        assert_eq!(cfg.hooks.post_deploy[0].name, "migrate");
    }

    #[test]
    fn service_post_deploy_rejects_secrets_profile() {
        let hook = r"
      - name: smoke
        cmd: [smoke]
        secrets_profile: terraform-backblaze";
        let err = post_deploy_error(" []", hook);
        assert!(err.contains("`secrets_profile:`"), "{err}");
        assert!(err.contains("only valid on top-level"), "{err}");
    }

    // -- service pre-deploy hooks ----------------------------------------

    /// A config with `api` and the service `pre_deploy` YAML in `hooks`.
    fn service_pre_deploy_yaml(hooks: &str) -> String {
        post_deploy_yaml(" []", " []").replace(
            "    post_deploy: []\n",
            &format!("    post_deploy: []\n    pre_deploy:{hooks}\n"),
        )
    }

    /// A service `pre_deploy` hook that cannot run as the config says is
    /// an error, as in the other hook lists. Before, `tag:` without
    /// `image:` ran as a subprocess, and `image:` without `tag:` or a
    /// subprocess hook without `cmd:` failed only at deploy time.
    #[test]
    fn service_pre_deploy_rejects_a_hook_that_cannot_run() {
        let error = |hooks: &str| {
            Config::parse_str(&service_pre_deploy_yaml(hooks))
                .unwrap_err()
                .to_string()
        };
        let err = error(
            r#"
      - name: m
        tag: { service: api }
        cmd: [./migrate]"#,
        );
        assert!(
            err.contains("service \"api\" pre_deploy hook \"m\" sets `tag:` but no `image:`"),
            "{err}"
        );
        let err = error(
            r"
      - name: m
        image: registry.example.com/api
        cmd: [bin/migrate]",
        );
        assert!(err.contains("no `tag:`"), "{err}");
        let err = error(
            r"
      - name: m",
        );
        assert!(err.contains("no `cmd:`"), "{err}");
        let err = error(
            r#"
      - name: m
        image: " "
        tag: "1"
        cmd: [x]"#,
        );
        assert!(err.contains(".image must not be empty"), "{err}");
    }

    /// The other rules would stop a config whose hooks run today, so a
    /// service `pre_deploy` hook gets them as warnings: an empty or a
    /// repeated name, a key that the flavor ignores, `secrets_profile:`.
    #[test]
    fn service_pre_deploy_warns_where_other_lists_reject() {
        let cfg = Config::parse_str(&service_pre_deploy_yaml(
            r#"
      - name: migrate
        cmd: [a]
        entrypoint: [sh]
      - name: migrate
        image: registry.example.com/api
        tag: { service: api }
        working_dir: infra
        cmd: [b]
      - name: ""
        cmd: [c]
        secrets_profile: terraform-backblaze"#,
        ))
        .expect("the config loads");
        let warnings = cfg.service_pre_deploy_warnings();
        let has = |text: &str| warnings.iter().any(|w| w.contains(text));
        assert_eq!(warnings.len(), 5, "{warnings:#?}");
        assert!(
            has("service \"api\" pre_deploy has two hooks named \"migrate\""),
            "{warnings:#?}"
        );
        assert!(
            has("service \"api\" pre_deploy[2].name must not be empty"),
            "{warnings:#?}"
        );
        assert!(has("`entrypoint:`"), "{warnings:#?}");
        assert!(has("`working_dir:`"), "{warnings:#?}");
        assert!(
            has("`secrets_profile:`, which yoink ignores here"),
            "{warnings:#?}"
        );
    }

    /// A valid service `pre_deploy` list gives no warning.
    #[test]
    fn service_pre_deploy_without_problems_has_no_warnings() {
        let cfg = Config::parse_str(&service_pre_deploy_yaml(
            r"
      - name: migrate
        image: registry.example.com/api
        tag: { service: api }
        cmd: [bin/migrate]",
        ))
        .unwrap();
        assert!(cfg.service_pre_deploy_warnings().is_empty());
    }

    /// `hooks.post_deploy[].secrets_profile` resolves as on
    /// `hooks.pre_deploy`.
    #[test]
    fn top_level_post_deploy_secrets_profile_desugars() {
        let yaml = config_with_profiles_yaml("", false).replace(
            "hooks:\n  pre_deploy:\n",
            "hooks:\n  post_deploy:\n    - name: tf\n      cmd: [terraform, apply]\n      \
             secrets_profile: terraform-backblaze\n",
        );
        let cfg = parse_via_temp(&yaml).unwrap();
        let h = &cfg.hooks.post_deploy[0];
        assert!(h.secrets.iter().any(|s| s == "TFSTATE_B2_KEY_ID"));
        assert_eq!(
            h.env_from_secrets
                .get("AWS_ACCESS_KEY_ID")
                .map(String::as_str),
            Some("TFSTATE_B2_KEY_ID")
        );

        let unknown = yaml.replace(
            "secrets_profile: terraform-backblaze",
            "secrets_profile: nope",
        );
        let err = parse_via_temp(&unknown).unwrap_err().to_string();
        assert!(err.contains("unknown secrets profile \"nope\""), "{err}");
    }

    /// An include fragment can add top-level post-deploy hooks.
    #[test]
    fn fragment_post_deploy_hooks_are_merged() {
        let dir = write_temp_tree(&[
            (
                "yoink.yaml",
                r"
include: [extra.yaml]
hosts:
  - { address: h1, user: root }
services:
  - name: api
    image: registry.example.com/api
    tag: v1
    run: { port: 80 }
",
            ),
            (
                "extra.yaml",
                r"
hooks:
  post_deploy:
    - name: notify
      cmd: [./notify.sh]
",
            ),
        ]);
        let cfg = Config::load_from_path(&dir.join("yoink.yaml")).unwrap();
        assert_eq!(cfg.hooks.post_deploy.len(), 1);
        assert_eq!(cfg.hooks.post_deploy[0].name, "notify");
    }
}
