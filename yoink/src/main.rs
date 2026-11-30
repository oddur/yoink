// Output discipline (clig.dev: stdout vs stderr).
//
// - **stdout** holds the *primary result* of a command — anything a
//   downstream program might want to consume. `yoink dump`'s JSON,
//   `yoink history`'s rows, `yoink status`'s table, `yoink pull`'s
//   ✓/✗ lines. If you're tempted to `| jq` or `| grep` it, it goes
//   here.
// - **stderr** holds *progress, status, and diagnostic* output —
//   everything else. Deploy events, "rolling back service…", the
//   summary line after `yoink up` (a human report, not a machine
//   record), warnings, errors. Routing these to stderr keeps stdout
//   pipeable.
//
// The `--quiet`/`-q` flag suppresses informational stderr lines (one
// `-q` for most, `-qq` for everything except the bail-out error).
// `--verbose`/`-v` raises `tracing` log verbosity but does not
// affect the stdout/stderr split.
//
// Colour follows `NO_COLOR` (clig.dev) and TTY detection. The `hl`
// log highlighter spawned from the TUI inherits the same decision.

use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use std::time::Duration;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use tracing::Level;
use tracing_subscriber::EnvFilter;
use zeroize::Zeroizing;

use yoink::base::bundle::SecretsBundle;
use yoink::base::git;
use yoink::base::host::Host;
use yoink::config::Config;
use yoink::deploy;
use yoink::docker_ops::{DockerOps, RealDockerOps};
use yoink::features::output;
use yoink::features::status::StatusReport;
use yoink::secrets;
use yoink::tui::{self, Mode};

#[derive(Parser)]
#[command(
    name = "yoink",
    version,
    about = "Small, opinionated container deploy CLI.",
    long_about = "Small, opinionated container deploy CLI.\n\
                  \n\
                  CONFIGURATION:\n\
                  Precedence: CLI flags > environment variables > yoink.yaml > defaults.\n\
                  \n\
                  ENVIRONMENT VARIABLES:\n  \
                    RUST_LOG               raw tracing filter (overrides --verbose)\n  \
                    YOINK_AGE_KEY          age secret key (raw, AGE-SECRET-KEY-1…)\n  \
                    YOINK_AGE_KEY_FILE     path to an age secret key file\n  \
                    EDITOR / VISUAL        editor for `yoink secrets edit`\n  \
                    NO_COLOR               disable coloured output (any value)\n  \
                    PAGER                  pager command for long output (default: less)\n  \
                    XDG_STATE_HOME / HOME  log file directory (TUI mode)\n\
                  \n\
                  Run any subcommand with --help for details."
)]
struct Cli {
    /// Path to the yoink.yaml config file.
    #[arg(short, long, default_value = "yoink.yaml", global = true)]
    config: PathBuf,

    /// Increase log verbosity (-v info, -vv debug, -vvv trace).
    #[arg(short, long, action = clap::ArgAction::Count, global = true)]
    verbose: u8,

    /// Suppress informational stderr output (-q most, -qq all but errors).
    /// Does not affect stdout — primary results stay readable.
    #[arg(short, long, action = clap::ArgAction::Count, global = true)]
    quiet: u8,

    /// Reserved: accepted and validated, but it has no effect yet.
    /// Colour follows terminal detection. Set `NO_COLOR` to disable
    /// it.
    #[arg(long, value_enum, default_value_t = ColorChoice::Auto, global = true)]
    color: ColorChoice,

    /// Refuse to run if the config file has commits on its branch's
    /// upstream tracking ref that aren't in HEAD yet. Same check as
    /// the always-on warning, but turns it into a hard error — for
    /// CI deploys and any other context where shipping a stale
    /// config silently would be worse than failing the run.
    /// Equivalent to setting `YOINK_REQUIRE_LATEST_CONFIG=1` (any
    /// truthy value: `1`, `true`, `yes`, `on`).
    #[arg(long, global = true)]
    require_latest_config: bool,

    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Clone, Copy, Default, clap::ValueEnum)]
enum ColorChoice {
    #[default]
    Auto,
    Always,
    Never,
}

impl ColorChoice {
    /// Resolve to a concrete on/off decision for a given output stream.
    /// Honours `NO_COLOR` (clig.dev) which always wins over `auto`.
    fn enabled(self, stream_is_tty: bool) -> bool {
        if std::env::var_os("NO_COLOR").is_some() {
            return false;
        }
        match self {
            Self::Always => true,
            Self::Never => false,
            Self::Auto => stream_is_tty,
        }
    }
}

#[derive(Subcommand)]
enum Command {
    /// Generate a starter `yoink.yaml` for the current repo, plus an
    /// age identity for sealed secrets. Detects cwd / Dockerfile /
    /// git remote / `~/.ssh/config` and writes a validated config with
    /// zero prompts in the happy path; the identity lands at
    /// `~/.config/yoink/keys/<recipient>.key` (mode 0600) and yoink
    /// finds it automatically next time. Back up the printed key —
    /// it's the only thing that decrypts what you'll seal.
    ///
    /// Pass HOST as a positional arg when ssh config can't infer one.
    /// `--interactive` for stdio prompts. `--no-secrets` to skip the
    /// identity generation (e.g. you'll bring your own key, or use
    /// `provider: command` for secrets).
    Init {
        /// Ssh target (e.g. `deploy@prod-eu-1` or just `prod-eu-1`).
        /// Optional when `~/.ssh/config` has a non-wildcard Host
        /// yoink can use.
        host: Option<String>,
        /// Overwrite an existing `yoink.yaml`.
        #[arg(long)]
        force: bool,
        /// Prompt for every field (defaults match the inferred
        /// values; hit Enter to accept each).
        #[arg(long)]
        interactive: bool,
        /// Override the inferred service name.
        #[arg(long, value_name = "NAME")]
        service: Option<String>,
        /// Override the inferred port (default: Dockerfile EXPOSE
        /// or 8080).
        #[arg(long)]
        port: Option<u16>,
        /// Don't include `port:` / `healthcheck_path:` in the config
        /// (for services with no HTTP surface).
        #[arg(long)]
        no_port: bool,
        /// Override the inferred image reference.
        #[arg(long, value_name = "PATH")]
        image: Option<String>,
        /// Skip generating an age identity. By default `init` writes
        /// a fresh keypair to `~/.config/yoink/keys/<recipient>.key`
        /// and renders the matching `secrets:` block into yoink.yaml,
        /// so the project is ready for `yoink secrets edit` and
        /// `yoink add` immediately. Use this flag when you'll bring
        /// your own key, or when the project will use
        /// `provider: command` for secrets.
        #[arg(long)]
        no_secrets: bool,
        /// Also generate a fresh ed25519 SSH keypair and seal the
        /// private half into the new `secrets.age` under the given
        /// name. The rendered `yoink.yaml` references it via
        /// `hosts[0].ssh_key_secret:`, so the deploy target uses it
        /// instead of the operator's ssh-agent. Pair with
        /// `yoink secrets ssh-key public --name <NAME>` to extract
        /// the public half for upload to your cloud provider.
        ///
        /// Mutually exclusive with `--no-secrets`. Pass an empty value
        /// or omit the flag to skip; pass a name like
        /// `--create-ssh-key DEPLOY_SSH_KEY` to enable. The flag also
        /// implies a richer `include:` glob (`hosts/*.yaml`) so
        /// subsequent `yoink hosts add` calls just work.
        #[arg(long, value_name = "NAME", conflicts_with = "no_secrets")]
        create_ssh_key: Option<String>,
        /// Pre-fill `proxy.email:` in the rendered yoink.yaml. Required
        /// at `yoink up` time when any service uses `tls: auto` (the
        /// default for ACME); pass it here to avoid an after-the-fact
        /// hand-edit.
        #[arg(long, value_name = "EMAIL")]
        proxy_email: Option<String>,
    },
    /// Drop a vetted template into your repo — accessory (postgres,
    /// redis, …) or full app (openclaw, …). Fetches from GitHub,
    /// runs a wizard for variable substitution, seals any generated
    /// secrets, extends `yoink.yaml`'s `include:` list. Use a bare
    /// name (`postgres`) for the bundled set, `gh:owner/repo/path`
    /// for arbitrary 3rd-party templates.
    Add {
        /// Template ref. Bare (`postgres`), pinned (`postgres@<sha>`),
        /// or `gh:owner/repo[@ref]/path` for an external source.
        /// Mutually exclusive with `--from-path`. Omit both to open
        /// the interactive picker (or pipe `yoink add` for a
        /// scriptable list dump).
        r#ref: Option<String>,
        /// Use a local directory as the template source instead of
        /// fetching from GitHub. For template authors iterating on a
        /// manifest without push-pull cycles. The path must contain
        /// a `template.yaml`.
        #[arg(long, value_name = "PATH", conflicts_with = "ref")]
        from_path: Option<PathBuf>,
        /// Skip every confirmation prompt (use defaults). Required in
        /// non-interactive contexts (CI).
        #[arg(long)]
        yes: bool,
        /// Run `yoink up` immediately after the fragment is in place.
        /// `kind: app` templates default to yes when interactive.
        #[arg(long)]
        up: bool,
        /// Re-resolve a branch/tag ref to the latest SHA, bypassing the
        /// local cache mapping. Pinned-SHA refs are unaffected.
        #[arg(long)]
        refresh: bool,
        /// Set a manifest variable. Repeatable: `--var name=db --var version=17`.
        #[arg(long = "var", value_name = "KEY=VALUE")]
        var: Vec<String>,
    },
    /// Verify Docker is reachable on each configured host.
    Preflight {
        /// Wait up to DURATION for each host's docker daemon to become
        /// reachable, polling every 3s with backoff. Useful right after
        /// provisioning a fresh host whose cloud-init is still installing
        /// Docker. Without this flag the check fires once and exits on
        /// first failure. Examples: `--wait 90s`, `--wait 2m`.
        #[arg(long, value_name = "DURATION", value_parser = parse_humantime)]
        wait: Option<Duration>,
    },
    /// Reconcile every service in the config to its desired spec.
    /// Drifted containers (image, env, mounts, options) are swapped
    /// via the healthcheck-gated loop.
    Up {
        /// Restrict to one or more services. Repeatable.
        #[arg(long = "service", short = 's', value_name = "NAME")]
        services: Vec<String>,
        /// Override a service's tag. Format: `name=tag`. Repeatable.
        /// Bare `--tag <sha>` applies to every selected service.
        #[arg(long = "tag", value_name = "[NAME=]TAG")]
        tag: Vec<String>,
        /// Allow operating with a dirty git working tree.
        #[arg(long)]
        allow_dirty: bool,
        /// Print the planned actions (per-host: which services would
        /// be created, updated, or left untouched, plus orphans) and
        /// exit. Connects to each host to inspect current state, but
        /// never mutates anything.
        #[arg(long)]
        dry_run: bool,
        /// Output format for `--dry-run`. `text` is the default
        /// human-readable form; `markdown` is suitable for posting as
        /// a sticky PR comment from CI; `json` is for machine
        /// consumers (e.g. assert with `jq` that no service would be
        /// updated). Ignored when `--dry-run` isn't set.
        #[arg(long, value_enum, default_value_t = DryRunFormat::Text)]
        format: DryRunFormat,
        /// Force local-only mode: ship every selected service's image
        /// from the operator's docker daemon to each host, skipping
        /// all registry pulls. Usually unnecessary — services with a
        /// `build:` block ship from local automatically; this flag
        /// widens that to non-build services too (offline / airgapped
        /// deploys, or shipping a locally-modified public image).
        /// See `--transport` for how the images ship.
        #[arg(long)]
        no_registry: bool,
        /// How images from the local docker daemon ship to each host:
        /// services with a `build:` block, and every selected service
        /// with `--no-registry`. `unregistry` spins up an ephemeral
        /// `ghcr.io/psviderski/unregistry` sidecar on the host, opens
        /// an SSH-tunnelled local port, and pushes layers over the
        /// OCI registry protocol — only the layers the host doesn't
        /// already have cross the wire (massive win on redeploys).
        /// Push runs from the yoink process directly, so it works
        /// even on macOS Docker Desktop where the daemon lives in a
        /// VM. `unregistry` needs the containerd image store on the
        /// host (default on new Docker 29+ installs) and stops before
        /// the push if a host uses the classic image store. `tarball`
        /// streams the entire `docker save` tarball over ssh — slower,
        /// no dedup, but zero dependencies on the host beyond docker.
        /// `auto` (default) uses tarball on a host with the classic
        /// image store (e.g. Docker 27, `overlay2`). On other hosts
        /// it tries unregistry first and falls back to tarball with a
        /// warning if the unregistry setup fails (e.g. ghcr
        /// unreachable, ssh forward refused) or Docker on the host
        /// does not have the pushed image.
        #[arg(long, value_enum, default_value_t = TransportMode::Auto)]
        transport: TransportMode,
        /// Run `docker build` for any selected service with a
        /// `build:` block before deploying. Eliminates the separate
        /// `yoink build && yoink up` two-step for the standalone
        /// workflow — `yoink up --build --no-registry --service my-tool`
        /// is the indie one-shot. With a registry-prefixed image, you
        /// still need to push (`yoink build --push`) — `--build` here
        /// builds without pushing, so this combination is most useful
        /// alongside `--no-registry`.
        #[arg(long)]
        build: bool,
        /// Force a fresh xcaddy build of the proxy image, skipping the
        /// per-host `image_present` short-circuit. Useful when an
        /// unpinned plugin's underlying module changed upstream — the
        /// hash hasn't moved (the config string is identical) but the
        /// resolved Go module would. Without this flag, an `up`
        /// reuses the cached `yoink-caddy:<hash>` image. With it,
        /// every proxy host re-runs `xcaddy build` and re-tags the
        /// image. No-op when `proxy.xcaddy:` isn't set.
        #[arg(long)]
        rebuild_proxy: bool,
        /// Force a redeploy even when the running container already
        /// matches the desired spec. Skips the at-spec early-return,
        /// so every selected service goes through the full
        /// rolling-swap-with-healthcheck loop and (for routed
        /// services) the Caddy admin push. Useful as a recovery
        /// gesture when proxy-side state has drifted from container
        /// reality (e.g. a stale upstream pool that never got cleaned
        /// up). Combine with `--service <name>` to limit blast radius.
        #[arg(long)]
        force: bool,
        /// Use `git rev-parse --short HEAD` as the tag for every
        /// selected service (or every service when `--service` is
        /// omitted). Equivalent to `--service x --tag $(git rev-parse
        /// --short HEAD)` per service. Conflicts with bare `--tag`.
        #[arg(long, conflicts_with = "tag")]
        here: bool,
        /// Friendlier alias for `--dry-run`. Mirrors `terraform plan`:
        /// print what would change and exit without mutating. With
        /// the default `--format text`, output reads as a per-service
        /// summary; `--format markdown` is suitable for PR comments.
        #[arg(long, conflicts_with = "watch")]
        plan: bool,
        /// Re-reconcile whenever the config changes on disk. Polls
        /// every 2s — same cadence as the TUI's reload tick. Pairs
        /// with `--build --no-registry --service <name>` for the
        /// edit-save-deploy inner loop. Ctrl-C exits.
        #[arg(long)]
        watch: bool,
    },
    /// Build one or more services' images via `docker build` against
    /// the operator's local docker daemon. Tags the result as
    /// `<image>:<tag>`. Pair with `yoink up --no-registry` to deploy
    /// the freshly-built image without any registry. Requires the
    /// service to declare a `build:` block.
    Build {
        /// Restrict to one or more services (those with a `build:`
        /// block). Empty = build every service that has one.
        #[arg(long = "service", short = 's', value_name = "NAME")]
        services: Vec<String>,
        /// Override the resolved tag (same shape as `up --tag`).
        #[arg(long = "tag", value_name = "[NAME=]TAG")]
        tag: Vec<String>,
        /// Allow operating with a dirty git working tree.
        #[arg(long)]
        allow_dirty: bool,
        /// Forward `--no-cache` to `docker build`.
        #[arg(long)]
        no_cache: bool,
        /// Run `docker push <image>:<tag>` after a successful build.
        /// Use this when `image:` points at a real remote registry
        /// (`ghcr.io/you/api`, `4db05qgnlk.registry.depot.dev/api`,
        /// etc.) and you want the kamal-style "build locally, deploy
        /// from registry" loop in a single command. Operator must
        /// already be `docker login`'d to the target registry.
        #[arg(long)]
        push: bool,
    },
    /// Show what's running where (across all services).
    Status {
        /// Emit a structured JSON object instead of the default
        /// human-readable table. Use this from CI to assert post-deploy
        /// state programmatically:
        ///   `task yoink:status -- --json | jq '.hosts[] | .containers[] | select(.state != "running")'`
        #[arg(long)]
        json: bool,
    },
    /// Roll one or all services back to the tag of the previous
    /// generation on each host, or with `--to` to the tag of an older
    /// stopped generation. A generation is the set of containers with
    /// one `yoink.spec_hash`. The previous generation is the newest
    /// stopped one with a tag other than the running tag. The tag comes
    /// from the `yoink.version` label (else the image reference) and
    /// goes through the usual `up` flow (rolling swap + healthcheck)
    /// with the current config. `up` deploys one tag to all hosts of
    /// the service, see `--all-hosts`. Omit `--service` to roll back
    /// every service that has a previous generation.
    Rollback {
        /// Restrict to one service (by name as declared in the config).
        /// Omit to roll back all services that have a previous generation.
        #[arg(long = "service", short = 's', value_name = "NAME")]
        service: Option<String>,
        /// Look for rollback targets on this host only (host address as
        /// declared in the config). The rollback still deploys to all
        /// hosts of the service, so a service on other hosts too needs
        /// `--all-hosts`.
        #[arg(long, value_name = "HOST")]
        host: Option<String>,
        /// Roll back to the stopped generation with this tag instead of
        /// the previous one. Requires `--service`. `yoink history
        /// <SERVICE>` shows the tags of the rollback targets. The
        /// rollback deploys the tag with the current config.
        #[arg(long, value_name = "TAG", requires = "service")]
        to: Option<String>,
        /// Deploy the rollback tag to all hosts of the service, also to
        /// a host that does not have it as its rollback target or that
        /// `--host` excludes. Such a host pulls the image when it does
        /// not have it. Without this flag, the rollback stops when the
        /// service has such a host, because `yoink up` deploys to all
        /// hosts of a service.
        #[arg(long)]
        all_hosts: bool,
        /// Print what would be redeployed (service, host, previous tag)
        /// without actually running `up`. Useful for confirming the
        /// rollback target before committing.
        #[arg(long)]
        dry_run: bool,
    },
    /// Remove yoink-managed containers that the current config no
    /// longer describes (renamed/removed services) plus stale exited
    /// containers from previous reconciles. Keeps the newest stopped
    /// generations of each service on each host as rollback targets
    /// (`deploy.keep_generations`, default 1).
    Prune {
        /// Print what would be removed without actually removing.
        #[arg(long)]
        dry_run: bool,
        /// Keep this many stopped generations of each service on each
        /// host (0 to 20). Overrides `deploy.keep_generations`. 0
        /// removes all stopped containers.
        #[arg(long, value_name = "N", value_parser = clap::value_parser!(u8).range(0..=i64::from(yoink::config::MAX_KEEP_GENERATIONS)))]
        keep: Option<u8>,
    },
    /// Take the project off its hosts. Stops (with each service's
    /// `drain_timeout`) and removes the containers of every declared
    /// service, the proxy, the admin relay and yoink's helper
    /// containers, then removes the networks of `deploy.networks` that
    /// no container uses any more. Volumes stay unless `--volumes` is
    /// set. Takes the deploy lock on each host. Asks for confirmation
    /// unless `--yes` is set.
    Down {
        /// Remove only these services. Repeatable. A routed service
        /// first loses its routes in Caddy. `yoink-proxy` also removes
        /// the admin relay. Networks stay.
        #[arg(long = "service", short = 's', value_name = "NAME")]
        services: Vec<String>,
        /// Restrict to one host (address as declared in the config).
        #[arg(long, value_name = "HOST")]
        host: Option<String>,
        /// Skip the confirmation. Required when stdin is not a TTY.
        #[arg(long)]
        yes: bool,
        /// Print the plan and change nothing. Takes no lock.
        #[arg(long)]
        dry_run: bool,
        /// Also remove the named volumes that the removed services
        /// declare (and the proxy volumes, without `--service`), with
        /// their data. Bind mounts are never touched.
        #[arg(long)]
        volumes: bool,
    },
    /// Put routed services (those with `domain:`) in maintenance: the
    /// proxy answers their requests with status 503 and a maintenance
    /// page instead of the upstream. The state stays over `yoink up` and
    /// a proxy restart. `on` and `off` take the deploy lock on each
    /// proxy host.
    Maintenance {
        #[command(subcommand)]
        action: MaintenanceAction,
    },
    /// Run a one-shot command inside a running container for a service.
    /// Output is captured + printed; exit code mirrors the command's.
    /// For an interactive shell with PTY (bash, etc.) use `yoink shell`.
    Exec {
        /// Service name as declared in the config.
        service: String,
        /// Pin to a specific host when the service has replicas across
        /// multiple hosts; otherwise yoink errors with the candidate list.
        #[arg(long)]
        host: Option<String>,
        /// Command to run, after `--`. e.g. `yoink exec api -- ls -la /app`.
        #[arg(last = true, required = true)]
        cmd: Vec<String>,
    },
    /// Stream or tail logs from a service's container.
    Logs {
        /// Service name as declared in the config.
        service: String,
        /// Pin to a specific host when the service has replicas across
        /// multiple hosts.
        #[arg(long)]
        host: Option<String>,
        /// Follow new log lines until Ctrl-C.
        #[arg(long, short)]
        follow: bool,
        /// Lines of history to show before following (default 50).
        #[arg(long, default_value_t = 50)]
        tail: u32,
    },
    /// Print the currently-running tag(s) for a service across hosts.
    /// One line per replica.
    Version { service: String },
    /// Drop into an interactive PTY shell inside a service's container
    /// (k9s-style, terminal-side). Picks `bash` when present, falls
    /// back to `sh`. With multiple replicas and no `--host`, picks the
    /// first healthy replica. Exit with `exit` or Ctrl-D.
    ///
    /// Aliased as `ssh` for muscle memory.
    #[command(alias = "ssh")]
    Shell {
        /// Service name as declared in the config.
        service: String,
        /// Pin to a specific host when the service has replicas across
        /// multiple hosts.
        #[arg(long)]
        host: Option<String>,
    },
    /// Forward a container port to the laptop over SSH.
    ///
    /// Auto-mode: when the service has a matching `publish:` entry,
    /// yoink reuses the host's existing `docker-proxy` binding and
    /// just bridges with `ssh -L` (~50 ms). When it doesn't (api /
    /// web behind Caddy), yoink spawns an ephemeral `alpine/socat`
    /// sidecar on the target's docker network and tunnels through
    /// that (~2 s warm-start). Either way the operator gets a
    /// `localhost:N` URL.
    ///
    /// Usage shapes:
    ///   yoink pf pgadmin               # service has 1 publish; LOCAL = OS-assigned
    ///   yoink pf pgadmin 5050          # localhost:5050 → pgadmin:5050 (or its mapped port)
    ///   yoink pf pgadmin 5050:80       # localhost:5050 → pgadmin:80 (explicit container port)
    ///   yoink pf api 8080 -o           # also opens a browser when the tunnel is ready
    Pf {
        /// Service name as declared in the config.
        service: String,
        /// Either `LOCAL:CONTAINER` or just `CONTAINER` (LOCAL defaults
        /// to the same number as CONTAINER, or use `0:CONTAINER` to
        /// ask the OS for a free port). Optional when
        /// the service has exactly one `publish:` entry (that entry's
        /// container port is used) or no `publish:` block at all but
        /// declares `run.port:` (the healthcheck port is used).
        #[arg(value_name = "[LOCAL:]CONTAINER_PORT")]
        port: Option<String>,
        /// Pin to a specific host when the service runs on multiple.
        #[arg(long)]
        host: Option<String>,
        /// Replica index (0-based) for services with `replicas: > 1`.
        /// Defaults to 0.
        #[arg(short = 'r', long, default_value_t = 0)]
        replica: usize,
        /// Open a browser at the forwarded URL once the tunnel is up.
        /// Same heuristic as the printed link: HTTP for 80/3000/5050/…,
        /// HTTPS for 443. For non-web ports (databases, gRPC) `--scheme`
        /// can override.
        #[arg(short = 'o', long)]
        open: bool,
        /// Override the URL scheme used by the printed link / `--open`.
        /// `auto` runs the port-based heuristic (default); `http` /
        /// `https` force-wrap; `tcp` / `none` print bare `localhost:N`
        /// and suppress browser-open.
        #[arg(long, value_enum, default_value_t = PfScheme::Auto)]
        scheme: PfScheme,
        /// Print the assigned local port + remote endpoint as a single
        /// JSON line on stdout, then keep tunneling until SIGINT.
        /// Useful for scripts that want to read the chosen port.
        #[arg(long)]
        json: bool,
        /// How to reach the container. `auto` (default) tries the
        /// `publish:` block first and falls back to spawning a
        /// socat sidecar if the service doesn't publish the
        /// requested port — that's the "secure-by-default" path
        /// for services like api/web that only expose to Caddy.
        /// `published` errors instead of spawning. `sidecar`
        /// always spawns even when a publish exists.
        #[arg(long, value_enum, default_value_t = PfMode::Auto)]
        mode: PfMode,
    },
    /// Open VS Code in your browser, rooted in a running container's
    /// filesystem. Spawns a `codercom/code-server` sidecar on the host,
    /// shares the target's PID namespace, and serves `/proc/1/root` —
    /// the target's live rootfs — over an SSH tunnel.
    ///
    /// Usage:
    ///   yoink vscode api                   # open in browser
    ///   yoink vscode api --no-open         # print URL, don't open
    ///   yoink vscode api --port 8080       # pin local port
    Vscode {
        /// Service name as declared in the config.
        service: String,
        /// Pin to a specific host when the service runs on multiple.
        #[arg(long)]
        host: Option<String>,
        /// Replica index (0-based) for services with `replicas: > 1`.
        #[arg(short = 'r', long, default_value_t = 0)]
        replica: usize,
        /// Don't open a browser; just print the URL.
        #[arg(long)]
        no_open: bool,
        /// Pin the laptop-side port (otherwise OS-assigned).
        #[arg(long)]
        port: Option<u16>,
    },
    /// Like `shell` but spawns an `alpine` debug sidecar in the
    /// target's pid+net namespaces — for distroless / shell-less
    /// images. The sidecar is `--rm` and is force-removed on exit.
    Debug {
        /// Service name as declared in the config.
        service: String,
        /// Pin to a specific host when the service has replicas across
        /// multiple hosts.
        #[arg(long)]
        host: Option<String>,
        /// Image to use for the sidecar. Defaults to alpine.
        #[arg(long, default_value = "alpine")]
        image: String,
    },
    /// Launch the interactive ratatui dashboard.
    Tui {
        /// Initial mode to open.
        #[arg(long, value_enum, default_value_t = Mode::Dashboard)]
        mode: Mode,
        /// Enable mouse capture — scroll wheel selects rows / scrolls
        /// log views. Off by default because mouse capture takes the
        /// mouse away from the host terminal's native text-selection.
        #[arg(long)]
        mouse: bool,
    },
    /// Bounce a service's container without re-deploying. Stops the
    /// container with the configured drain, then starts it again.
    Restart {
        /// Service name as declared in the config.
        service: String,
        /// Pin to a specific host when the service has replicas.
        #[arg(long)]
        host: Option<String>,
    },
    /// SIGKILL a service's container (no graceful drain). Container
    /// stays around for inspect/logs; use `up` or `restart` to bring
    /// it back. Use this when the configured drain isn't fast enough.
    Kill {
        service: String,
        #[arg(long)]
        host: Option<String>,
        /// Skip the "are you sure?" confirmation.
        #[arg(long)]
        yes: bool,
    },
    /// Pre-warm a service's image on every host (or a specific one)
    /// without deploying. Useful right before a low-window deploy
    /// where the pull is the longest leg.
    Pull {
        service: String,
        /// Override the tag — same format as `up --tag`.
        #[arg(long)]
        tag: Option<String>,
        /// Restrict to one host.
        #[arg(long)]
        host: Option<String>,
    },
    /// Show the deploy history for a service — every yoink-managed
    /// container (running + exited) labeled with the service, sorted
    /// newest-first by deploy time. The `rollback` column marks the
    /// `current` generation, the `previous` one (the target of `yoink
    /// rollback`) and the older `retained` ones (targets of `yoink
    /// rollback --to <version>`).
    History {
        service: String,
        /// Maximum entries to print.
        #[arg(long, default_value_t = 20)]
        limit: usize,
        /// Output format. `text` is the default human-readable table;
        /// `json` is a stable schema for piping to `jq`.
        #[arg(long, value_enum, default_value_t = TableFormat::Text)]
        format: TableFormat,
    },
    /// Read or prune the on-host audit log — the JSONL stream yoink
    /// appends to `~/.local/state/yoink/host-audit/events.jsonl` on each managed
    /// host on every state-changing run (`up`, `rollback`, `prune`,
    /// `secrets rotate`). Survives `docker rm`, so it remembers
    /// containers no longer on the host.
    Audit {
        #[command(subcommand)]
        action: AuditAction,
    },
    /// `htop`-style snapshot of every running yoink-managed container
    /// across all hosts, sorted by CPU% descending. Single shot —
    /// wrap in \`watch -n 2 yoink top\` for a live display.
    Top {
        /// Maximum rows to print.
        #[arg(long, default_value_t = 30)]
        limit: usize,
        /// Output format. `text` is the default human-readable table;
        /// `json` is a stable schema for piping to `jq`.
        #[arg(long, value_enum, default_value_t = TableFormat::Text)]
        format: TableFormat,
    },
    /// List every docker network across all configured hosts.
    Networks {
        /// Restrict to one host.
        #[arg(long)]
        host: Option<String>,
    },
    /// List every docker volume across all configured hosts.
    Volumes {
        /// Restrict to one host.
        #[arg(long)]
        host: Option<String>,
    },
    /// Dense JSON dump of everything yoink can observe — config,
    /// per-host docker info, every yoink-managed container with
    /// inspect data, stats, log tail, and drift status. Designed to
    /// be piped into an LLM/agent for diagnosis: `yoink dump | pbcopy`.
    /// Env values containing secret-ish substrings are redacted.
    Dump {
        /// Lines of recent logs to include per container.
        #[arg(long, default_value_t = 50)]
        log_tail: u32,
    },
    /// Lint the config and (optionally) ping each host's docker daemon.
    /// Use this in CI before merging a yoink.yaml change.
    Validate {
        /// Also test the ssh+docker connection to every configured host.
        #[arg(long)]
        check_hosts: bool,
    },
    /// Diagnose common deploy-blockers before running `yoink up`.
    /// Checks every host is reachable, docker arches align (laptop vs
    /// host for any service with a `build:` block), age identity is
    /// loadable, DNS resolves for `domain:`-tagged services, and
    /// flags configurations that would fail mid-deploy.
    Doctor {
        /// Output as JSON instead of the default human-readable list.
        /// Each entry: `{severity, category, title, detail, fix}`.
        #[arg(long)]
        json: bool,
    },
    /// Render the Caddy admin-API JSON yoink would push for the
    /// current config. Read-only; useful for inspecting the proxy
    /// config or piping into `caddy adapt` / a debug Caddy's `/load`
    /// for schema-validation. Container upstream lookups are skipped
    /// (uses service-name fallbacks) so this works without a host
    /// connection.
    ProxyRender,
    /// Print the synthesized xcaddy Dockerfile for the current
    /// `proxy.xcaddy:` config. No docker calls; useful for code review,
    /// testing the build locally with `docker build -`, or pinning a
    /// specific Dockerfile in CI.
    ProxyDockerfile,
    /// Inspect or release the per-host deploy lock.
    ///
    /// Each `yoink up` acquires a sentinel container as a deploy lock so
    /// concurrent deploys can't interleave their reconciles. On a clean
    /// exit the sentinel goes away. On a crash (laptop closed mid-deploy,
    /// SIGKILL, network partition), the sentinel can outlive the deploy
    /// — `yoink lock status` shows where, and `yoink lock release` clears
    /// it (with `--yes` to confirm, since releasing while another
    /// operator is still deploying corrupts that deploy).
    Lock {
        #[command(subcommand)]
        action: LockAction,
    },
    /// Show what would change between the running container and the
    /// target spec for `service` (image SHA, env vars, ports, mounts).
    Diff {
        /// Service name as declared in the config.
        service: String,
        /// Override the target tag the same way `up --tag` does.
        #[arg(long)]
        tag: Option<String>,
    },
    /// Generate shell completions. e.g.
    ///   `yoink completions zsh > ~/.config/zsh/completions/_yoink`
    Completions {
        #[arg(value_enum)]
        shell: clap_complete::Shell,
    },
    /// Internal: print field values for shell completion. Hidden
    /// because it's plumbing for the bash/zsh snippet documented in
    /// the CLI reference; operators don't invoke it directly.
    #[command(name = "__complete", hide = true)]
    Complete {
        #[arg(value_enum)]
        what: CompleteKind,
    },
    /// Manage `age`-sealed secrets — the batteries-included default.
    ///
    /// `key generate` writes a fresh identity (default: `~/.config/yoink/keys/<recipient>.key`,
    /// mode 0600) and prints the public recipient to paste into yoink.yaml.
    /// `key public` prints the recipient yoink would use right now.
    /// `edit` opens `secrets.age` in your `$EDITOR` as plaintext dotenv,
    /// re-seals on save. `show` prints the masked or revealed contents.
    /// `seal` is the non-interactive form of `edit` (read dotenv from
    /// `--in` / stdin, write to `--out` / `secrets.age`). `rotate` swaps
    /// in a new identity, re-sealing every value against both the old
    /// and new recipients so CI can pick up the change without a flag-day.
    ///
    /// For non-age secrets (provider-managed via Doppler / 1Password /
    /// Vault / etc.) configure `secrets.provider: command` in yoink.yaml
    /// — the `secrets` subcommand only manages age-sealed files.
    Secrets {
        #[command(subcommand)]
        action: SecretsAction,
    },
    /// Manage `hosts:` entries — add, list, remove. Adds and removes
    /// write fragment files under `hosts/<name>.yaml` (auto-included
    /// via the `include:` glob), so yoink never has to round-trip-edit
    /// the operator's authored `yoink.yaml`.
    Hosts {
        #[command(subcommand)]
        action: HostsAction,
    },
}

/// CLI value enum mirror of `yoink::features::pf::SchemeOverride`. Lives in
/// main.rs so it can carry clap's `ValueEnum` derive without
/// pulling clap into the lib crate; converted via `From` on the
/// way into `cmd_pf`.
#[derive(Debug, Clone, Copy, Default, clap::ValueEnum)]
enum PfScheme {
    #[default]
    Auto,
    Http,
    Https,
    Tcp,
    None,
}

impl From<PfScheme> for yoink::features::pf::SchemeOverride {
    fn from(s: PfScheme) -> Self {
        match s {
            PfScheme::Auto => Self::Auto,
            PfScheme::Http => Self::Http,
            PfScheme::Https => Self::Https,
            PfScheme::Tcp => Self::Tcp,
            PfScheme::None => Self::None,
        }
    }
}

/// CLI value enum for `yoink pf --mode`. `auto` is the default and
/// covers both the published-port fast path and the sidecar
/// fallback. `published` errors when the service doesn't publish;
/// `sidecar` always spawns a socat sidecar even for services that
/// could use the fast path (rare; useful for "I want to bypass
/// docker-proxy and hit the container's :8080 directly").
#[derive(Debug, Clone, Copy, Default, clap::ValueEnum)]
enum PfMode {
    #[default]
    Auto,
    Published,
    Sidecar,
}

impl From<PfMode> for yoink::features::pf::Mode {
    fn from(m: PfMode) -> Self {
        match m {
            PfMode::Auto => Self::Auto,
            PfMode::Published => Self::Published,
            PfMode::Sidecar => Self::Sidecar,
        }
    }
}

/// What `yoink __complete` lists. Drives the dynamic-completion
/// snippets in the CLI reference docs — extend as new shell-completion
/// needs surface.
#[derive(Debug, Clone, Copy, clap::ValueEnum)]
enum CompleteKind {
    Services,
    Hosts,
    /// Yoink config files reachable from the current working
    /// directory. Walked depth-first, ranked by recency. Powers
    /// `yoink -c <TAB>`.
    Configs,
}

/// Subcommands for `yoink secrets`.
#[derive(clap::Subcommand)]
enum SecretsAction {
    /// Manage the age identity used to (un)seal `secrets.age`. The
    /// identity is just an X25519 keypair; the public half lands in
    /// `secrets.recipients:` of `yoink.yaml`, and the private half
    /// gets routed through whatever secret manager you already use
    /// (GitHub Actions secret, 1Password, AWS Secrets Manager, …).
    /// See `docs/recipes/secrets-*` for per-tool wiring.
    Key {
        #[command(subcommand)]
        action: KeyAction,
    },
    /// Decrypt the sealed file into `$EDITOR`, then re-seal on save.
    /// Creates the file if it doesn't exist yet.
    Edit,
    /// Decrypt and print the sealed file. Values are masked unless
    /// `--reveal` is passed; keys are always shown.
    Show {
        /// Print the actual secret values instead of masks.
        #[arg(long)]
        reveal: bool,
    },
    /// Decrypt and print the sealed bundle as shell-evalable
    /// `export KEY='value'` lines, for loading secrets into your
    /// current shell during local development:
    ///
    ///   source <(yoink secrets env)
    ///   # or
    ///   eval "$(yoink secrets env)"
    ///
    /// Values are POSIX single-quote-escaped so embedded quotes,
    /// newlines, and `$` are passed through literally. Pass
    /// `--no-export` to drop the `export ` prefix (useful for
    /// piping into a `.env`-style file consumed by tools like
    /// `docker run --env-file`).
    ///
    /// Refuses to run in CI by default — same guard as
    /// `secrets show --reveal`. Override with
    /// `YOINK_ALLOW_REVEAL_IN_CI=1` if you really mean it.
    Env {
        /// Emit bare `KEY='value'` lines instead of
        /// `export KEY='value'`. Use when feeding tools that
        /// consume dotenv-style files rather than shell `source`.
        #[arg(long)]
        no_export: bool,
        /// Apply a named profile from `secrets.profiles` in
        /// `yoink.yaml`: filter the bundle to the profile's `include`
        /// keys, rename per the profile's `rename` map, and emit
        /// `unset 'KEY'` lines for each `unset:` entry before the
        /// exports. Designed for Terraform / CI consumers — see the
        /// "use the bundle from terraform" how-to.
        #[arg(long, value_name = "NAME")]
        profile: Option<String>,
    },
    /// One-shot: read a plaintext dotenv from `--in` (or stdin) OR
    /// individual `--as KEY=...` pairs, **merge** into the existing
    /// sealed bundle (matching `secrets ssh-key generate --seal-as`'s
    /// behavior), seal against the recipients in `yoink.yaml`, write
    /// to `secrets.age` (or `--out`). Use `--replace` to opt into
    /// the wholesale-rewrite mode for the rare cases where you want
    /// to start from scratch.
    Seal {
        /// Plaintext dotenv input. `-` (or unset) reads from stdin.
        /// Mutually exclusive with `--as`.
        #[arg(long, value_name = "PATH", conflicts_with = "as_pairs")]
        r#in: Option<PathBuf>,
        /// Set a single key directly: `--as KEY=value` for a literal,
        /// or `--as KEY=@PATH` to read the value from a file (useful
        /// for multi-line PEMs / SSH keys without the dotenv-quoting
        /// dance). Repeatable. Mutually exclusive with `--in`.
        #[arg(long = "as", value_name = "KEY=VALUE", action = clap::ArgAction::Append)]
        as_pairs: Vec<String>,
        /// Output path. Defaults to the configured `secrets.file:`
        /// (or `secrets.age` next to `yoink.yaml`).
        #[arg(long)]
        out: Option<PathBuf>,
        /// Wholesale-rewrite the sealed bundle with only the input
        /// keys. Default behavior is to merge — you almost never
        /// want this unless you're deliberately starting fresh.
        /// When the rewrite would remove keys, the operator is
        /// asked to confirm; pass `--yes` to skip the prompt.
        #[arg(long)]
        replace: bool,
        /// Skip confirmation prompts (currently used by `--replace`
        /// when it would drop existing keys).
        #[arg(long, short = 'y')]
        yes: bool,
    },
    /// Generate a new identity and re-seal `secrets.age` against
    /// both the existing recipients AND the new public key. Prints
    /// the new secret for pasting into a GitHub Actions secret. After
    /// CI is updated to the new key, edit `yoink.yaml` to remove the
    /// old recipient and run `yoink secrets seal < /dev/null` to
    /// re-seal under the new recipients only. `rotate` does not edit
    /// `yoink.yaml`: add the printed recipient to `secrets.recipients:`
    /// yourself.
    Rotate,
    /// Manage SSH keypairs used by yoink itself (e.g. host
    /// `ssh_key_secret:` references). Subcommands operate on
    /// already-sealed bundles, so the private half never touches disk
    /// in plaintext.
    SshKey {
        #[command(subcommand)]
        action: SshKeyAction,
    },
}

#[derive(clap::Subcommand)]
enum SshKeyAction {
    /// Generate a fresh ed25519 SSH keypair, seal the private half
    /// into the configured `secrets.age` under `--seal-as <NAME>`, and
    /// print the OpenSSH-format public key to stdout (one line, ready
    /// to pipe into `hcloud ssh-key create --public-key-from-file -`,
    /// `gh ssh-key add`, your provider's SSH-key form, etc.).
    ///
    /// The private half is generated in memory and committed straight
    /// into the sealed bundle — no plaintext PEM ever lands in /tmp,
    /// no `shred` cleanup needed. Existing keys in the bundle are
    /// preserved (same merge logic as `yoink secrets edit`).
    Generate {
        /// Name to seal the private key under. Becomes the secret key
        /// referenced by `hosts[].ssh_key_secret:` (or any other yoink
        /// surface that resolves a sealed value by name).
        #[arg(long = "seal-as", value_name = "NAME")]
        seal_as: String,
        /// Optional comment baked into the OpenSSH key header. Mirrors
        /// `ssh-keygen -C`. Default: empty.
        #[arg(long, value_name = "TEXT")]
        comment: Option<String>,
    },
    /// Print the OpenSSH-format public key derived from a sealed SSH
    /// private key, one line on stdout. Useful for piping into provider
    /// SSH-key-upload commands without re-extracting the public half:
    ///
    ///   hcloud ssh-key create --name yoink-scratch \
    ///     --public-key-from-file <(yoink secrets ssh-key public --name `DEPLOY_SSH_KEY`)
    Public {
        /// Name of the sealed SSH private key to derive the public from.
        #[arg(long, value_name = "NAME")]
        name: String,
    },
}

#[derive(clap::Subcommand)]
enum KeyAction {
    /// Generate a fresh age identity. By default the secret key is
    /// saved to `~/.config/yoink/keys/<public-recipient>.key` (mode
    /// 0o600) and yoink will discover it automatically next time —
    /// no env var, no per-project gitignore. The public recipient is
    /// printed for adding to `secrets.recipients:` in `yoink.yaml`.
    ///
    /// Filename = public recipient means multiple projects with
    /// distinct identities coexist in one dir without collisions.
    ///
    /// Pass `--out PATH` to write to a specific file (e.g. for CI or
    /// to keep the key alongside a project), or `--print` to send the
    /// secret to stdout for piping/pasting yourself.
    Generate {
        /// Write the secret key to PATH (mode 0o600) instead of the
        /// default keys dir. Refuses to overwrite an existing file
        /// unless `--force`.
        #[arg(long, conflicts_with = "print")]
        out: Option<PathBuf>,
        /// Overwrite an existing identity at the destination.
        #[arg(long)]
        force: bool,
        /// Print the secret to stdout instead of writing it to disk.
        /// Use when piping into a CI secret (`yoink secrets key
        /// generate --print | gh secret set YOINK_AGE_KEY`) or a
        /// password manager.
        #[arg(long)]
        print: bool,
        /// macOS: store the secret key in the login keychain instead of
        /// a file. The key never touches disk.
        #[arg(long, conflicts_with_all = ["out", "print", "force"])]
        keychain: bool,
    },
    /// Print the public recipient (`age1…`) derived from the
    /// currently-resolved identity. Useful for "is the key in my
    /// shell the same one yoink.yaml expects?" sanity checks.
    /// Identity resolution: `YOINK_AGE_KEY` (raw) →
    /// `YOINK_AGE_KEY_FILE` (path) → macOS keychain →
    /// `~/.config/yoink/keys/` → `~/.config/yoink/age.key`.
    Public,
    /// macOS: move an identity into the login keychain. Reads a key
    /// file (default: the file that holds this project's identity) or
    /// stdin with `-`, stores the identity, reads it back, and then
    /// asks before it deletes the file.
    Import {
        /// Required. The keychain is the only import destination.
        #[arg(long, required = true)]
        keychain: bool,
        /// Key file to import, or `-` for stdin. Stdin lets a restore
        /// from a password manager skip the disk.
        path: Option<String>,
        /// Delete the key file after the import without asking.
        #[arg(long, short = 'y')]
        yes: bool,
    },
    /// macOS: print this project's identity from the login keychain,
    /// for a backup. Refuses in CI, as `secrets show --reveal` does.
    Export {
        /// Required. The keychain is the only export source.
        #[arg(long, required = true)]
        keychain: bool,
        /// Write the identity to PATH (mode 0o600) instead of stdout.
        /// Refuses to overwrite an existing file unless `--force`.
        #[arg(long)]
        out: Option<PathBuf>,
        /// Overwrite an existing file at `--out`.
        #[arg(long, requires = "out")]
        force: bool,
    },
    /// List the identities yoink finds for this project, with the
    /// source of each one. A `*` marks the one yoink uses.
    List {
        /// List every yoink key on this machine instead: each keychain
        /// item with the project it was created for, and each key file.
        /// Shows keys of other projects and of projects that are gone.
        #[arg(long)]
        all: bool,
    },
    /// macOS: delete an identity from the login keychain.
    Remove {
        /// Required. yoink removes keychain items only, never files.
        #[arg(long, required = true)]
        keychain: bool,
        /// The age recipient (`age1…`) of the identity to delete.
        recipient: String,
        /// Delete without the confirmation.
        #[arg(long, short = 'y')]
        yes: bool,
    },
}

/// Subcommands for `yoink lock`.
#[derive(clap::Subcommand)]
enum LockAction {
    /// Print holder + age of the deploy lock on each configured host.
    Status,
    /// Force-remove the deploy lock sentinel on each host. Use with
    /// care — only safe when no operator is actually deploying.
    Release {
        /// Restrict to one host instead of all.
        #[arg(long)]
        host: Option<String>,
        /// Skip the "are you sure?" confirmation.
        #[arg(long)]
        yes: bool,
    },
}

/// Subcommands for `yoink maintenance`.
#[derive(clap::Subcommand)]
enum MaintenanceAction {
    /// Answer the requests of the services with the 503 maintenance
    /// page (`maintenance_page:`, else a built-in page).
    On {
        #[command(flatten)]
        scope: MaintenanceScope,
        /// Text for the built-in page. yoink escapes it as HTML.
        #[arg(long, value_name = "TEXT")]
        message: Option<String>,
    },
    /// Route the requests of the services to their containers again.
    Off {
        #[command(flatten)]
        scope: MaintenanceScope,
        /// Replace the state with the empty state, also when yoink
        /// cannot read the state file. Ends maintenance for every
        /// service on the host. Asks for confirmation unless `--yes` is
        /// set.
        #[arg(long, conflicts_with = "services")]
        reset: bool,
        /// Skip the confirmation of `--reset`. Required when stdin is
        /// not a TTY.
        #[arg(long, requires = "reset")]
        yes: bool,
    },
    /// Show for each proxy host and service whether maintenance is on.
    Status {
        #[command(flatten)]
        scope: MaintenanceScope,
    },
}

#[derive(clap::Args)]
struct MaintenanceScope {
    /// Only these routed services. Repeatable. Default: every service
    /// with `domain:`.
    #[arg(long = "service", short = 's', value_name = "NAME")]
    services: Vec<String>,
    /// Only this host (address as declared in the config).
    #[arg(long, value_name = "HOST")]
    host: Option<String>,
}

/// Subcommands for `yoink audit`. Read-only: nothing under `audit`
/// emits new audit events.
#[derive(clap::Subcommand)]
enum AuditAction {
    /// Merge events from the operator-side log
    /// (`$XDG_STATE_HOME/yoink/audit/events.jsonl`) with each host's
    /// on-host log, dedupe on `event_id`, sort newest-first.
    Log {
        /// Restrict the host-side fetch to one host. Operator-log
        /// events are still included; add `--origin host` to see
        /// only that host's events.
        #[arg(long)]
        host: Option<String>,
        /// Restrict to one service.
        #[arg(long)]
        service: Option<String>,
        /// Show only events tagged with this `deploy_id`.
        #[arg(long, value_name = "ID")]
        deploy_id: Option<String>,
        /// Filter by event name (e.g. `ContainerCreated`). Repeatable.
        #[arg(long, value_name = "NAME", action = clap::ArgAction::Append)]
        event: Vec<String>,
        /// Restrict to events written on the operator side
        /// (`RunStarted`/`RunFinished`, validation/build failures) or
        /// host side (per-host container ops, lock acquire/release).
        #[arg(long, value_name = "operator|host")]
        origin: Option<String>,
        /// Window relative to now: `30m`, `24h`, `7d`. Default: `7d`.
        #[arg(long, value_name = "DURATION", default_value = "7d")]
        since: String,
        /// Cap on rows printed (after filter + sort).
        #[arg(long, default_value_t = 100)]
        limit: usize,
        /// Output format. `text` is human-readable; `json` is the raw
        /// JSONL (one event per line, no pretty-printing).
        #[arg(long, value_enum, default_value_t = TableFormat::Text)]
        format: TableFormat,
    },
    /// Show every event for one run, ordered by timestamp, across all
    /// hosts. Useful for reconstructing what a single `yoink up` did.
    Run {
        /// The `deploy_id` from `yoink audit log`.
        deploy_id: String,
        /// Output format.
        #[arg(long, value_enum, default_value_t = TableFormat::Text)]
        format: TableFormat,
    },
    /// Remove rotated audit files (`events-*.jsonl`) older than
    /// `--keep`. The active `events.jsonl` is never touched.
    Gc {
        /// Retention window. Defaults to 90 days.
        #[arg(long, value_name = "DURATION", default_value = "90d")]
        keep: String,
        /// Restrict to one host.
        #[arg(long)]
        host: Option<String>,
        /// Print what would be removed without actually deleting.
        #[arg(long)]
        dry_run: bool,
    },
}

#[derive(clap::Subcommand)]
enum HostsAction {
    /// Append a host entry to the fleet by writing a fragment file
    /// at `<dest-dir>/<name>.yaml`. The fragment is auto-included
    /// when `yoink.yaml` has a glob like `include: [hosts/*.yaml]`.
    /// After write, the resulting fleet is parsed end-to-end to
    /// confirm the new host doesn't collide with an existing address;
    /// if it does, the fragment is removed and the command errors.
    Add {
        /// Hostname or IP yoink will SSH into. Mutually exclusive with
        /// `--address-secret`. `host:port` and `[ipv6]:port` are split:
        /// the port is written to `port:`, not into `address:`.
        #[arg(long, value_name = "ADDR", conflicts_with = "address_secret")]
        address: Option<String>,
        /// SSH port, when the host's sshd does not listen on 22.
        /// Omit it to let ssh decide (22, or `~/.ssh/config`).
        #[arg(long, value_name = "PORT", value_parser = clap::value_parser!(u16).range(1..))]
        port: Option<u16>,
        /// Name of a sealed-secret entry holding the host address (IP
        /// or hostname). Resolved at deploy time. Use this when the
        /// deploy config sits in a public repo and the host's address
        /// itself is sensitive. Mutually exclusive with `--address`.
        #[arg(long = "address-secret", value_name = "NAME")]
        address_secret: Option<String>,
        /// SSH user. Must be in the host's `docker` group, or be `root`.
        #[arg(long, value_name = "USER", default_value = "root")]
        user: String,
        /// Name of a sealed SSH private key to use for connections.
        /// When set, yoink decrypts the key into a per-process tempfile
        /// and uses it instead of the operator's ssh-agent.
        #[arg(long = "ssh-key-secret", value_name = "NAME")]
        ssh_key_secret: Option<String>,
        /// Logical name; becomes the fragment filename. Required when
        /// the address is sealed (no literal value to derive from).
        /// Default: derived from the address with `:` and `.` swapped
        /// for `-`.
        #[arg(long, value_name = "NAME")]
        name: Option<String>,
        /// Directory to write the fragment into. The directory is
        /// created if absent. Default: `hosts`.
        #[arg(long = "dest-dir", value_name = "DIR", default_value = "hosts")]
        dest_dir: PathBuf,
    },
    /// List host entries in the loaded config, one per line. Includes
    /// hosts from fragments.
    List,
    /// Remove the fragment file at `<dest-dir>/<name>.yaml`. Errors
    /// if the file doesn't exist (so a typo doesn't silently no-op).
    Remove {
        #[arg(value_name = "NAME")]
        name: String,
        #[arg(long = "dest-dir", value_name = "DIR", default_value = "hosts")]
        dest_dir: PathBuf,
    },
}

/// Quiet level: 0 = normal, 1 = `-q` (status lines suppressed),
/// 2+ = `-qq` (everything but the bail-out error suppressed).
/// Set once at startup and read via [`quiet_level`] from anywhere.
static QUIET: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

fn quiet_level() -> u8 {
    QUIET.load(std::sync::atomic::Ordering::Relaxed)
}

/// Use in place of `eprintln!` for *informational* progress lines.
/// Suppressed at `-q` and above. Errors and warnings should remain
/// `eprintln!` so they always reach the user.
macro_rules! info_eprintln {
    ($($arg:tt)*) => {{
        if $crate::quiet_level() == 0 {
            eprintln!($($arg)*);
        }
    }};
}

/// Page `content` through `$PAGER` when stdout is a TTY (clig.dev:
/// "Use pagers for lengthy output"). Falls back to `less -FIRX` when
/// `$PAGER` is unset and to a plain print when `less` is unavailable
/// or stdout is piped. The `-FIRX` flags make `less` quit if the
/// content fits on one screen and avoid clearing it on exit.
fn page_output(content: &str) {
    use std::process::{Command, Stdio};

    if !io::stdout().is_terminal() {
        print!("{content}");
        return;
    }
    let pager_cmd = std::env::var("PAGER").unwrap_or_else(|_| "less -FIRX".to_string());
    let mut parts = pager_cmd.split_whitespace();
    let Some(bin) = parts.next() else {
        print!("{content}");
        return;
    };
    let args: Vec<&str> = parts.collect();
    let Ok(mut child) = Command::new(bin).args(&args).stdin(Stdio::piped()).spawn() else {
        // Pager binary not on PATH — print directly rather than fail.
        print!("{content}");
        return;
    };
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(content.as_bytes());
    }
    let _ = child.wait();
}

/// TTY-gated interactive confirmation for destructive operations
/// (clig.dev: severe changes require non-trivial confirmation).
/// Thin wrapper around [`yoink::base::prompt::confirm`] in `Destructive`
/// mode — kept for the `bail!`-on-reject ergonomic so callers can
/// `confirm_destructive(...)?` without a separate match.
fn confirm_destructive(prompt: &str) -> Result<()> {
    use yoink::base::prompt::{ConfirmKind, confirm};
    if !confirm(prompt, ConfirmKind::Destructive, false)? {
        anyhow::bail!("aborted");
    }
    Ok(())
}

/// Raise the soft `RLIMIT_NOFILE` to the hard limit. macOS launches
/// processes with `maxfiles = 256` by default (see `launchctl limit
/// maxfiles`), regardless of what the parent shell's `ulimit -n`
/// reports. yoink can blow through 256 fds in a long TUI session
/// because bollard's ssh transport keeps an idle hyper pool of
/// openssh-mux'd `docker system dial-stdio` sessions, plus each long-
/// lived stream (logs, events) holds its own pool entry. Bumping the
/// soft limit to the hard limit at startup is the cheap, durable fix
/// — far simpler than wiring up an alternative transport, and works
/// regardless of how the binary is launched.
#[allow(unsafe_code)]
fn raise_fd_limit() {
    let mut lim = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: getrlimit fills `lim` from a kernel-provided value; the
    // pointer is to a properly-aligned local `rlimit` we own.
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &raw mut lim) } != 0 {
        return;
    }
    if lim.rlim_cur >= lim.rlim_max {
        return;
    }
    // macOS quirk: `rlim_max` is often `RLIM_INFINITY`, but the kernel
    // actually caps `setrlimit` to `kern.maxfilesperproc` (~12k–24k).
    // Try the hard limit first; if that's rejected, fall back to a
    // generous concrete value.
    lim.rlim_cur = lim.rlim_max;
    // SAFETY: pointer is to a local `rlimit` with both fields set.
    if unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &raw const lim) } == 0 {
        return;
    }
    lim.rlim_cur = 65_536;
    // SAFETY: same as above; final fallback attempt.
    let _ = unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &raw const lim) };
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    raise_fd_limit();
    let cli = Cli::parse();
    let is_tui = matches!(cli.command, Command::Tui { .. });
    QUIET.store(cli.quiet, std::sync::atomic::Ordering::Relaxed);
    // `--color` is parsed and exposed for future colored output; today
    // only `NO_COLOR` is read, by both `tracing` (env-detected) and the
    // TUI's `hl` spawn. Calling `enabled()` here keeps the value alive
    // for clap's --help validation but otherwise is a no-op until a
    // colored output path actually consults it.
    let _ = cli.color.enabled(io::stderr().is_terminal());
    init_logging(cli.verbose, is_tui);

    match run(cli).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("yoink: {err:#}");
            ExitCode::FAILURE
        }
    }
}

fn init_logging(verbose: u8, is_tui: bool) {
    let default_level = match verbose {
        0 => Level::WARN,
        1 => Level::INFO,
        2 => Level::DEBUG,
        _ => Level::TRACE,
    };
    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new(default_level.to_string()));
    let builder = tracing_subscriber::fmt().with_env_filter(filter);
    if is_tui {
        // The TUI takes over the alt-screen; tracing on stderr would
        // scribble straight onto the rendered widgets. Send logs to
        // a file under XDG state dir so the operator can `tail -f`
        // them in another terminal during a TUI session.
        let path = log_file_path();
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let writer = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .ok();
        match writer {
            Some(file) => {
                let _ = builder.with_writer(std::sync::Mutex::new(file)).try_init();
            }
            None => {
                // Fall back to a no-op writer — anything's better
                // than letting tracing scribble over the TUI.
                let _ = builder.with_writer(io::sink).try_init();
            }
        }
        eprintln!("yoink tui: logs → {}", path.display());
    } else {
        let _ = builder.with_writer(io::stderr).try_init();
    }
}

/// Per-OS state directory for the TUI log file. Falls back to
/// `/tmp/yoink-tui.log` if neither `XDG_STATE_HOME` nor `HOME` are
/// set.
fn log_file_path() -> PathBuf {
    if let Some(xdg) = std::env::var_os("XDG_STATE_HOME") {
        return PathBuf::from(xdg).join("yoink").join("tui.log");
    }
    if let Some(home) = std::env::var_os("HOME") {
        return PathBuf::from(home)
            .join(".local/state/yoink")
            .join("tui.log");
    }
    PathBuf::from("/tmp/yoink-tui.log")
}

#[allow(clippy::too_many_lines)] // one big match dispatch; splitting buys nothing
async fn run(cli: Cli) -> Result<()> {
    // macOS cannot show the keychain prompt in an SSH session. Without
    // this, a read that needs a question waits on a dialog nobody sees.
    // With prompts off the read fails at once, and yoink says that the
    // keychain does not work over SSH. A read that needs no question
    // still works.
    let _no_keychain_prompts =
        yoink::base::keychain::in_ssh_session().then(yoink::base::keychain::no_prompts);

    if let Some(result) = run_bootstrap(&cli.command, &cli.config) {
        return result;
    }

    // `yoink add` may be the very command that fixes a dangling
    // reference (e.g. `depends_on: [postgres]` written before
    // `yoink add postgres` ran), so it loads through the relaxed
    // path that skips cross-service validation. Every other command
    // assumes a deployable config.
    let mut config = if matches!(cli.command, Command::Add { .. }) {
        Config::load_from_path_relaxed(&cli.config)
    } else {
        Config::load_from_path(&cli.config)
    }
    .with_context(|| format!("loading {}", cli.config.display()))?;

    // Warn (best-effort) if the config file's branch has upstream
    // commits touching the file that aren't pulled yet — operators
    // get bitten by deploying from a stale local copy when a
    // teammate landed a fragment edit on `origin/main` they haven't
    // pulled. Skipped for non-deploying commands (validate /
    // proxy-render / completions / dump) so the noise doesn't appear
    // when the operator is just inspecting state.
    if !matches!(
        cli.command,
        Command::Validate { .. }
            | Command::Completions { .. }
            | Command::ProxyRender
            | Command::ProxyDockerfile
            | Command::Dump { .. }
            | Command::Doctor { .. }
    ) {
        check_config_freshness(
            &cli.config,
            cli.require_latest_config || env_flag_truthy("YOINK_REQUIRE_LATEST_CONFIG"),
        )?;
    }

    // Sealed host addresses need the age identity, and the identity can
    // sit behind a keychain prompt. Each command says what it needs.
    match host_addresses(&cli.command) {
        HostAddresses::NotNeeded => {}
        HostAddresses::Required => resolve_sealed_host_addresses(&mut config, false).await?,
        HostAddresses::BestEffort => resolve_sealed_host_addresses(&mut config, true).await?,
        HostAddresses::Quiet => {
            // If prompts cannot be turned off, stay away from the keychain.
            let quiet = yoink::base::keychain::no_prompts();
            if quiet.active() {
                resolve_sealed_host_addresses(&mut config, true).await?;
            }
        }
    }

    match cli.command {
        Command::Add {
            r#ref,
            from_path,
            yes,
            up,
            refresh,
            var,
        } => {
            let outcome = yoink::features::add::cmd_add(
                &config,
                &cli.config,
                yoink::features::add::AddOpts {
                    r#ref,
                    from_path,
                    yes,
                    up,
                    refresh,
                    vars: var,
                },
            )
            .await?;
            if outcome.deploy_requested {
                // include: edits + new fragment files mean the in-memory
                // config we loaded above is now stale. Reload before
                // running up so the freshly-added service is included.
                let mut reloaded = Config::load_from_path(&cli.config)
                    .with_context(|| format!("reloading {}", cli.config.display()))?;
                resolve_sealed_host_addresses(&mut reloaded, false).await?;
                let no_services: Vec<String> = Vec::new();
                let no_tags: Vec<String> = Vec::new();
                cmd_up(
                    &reloaded,
                    UpOptions {
                        services: &no_services,
                        tag_args: &no_tags,
                        allow_dirty: false,
                        dry_run: false,
                        format: DryRunFormat::Text,
                        no_registry: false,
                        transport: TransportMode::Auto.into(),
                        build: false,
                        rebuild_proxy: false,
                        force: false,
                        here: false,
                        plan: false,
                        watch: false,
                        config_path: &cli.config,
                    },
                )
                .await
            } else {
                Ok(())
            }
        }
        Command::Preflight { wait } => cmd_preflight(&config, wait).await,
        Command::Up {
            services,
            tag,
            allow_dirty,
            dry_run,
            format,
            no_registry,
            transport,
            build,
            rebuild_proxy,
            force,
            here,
            plan,
            watch,
        } => {
            cmd_up(
                &config,
                UpOptions {
                    services: &services,
                    tag_args: &tag,
                    allow_dirty,
                    dry_run,
                    format,
                    no_registry,
                    transport: transport.into(),
                    build,
                    rebuild_proxy,
                    force,
                    here,
                    plan,
                    watch,
                    config_path: &cli.config,
                },
            )
            .await
        }
        Command::Build {
            services,
            tag,
            allow_dirty,
            no_cache,
            push,
        } => {
            cmd_build(
                &config,
                BuildOptions {
                    services: &services,
                    tag_args: &tag,
                    allow_dirty,
                    no_cache,
                    push,
                },
            )
            .await
        }
        Command::Status { json } => cmd_status(&config, json).await,
        Command::Rollback {
            service,
            host,
            to,
            all_hosts,
            dry_run,
        } => {
            cmd_rollback(
                &config,
                service.as_deref(),
                host.as_deref(),
                to.as_deref(),
                all_hosts,
                dry_run,
            )
            .await
        }
        Command::Prune { dry_run, keep } => cmd_prune(&config, dry_run, keep).await,
        Command::Down {
            services,
            host,
            yes,
            dry_run,
            volumes,
        } => {
            let req = yoink::features::down::DownRequest {
                services,
                host,
                volumes,
            };
            let ops: std::sync::Arc<dyn DockerOps> =
                std::sync::Arc::new(build_real_ops(&config, None).await?);
            yoink::features::down::cmd_down(ops, &config, &req, yes, dry_run).await
        }
        Command::Maintenance { action } => cmd_maintenance(&config, action).await,
        Command::Exec { service, host, cmd } => {
            cmd_exec(&config, &service, host.as_deref(), cmd).await
        }
        Command::Logs {
            service,
            host,
            follow,
            tail,
        } => cmd_logs(&config, &service, host.as_deref(), follow, tail).await,
        Command::Version { service } => cmd_version(&config, &service).await,
        Command::Shell { service, host } => {
            cmd_pty(&config, &service, host.as_deref(), PtyMode::Exec).await
        }
        Command::Pf {
            service,
            port,
            host,
            replica,
            open,
            scheme,
            json,
            mode,
        } => {
            cmd_pf(
                &config,
                &service,
                port.as_deref(),
                host.as_deref(),
                replica,
                open,
                scheme.into(),
                json,
                mode.into(),
            )
            .await
        }
        Command::Vscode {
            service,
            host,
            replica,
            no_open,
            port,
        } => {
            let ops: std::sync::Arc<dyn DockerOps> =
                std::sync::Arc::new(build_real_ops(&config, None).await?);
            yoink::features::vscode::cmd_vscode(
                &config,
                &service,
                yoink::features::vscode::VscodeOptions {
                    host_filter: host,
                    replica,
                    open: !no_open,
                    local_port: port,
                },
                ops,
            )
            .await
        }
        Command::Debug {
            service,
            host,
            image,
        } => cmd_pty(&config, &service, host.as_deref(), PtyMode::Debug { image }).await,
        Command::Restart { service, host } => cmd_restart(&config, &service, host.as_deref()).await,
        Command::Kill { service, host, yes } => {
            cmd_kill(&config, &service, host.as_deref(), yes).await
        }
        Command::Pull { service, tag, host } => {
            cmd_pull(&config, &service, tag.as_deref(), host.as_deref()).await
        }
        Command::History {
            service,
            limit,
            format,
        } => cmd_history(&config, &service, limit, format).await,
        Command::Audit { action } => cmd_audit(&config, action).await,
        Command::Top { limit, format } => cmd_top(&config, limit, format).await,
        Command::Networks { host } => cmd_networks(&config, host.as_deref()).await,
        Command::Volumes { host } => cmd_volumes(&config, host.as_deref()).await,
        Command::Dump { log_tail } => cmd_dump(&config, log_tail).await,
        Command::Validate { check_hosts } => cmd_validate(&config, check_hosts).await,
        Command::Doctor { json } => cmd_doctor(&config, json).await,
        Command::ProxyRender => cmd_proxy_render(&config).await,
        Command::ProxyDockerfile => cmd_proxy_dockerfile(&config),
        Command::Lock { action } => cmd_lock(&config, action).await,
        Command::Diff { service, tag } => cmd_diff(&config, &service, tag.as_deref()).await,
        Command::Completions { shell } => {
            cmd_completions(shell);
            Ok(())
        }
        Command::Complete { what } => {
            cmd_complete(&config, what);
            Ok(())
        }
        Command::Secrets { action } => cmd_secrets(&config, action),
        Command::Hosts { action } => cmd_hosts(&config, cli.config.clone(), action),
        Command::Tui { mode, mouse } => cmd_tui(&config, cli.config.clone(), mode, mouse).await,
        Command::Init { .. } => unreachable!("init handled by run_bootstrap"),
    }
}

async fn cmd_maintenance(config: &Config, action: MaintenanceAction) -> Result<()> {
    use yoink::features::maintenance::{self, Change, MaintenanceRequest};
    let (scope, change) = match action {
        MaintenanceAction::On { scope, message } => (scope, Some(Change::On { message })),
        MaintenanceAction::Off {
            scope,
            reset: true,
            yes,
        } => {
            if !yes {
                confirm_destructive(&format!(
                    "about to replace the maintenance state of the proxy on {} with the empty \
                     state. Maintenance ends for every service on the host, also for services \
                     that yoink cannot read from the old file.",
                    scope.host.as_deref().unwrap_or("each proxy host"),
                ))?;
            }
            (scope, Some(Change::Reset))
        }
        MaintenanceAction::Off { scope, .. } => (scope, Some(Change::Off)),
        MaintenanceAction::Status { scope } => (scope, None),
    };
    let req = MaintenanceRequest {
        services: scope.services,
        host: scope.host,
    };
    let ops: std::sync::Arc<dyn DockerOps> =
        std::sync::Arc::new(build_real_ops(config, None).await?);
    match change {
        Some(change) => maintenance::cmd_change(ops, config, &req, &change).await,
        None => maintenance::cmd_status(&*ops, config, &req).await,
    }
}

async fn cmd_preflight(config: &Config, wait: Option<Duration>) -> Result<()> {
    config.require_hosts()?;
    let ops = build_real_ops(config, None).await?;
    let mut had_error = false;
    for host in config.fleet() {
        match probe_host_with_wait(&ops, &host, wait).await {
            Ok(v) => eprintln!(
                "✓ {}: docker {} (api {}) on {}/{}",
                host.address,
                v.server_version.as_deref().unwrap_or("?"),
                v.api_version.as_deref().unwrap_or("?"),
                v.os.as_deref().unwrap_or("?"),
                v.arch.as_deref().unwrap_or("?"),
            ),
            Err(e) => {
                had_error = true;
                eprintln!("✗ {}: {e:#}", host.address);
            }
        }
    }
    if had_error {
        anyhow::bail!("preflight failed for one or more hosts");
    }
    Ok(())
}

/// Poll `ops.version(host)` until it returns Ok or the deadline lapses.
/// `wait = None` is one-shot. Returns the last error on timeout so the
/// caller can surface what kept the host unreachable.
async fn probe_host_with_wait(
    ops: &dyn DockerOps,
    host: &Host,
    wait: Option<Duration>,
) -> Result<yoink::docker_ops::DockerVersion> {
    let Some(budget) = wait else {
        return ops.version(host).await.map_err(anyhow::Error::from);
    };
    let deadline = std::time::Instant::now() + budget;
    let mut delay = Duration::from_secs(2);
    let mut attempt: u32 = 0;
    loop {
        attempt += 1;
        match ops.version(host).await {
            Ok(v) => {
                if attempt > 1 {
                    eprintln!(
                        "… {}: docker reachable after {attempt} attempt(s)",
                        host.address
                    );
                }
                return Ok(v);
            }
            Err(e) => {
                let now = std::time::Instant::now();
                if now >= deadline {
                    return Err(anyhow::Error::from(e).context(format!(
                        "host {} unreachable after {attempt} attempt(s) within {budget:?}",
                        host.address
                    )));
                }
                let remaining = deadline.saturating_duration_since(now);
                let sleep_for = delay.min(remaining);
                eprintln!(
                    "… {}: not reachable yet (attempt {attempt}); retrying in {sleep_for:?}",
                    host.address
                );
                tokio::time::sleep(sleep_for).await;
                delay = (delay * 2).min(Duration::from_secs(15));
            }
        }
    }
}

// Each bool is a discrete CLI flag; collapsing them would just hide
// the same surface area behind an enum.
#[allow(clippy::struct_excessive_bools)]
struct UpOptions<'a> {
    services: &'a [String],
    tag_args: &'a [String],
    allow_dirty: bool,
    dry_run: bool,
    format: DryRunFormat,
    no_registry: bool,
    transport: yoink::transport::Transport,
    build: bool,
    /// Force a fresh xcaddy build even when `image_present` would
    /// short-circuit. Threaded through to `prefetch_images` →
    /// `ensure_xcaddy_image`. No-op when `proxy.xcaddy:` is unset.
    rebuild_proxy: bool,
    force: bool,
    /// Pin every selected service to the current git short SHA.
    here: bool,
    /// Friendlier alias for `dry_run` — same machinery, different name.
    plan: bool,
    /// Re-reconcile on config-file change. Drives the watch loop in
    /// `cmd_up` after the initial run completes.
    watch: bool,
    /// Source path for the watch loop's `Config::load_from_path` polling.
    /// Always set when `watch` is true; ignored otherwise.
    config_path: &'a std::path::Path,
}

async fn cmd_up(config: &Config, up: UpOptions<'_>) -> Result<()> {
    config.require_hosts()?;
    config.require_services()?;
    let dry_run = up.dry_run || up.plan;

    do_up_once(config, &up, dry_run).await?;
    if !up.watch {
        return Ok(());
    }
    if dry_run {
        // The watch loop only makes sense when we're actually
        // mutating — otherwise it would re-print the same diff every
        // 2s. Reject rather than silently spin.
        anyhow::bail!("--watch and --plan/--dry-run are mutually exclusive");
    }

    eprintln!(
        "● watching {} for changes (Ctrl-C to exit)",
        up.config_path.display()
    );
    let mut last_config = config.clone();
    let mut last_error: Option<String> = None;
    let mut tick = tokio::time::interval(WATCH_TICK);
    tick.tick().await; // burn the immediate first fire
    let ctrlc = tokio::signal::ctrl_c();
    tokio::pin!(ctrlc);
    loop {
        tokio::select! {
            _ = &mut ctrlc => {
                eprintln!("\n✗ watch interrupted");
                break;
            }
            _ = tick.tick() => {
                let next = match Config::load_from_path(up.config_path) {
                    Ok(c) => {
                        // Surface the recovery once so the operator
                        // knows yoink is happy again.
                        if last_error.is_some() {
                            eprintln!("✓ config OK — resuming");
                            last_error = None;
                        }
                        c
                    }
                    Err(e) => {
                        // Print the parse error once per *unique*
                        // message — a half-saved edit shouldn't fill
                        // the terminal with the same error every 2s.
                        let msg = format!("✗ config reload failed: {e}");
                        if last_error.as_deref() != Some(msg.as_str()) {
                            eprintln!("{msg}");
                            last_error = Some(msg);
                        }
                        continue;
                    }
                };
                if next == last_config {
                    continue;
                }
                eprintln!("● config changed — reconciling");
                if let Err(e) = do_up_once(&next, &up, dry_run).await {
                    eprintln!("✗ reconcile failed: {e:#}");
                }
                last_config = next;
            }
        }
    }
    Ok(())
}

const WATCH_TICK: std::time::Duration = std::time::Duration::from_secs(2);

#[allow(clippy::too_many_lines)] // single linear up-once flow; splitting fragments the build → push → reconcile sequence
async fn do_up_once(config: &Config, up: &UpOptions<'_>, dry_run: bool) -> Result<()> {
    use yoink::deploy::lock::HostLock;
    let &UpOptions {
        services,
        tag_args,
        allow_dirty,
        format,
        no_registry,
        transport,
        build,
        rebuild_proxy: _,
        force,
        here,
        // `dry_run` arrives as a separate parameter (collapsed with
        // `plan` upstream); `plan`, `watch`, `config_path` are
        // handled by the caller. `rebuild_proxy` is consumed via
        // `up.rebuild_proxy` further down inside `prefetch_images`.
        dry_run: _,
        plan: _,
        watch: _,
        config_path: _,
    } = up;

    // Load bundle first so build_real_ops can reuse it for any
    // per-host ssh_key_secret resolution.
    let bundle = load_secrets_bundle(config).await?;
    // Wrap in Arc so the heartbeat tasks (one per host lock) can hold
    // their own clone for the duration of the deploy.
    let ops: std::sync::Arc<dyn DockerOps> =
        std::sync::Arc::new(build_real_ops(config, bundle.as_ref()).await?);
    // `--here`: resolve current git short SHA and inject as per-service
    // `name=tag` overrides so the rest of the pipeline treats it like
    // any other explicit tag — and `parse_tag_overrides`'s bare-tag-
    // without-service guard doesn't fire.
    let here_overrides: Vec<String> = if here {
        let cwd = std::env::current_dir().context("--here: read current directory")?;
        let sha = git::current_short_sha(&cwd)
            .context("--here: resolve git short SHA from current directory")?;
        let names: Vec<&str> = if services.is_empty() {
            config.service_names().collect()
        } else {
            services.iter().map(String::as_str).collect()
        };
        names.iter().map(|n| format!("{n}={sha}")).collect()
    } else {
        Vec::new()
    };
    let tag_args: Vec<String> = tag_args
        .iter()
        .chain(here_overrides.iter())
        .cloned()
        .collect();
    let (mut tag_overrides, git_fallback_failure) =
        parse_tag_overrides(&tag_args, services, allow_dirty, &config.services)?;

    let services_filter = services_filter(services);

    // A real `--build` run gives an untagged `build:` service a
    // content-digest tag further down, so that service does not need the
    // git fallback. A dry run returns before the build and does need it.
    check_git_fallback(
        config.selected_services(services_filter),
        &tag_overrides,
        git_fallback_failure.as_ref(),
        build && !dry_run,
        true,
    )?;

    if dry_run {
        return run_dry_run(
            ops.as_ref(),
            config,
            &tag_overrides,
            services_filter,
            bundle.as_ref(),
            force,
            format,
        )
        .await;
    }

    // Optional `--build` pre-flight: rebuild any selected service that
    // declares a `build:` block before deploying. Lets the indie
    // "drop yoink.yaml in repo and `yoink up --build --no-registry`"
    // loop work as a one-shot without remembering to run `yoink build`
    // separately. Push is intentionally not auto-engaged — kamal-style
    // flows still go through the explicit `yoink build --push` step.
    if build {
        let buildable: Vec<&yoink::config::ServiceConfig> = config
            .selected_services(services_filter)
            .filter(|s| s.build.is_some())
            .collect();
        if buildable.is_empty() {
            // Silent no-op was the worst UX — operator passes --build,
            // assumes building happened, deploys an unchanged image.
            // Loud-fail with the diagnosis.
            let selected: Vec<&str> = config
                .selected_services(services_filter)
                .map(|s| s.name.as_str())
                .collect();
            anyhow::bail!(
                "--build was set but no selected service has a `build:` block. \
                 Selected: [{}]. Add `build: {{ context: . }}` to a service, \
                 or drop --build for an image-only deploy.",
                selected.join(", ")
            );
        }
        for svc in buildable {
            if yoink::features::build::has_tag(svc, &tag_overrides) {
                let tag = yoink::features::build::resolve_service_tag(svc, &tag_overrides)?;
                yoink::features::build::build_service(config, svc, &tag, false, false)
                    .await
                    .with_context(|| format!("build {}", svc.name))?;
            } else {
                // No tag in config and no --tag override: derive the tag from
                // the built image's content digest so yoink can detect changes
                // automatically without a nonce or explicit tag management.
                let tag = yoink::features::build::build_and_capture_tag(config, svc, false)
                    .await
                    .with_context(|| format!("build {}", svc.name))?;
                tag_overrides.insert(svc.name.clone(), tag);
            }
        }
    }

    // Plain `yoink up` should work for every config shape — pure
    // registry, pure local-build, or mixed. Two independent shipping
    // paths cover every case:
    //
    //   1. `load_images_to_hosts` ships images from the operator's
    //      local docker daemon. Always run when at least one service
    //      has a `build:` block (those images live only locally).
    //      `--no-registry` widens the filter to ship every selected
    //      service (not just buildable ones) — useful for airgapped /
    //      offline deploys.
    //
    //   2. `prefetch_images` (below, after host locks) pulls registry-
    //      hosted images on each host. Skipped when `--no-registry` is
    //      set or when no service requires a pull (every service has a
    //      `build:` block, so there is nothing to pull). Always skips
    //      `build:` services internally — they're never in any
    //      registry by definition.
    let has_buildable = config.any_service_builds_locally();
    let needs_pull = config.any_service_requires_pull();
    if has_buildable || no_registry {
        yoink::features::build::load_images_to_hosts(
            ops.as_ref(),
            config,
            &tag_overrides,
            services_filter,
            transport,
            !no_registry,
            &|line| info_eprintln!("{line}"),
        )
        .await?;
    }

    // Per-host advisory locks. Sentinel container holds the lock; a
    // tokio heartbeat task touches it every few seconds. If yoink
    // dies, heartbeats stop, sentinel self-exits within ~30s, and
    // the next deploy reaps it as an orphan. See `deploy/lock.rs`.
    // Each lock starts its heartbeat as soon as it is acquired. The
    // first failure prints at once, while the other attempts finish
    // and get released. Each later failure prints as it arrives.
    let report_failure = yoink::deploy::lock::failure_reporter(|line| eprintln!("{line}"));
    let locks: Vec<HostLock> =
        yoink::deploy::lock::acquire_all(&ops, config.fleet(), report_failure)
        .await
        .map_err(|(host, e)| {
            anyhow::Error::new(e).context(format!(
                "could not acquire the deploy lock on {}: another `yoink up` may be in progress, or the lock step itself failed (cause below). \
                 If you're sure no operator is deploying, the sentinel will self-exit within ~30s; \
                 retry then. To force-clear: `docker rm -f yoink-deploy-lock` on the host.",
                host.address,
            ))
        })?;

    // The push of this run keeps the 503 page of each service in
    // maintenance. Read under the lock, so no `maintenance` races it.
    // A state that yoink cannot read stops the run here, before it
    // changes a container.
    match yoink::features::maintenance::up_check(ops.as_ref(), config).await {
        Ok(lines) => {
            for line in lines {
                eprintln!("{line}");
            }
        }
        Err(e) => {
            for lock in locks {
                lock.release(&*ops).await;
            }
            anyhow::bail!(e);
        }
    }

    // Audit log: two sinks per run. The operator sink writes locally
    // and records run-level facts that aren't host-specific
    // (`RunStarted`, `RunFinished`, plus operator-only failures that
    // never reach a host). The host sink writes via SSH and records
    // per-host events (lock acquire/release, container ops). Read-time
    // dedup on `event_id` keeps the merged view safe even if a future
    // change starts double-writing.
    let host_audit = std::sync::Arc::new(yoink::features::audit::HostAuditSink::new());
    for host in config.fleet() {
        let keyfile = ops.ssh_keyfile(&host);
        host_audit.register(host, keyfile).await;
    }
    let audit_sink: std::sync::Arc<dyn yoink::features::audit::AuditSink> = host_audit.clone();
    let operator_sink: std::sync::Arc<dyn yoink::features::audit::AuditSink> =
        std::sync::Arc::new(yoink::features::audit::OperatorAuditSink::new());
    run_locked_up(
        ops,
        LockedUp {
            config,
            tag_overrides: &tag_overrides,
            services_filter,
            bundle: bundle.as_ref(),
            prefetch: services_filter.is_none() && needs_pull && !no_registry,
            rebuild_proxy: up.rebuild_proxy,
            options: deploy::ReconcileOptions {
                force,
                no_registry,
                capture_hook_output: false,
            },
        },
        locks,
        audit_sink,
        operator_sink,
    )
    .await
}

/// The part of one `yoink up` run that holds the host locks.
struct LockedUp<'a> {
    config: &'a Config,
    tag_overrides: &'a std::collections::BTreeMap<String, String>,
    services_filter: Option<&'a [String]>,
    bundle: Option<&'a SecretsBundle>,
    /// Pull the registry images on every host before the reconcile.
    prefetch: bool,
    rebuild_proxy: bool,
    /// `--force` and `--no-registry`.
    options: deploy::ReconcileOptions,
}

/// Emit the run-start events, prefetch, reconcile, then release
/// `locks` and emit the run-end events. The run-end events go out on
/// every path, also when the prefetch fails.
#[allow(clippy::too_many_lines)] // single linear start → deploy → finish flow
async fn run_locked_up(
    ops: std::sync::Arc<dyn DockerOps>,
    run: LockedUp<'_>,
    locks: Vec<yoink::deploy::lock::HostLock>,
    audit_sink: std::sync::Arc<dyn yoink::features::audit::AuditSink>,
    operator_sink: std::sync::Arc<dyn yoink::features::audit::AuditSink>,
) -> Result<()> {
    let LockedUp {
        config,
        tag_overrides,
        services_filter,
        bundle,
        prefetch,
        rebuild_proxy,
        options,
    } = run;
    let run_ctx = yoink::features::audit::RunContext::new("up");
    let selected_service_names: Vec<String> = config
        .selected_services(services_filter)
        .map(|s| s.name.clone())
        .collect();
    // RunStarted is a fleet-wide fact — one operator-side line per
    // run, not per host. LockAcquired is per-host (the lock is on the
    // host's docker daemon) so it stays on each host's log.
    yoink::features::audit::emit_operator(
        &operator_sink,
        &run_ctx,
        "",
        yoink::features::audit::AuditEventKind::RunStarted {
            command: "up".into(),
            services: selected_service_names.clone(),
        },
    )
    .await;
    let webhook_http = yoink::features::webhooks::http_client();
    let operator_host = run_ctx
        .actor
        .split_once('@')
        .map_or(run_ctx.actor.as_str(), |(_, h)| h)
        .to_string();
    let started_ctx = yoink::features::webhooks::Context::run_started(
        &run_ctx,
        &operator_host,
        selected_service_names.clone(),
    );
    yoink::features::webhooks::dispatch_all(
        &config.webhooks,
        &started_ctx,
        bundle,
        &webhook_http,
        &operator_sink,
        &run_ctx,
    )
    .await;
    for host in config.fleet() {
        yoink::features::audit::emit(
            &audit_sink,
            &run_ctx,
            &host.address,
            yoink::features::audit::AuditEventKind::LockAcquired,
        )
        .await;
    }

    // Bridge the synchronous `on_event` closure to the async audit
    // sink: the closure pushes to an unbounded mpsc; a drain task
    // owns the sink and awaits each event in order.
    let (audit_tx, mut audit_rx) =
        tokio::sync::mpsc::unbounded_channel::<yoink::features::audit::AuditEvent>();
    let drain_sink = audit_sink.clone();
    let drain_operator_sink = operator_sink.clone();
    let drain_task = tokio::spawn(async move {
        while let Some(ev) = audit_rx.recv().await {
            // Hook events have no host and go to the operator log.
            yoink::features::audit::sink_for(&ev, &drain_sink, &drain_operator_sink)
                .record(ev)
                .await;
        }
    });
    // For audit events that need a `tag` field: prefer a CLI override
    // (`--tag service=xyz`), fall back to the service's `tag:` in
    // yoink.yaml. `tag_overrides` already shadows yaml tags during the
    // deploy itself; we mirror that resolution here.
    let mut tag_lookup: std::collections::BTreeMap<String, String> = config
        .services
        .iter()
        .filter_map(|s| s.tag.clone().map(|t| (s.name.clone(), t)))
        .collect();
    for (k, v) in tag_overrides {
        tag_lookup.insert(k.clone(), v.clone());
    }
    let run_ctx_for_closure = run_ctx.clone();
    let mut sink = move |service: Option<&str>, event: deploy::DeployEvent| {
        eprintln!("{}", output::format_deploy_event(service, &event));
        if let Some((host, kind)) =
            yoink::features::audit::map_deploy_event(service, &event, &|svc| {
                tag_lookup.get(svc).cloned().unwrap_or_default()
            })
        {
            let ev = yoink::features::audit::build_deploy_event(&run_ctx_for_closure, host, kind);
            let _ = audit_tx.send(ev);
        }
    };

    // Phase 0: prefetch all registry-hosted service images in parallel
    // when this is a "deploy everything" run. Single-service deploys
    // would gain nothing (one image to pull) so skip the wrapper.
    // Skipped entirely when `--no-registry` is set (the operator chose
    // local-only mode) or when no service requires a pull (every
    // service has a `build:` block — already shipped above).
    //
    // A prefetch failure skips the reconcile but still takes the
    // closing path below: locks released, LockReleased, RunFinished
    // and the `run_failed` webhook. It also gives the warning for a
    // proxy of yoink v0.22 or earlier, as a failed reconcile does.
    let prefetch_result = if prefetch {
        let prefetch_cb: std::sync::Arc<dyn Fn(deploy::DeployEvent) + Send + Sync> =
            std::sync::Arc::new(|e| {
                eprintln!("{}", output::format_deploy_event(None, &e));
            });
        deploy::prefetch_images(
            ops.clone(),
            config,
            tag_overrides,
            services_filter,
            bundle,
            true,
            rebuild_proxy,
            prefetch_cb,
        )
        .await
    } else {
        Ok(())
    };

    let (phase, reconcile_result) = match prefetch_result {
        Err(e) => {
            deploy::report_legacy_proxies(&*ops, config, Some(&e), &mut sink).await;
            ("prefetch images", Err(e))
        }
        Ok(()) => (
            "reconcile",
            deploy::reconcile_with_options(
                &*ops,
                config,
                tag_overrides,
                services_filter,
                bundle,
                options,
                &mut sink,
            )
            .await,
        ),
    };

    // Drop the synchronous closure (and its tx) so the drain task can
    // notice the channel is closed, drain pending events, and exit.
    drop(sink);
    // Wait for the drain to complete so all DeployEvent-derived audit
    // events are recorded before we emit the run-ending envelope.
    let _ = drain_task.await;

    // Always release the locks, even on reconcile failure — keeping
    // them around blocks the operator's next attempt until the
    // sentinel self-exits.
    for lock in locks {
        lock.release(&*ops).await;
    }

    // LockReleased is per-host (mirrors LockAcquired). RunFinished is
    // a fleet-wide fact and lands once, operator-side.
    let ok = reconcile_result.is_ok();
    let err_msg = reconcile_result
        .as_ref()
        .err()
        .map(std::string::ToString::to_string);
    for host in config.fleet() {
        yoink::features::audit::emit(
            &audit_sink,
            &run_ctx,
            &host.address,
            yoink::features::audit::AuditEventKind::LockReleased,
        )
        .await;
    }
    yoink::features::audit::emit_operator(
        &operator_sink,
        &run_ctx,
        "",
        yoink::features::audit::AuditEventKind::RunFinished {
            command: "up".into(),
            ok,
            error: err_msg.clone(),
        },
    )
    .await;
    let finished_ctx = yoink::features::webhooks::Context::run_finished(
        &run_ctx,
        &operator_host,
        selected_service_names.clone(),
        ok,
        err_msg.clone(),
    );
    yoink::features::webhooks::dispatch_all(
        &config.webhooks,
        &finished_ctx,
        bundle,
        &webhook_http,
        &operator_sink,
        &run_ctx,
    )
    .await;
    audit_sink.flush().await;
    operator_sink.flush().await;

    let reports = reconcile_result.context(phase)?;
    eprintln!("{}", output::format_deploy_summary(&reports));
    Ok(())
}

/// Convert the CLI's `--service` repeat into the `Option<&[String]>`
/// shape every downstream caller wants: empty list → no filter →
/// "every service"; non-empty → filter to those.
fn services_filter(services: &[String]) -> Option<&[String]> {
    if services.is_empty() {
        None
    } else {
        Some(services)
    }
}

/// Build the `service_name → tag` override map. Each `--tag` argument
/// is either `name=tag` (override that named service's tag) or a bare
/// `tag` (applies to every `--service`-selected service). A bare tag
/// without `--service` is rejected as ambiguous in multi-service mode.
///
/// Git SHA fallback: with `--service` and no `--tag` at all, each
/// selected service that has no `tag:` in the config gets the git short
/// SHA. This is the lowest-priority rule and never replaces a config
/// `tag:`. It needs a clean working tree and is off under
/// `--allow-dirty`. When the fallback was wanted but git gave no SHA,
/// the reason comes back next to the map (the map then has no entry for
/// those services) so [`check_git_fallback`] can explain it. `--here` is
/// the explicit form of the same thing.
fn parse_tag_overrides(
    tag_args: &[String],
    services_filter: &[String],
    allow_dirty: bool,
    config_services: &[yoink::config::ServiceConfig],
) -> Result<(
    std::collections::BTreeMap<String, String>,
    Option<GitFallbackFailure>,
)> {
    parse_tag_overrides_with(tag_args, services_filter, config_services, || {
        if allow_dirty {
            return Err(GitFallbackFailure::AllowDirty);
        }
        git::version(std::path::Path::new("."), false).map_err(|e| match e {
            git::GitError::Dirty => GitFallbackFailure::Dirty,
            other => GitFallbackFailure::Git(other.to_string().trim().to_string()),
        })
    })
}

/// Why the git SHA fallback of [`parse_tag_overrides`] gave no tag.
#[derive(Debug, Clone, PartialEq, Eq)]
enum GitFallbackFailure {
    /// `--allow-dirty` was passed, which turns the fallback off.
    AllowDirty,
    /// The working tree has uncommitted changes.
    Dirty,
    /// git gave no SHA: not a repository, no commits, or git is missing.
    Git(String),
}

/// Fail with an explanation when a selected service needed the git SHA
/// fallback and did not get it. Without this the user only sees the
/// generic "no tag" error later, with no word about the fallback.
///
/// `build_tags_untagged`: the caller gives an untagged `build:` service
/// a content-digest tag later (`up --build`), so such a service is fine.
/// `here_available`: the command has a `--here` flag to suggest.
fn check_git_fallback<'a>(
    selected: impl IntoIterator<Item = &'a yoink::config::ServiceConfig>,
    tag_overrides: &std::collections::BTreeMap<String, String>,
    failure: Option<&GitFallbackFailure>,
    build_tags_untagged: bool,
    here_available: bool,
) -> Result<()> {
    let Some(failure) = failure else {
        return Ok(());
    };
    let Some(svc) = selected.into_iter().find(|svc| {
        let tagged_by_build = build_tags_untagged && svc.build.is_some();
        !yoink::features::build::has_tag(svc, tag_overrides) && !tagged_by_build
    }) else {
        return Ok(());
    };
    let name = &svc.name;
    let intro = format!(
        "service {name:?} has no `tag:` in config and no `--tag` was given. \
         With `--service`, yoink falls back to the git commit SHA"
    );
    let here_hint = if here_available {
        ", or pass `--here` to use the SHA of the current commit \
         (`--here` does not look at uncommitted changes)"
    } else {
        ""
    };
    match failure {
        GitFallbackFailure::Dirty => anyhow::bail!(
            "{intro}, but only from a clean working tree, and this tree has \
             uncommitted changes. Pass `--tag {name}=<tag>`, commit or stash \
             your changes{here_hint}."
        ),
        GitFallbackFailure::AllowDirty => anyhow::bail!(
            "{intro}, but `--allow-dirty` turns that fallback off. \
             Pass `--tag {name}=<tag>`{here_hint}."
        ),
        // `--here` asks the same git for the same SHA, so it would fail too.
        GitFallbackFailure::Git(err) => anyhow::bail!(
            "{intro}, but git gave no SHA in this directory \
             (is it a git repository with a commit?): {err}. \
             Pass `--tag {name}=<tag>`."
        ),
    }
}

/// [`parse_tag_overrides`] with the git lookup injected, so tests don't
/// depend on the state of the working tree they run in.
fn parse_tag_overrides_with(
    tag_args: &[String],
    services_filter: &[String],
    config_services: &[yoink::config::ServiceConfig],
    git_version: impl FnOnce() -> Result<String, GitFallbackFailure>,
) -> Result<(
    std::collections::BTreeMap<String, String>,
    Option<GitFallbackFailure>,
)> {
    use std::collections::BTreeMap;
    let mut out = BTreeMap::new();
    let mut git_failure = None;
    let mut bare: Option<String> = None;
    for arg in tag_args {
        if let Some((name, tag)) = arg.split_once('=') {
            out.insert(name.to_string(), tag.to_string());
        } else if bare.is_some() {
            anyhow::bail!("multiple bare --tag values; use --tag <name>=<tag> per service");
        } else {
            bare = Some(arg.clone());
        }
    }
    if let Some(t) = bare {
        if services_filter.is_empty() {
            // No service filter: bare tag is treated as "current commit"
            // applied to every service in the config that uses git
            // versioning. We don't know which from here, so the user is
            // expected to pair `--tag` with `--service` for now.
            anyhow::bail!(
                "bare --tag without --service is ambiguous in multi-service mode; \
                 use --service <name> --tag <sha> per service or --tag <name>=<tag>"
            );
        }
        for service in services_filter {
            out.insert(service.clone(), t.clone());
        }
    } else if !out.is_empty() {
        // user provided per-service tags only; nothing else to do.
    } else if !services_filter.is_empty() {
        // fall back to git version for selected services. Helpful in CI
        // where you'd otherwise just `--tag $GIT_SHA`. Operator can
        // always opt out by passing tags explicitly. Only services
        // without a config `tag:` get it: an implicit fallback must not
        // shadow an explicit pin (`redis` with `tag: "7"` would otherwise
        // be pulled as `redis:<sha>`, and only from a clean tree).
        let unpinned: Vec<&String> = services_filter
            .iter()
            .filter(|service| {
                !config_services
                    .iter()
                    .any(|s| &s.name == *service && s.tag.is_some())
            })
            .collect();
        // Only ask git when some service needs the answer: the lookup
        // spawns `git status`, and `--watch` repeats it every pass.
        if !unpinned.is_empty() {
            match git_version() {
                Ok(version) => {
                    for service in unpinned {
                        out.insert(service.clone(), version.clone());
                    }
                }
                // Not an error yet: `up --build` can still tag an
                // untagged `build:` service. `check_git_fallback` decides.
                Err(why) => git_failure = Some(why),
            }
        }
    }
    Ok((out, git_failure))
}

struct BuildOptions<'a> {
    services: &'a [String],
    tag_args: &'a [String],
    allow_dirty: bool,
    no_cache: bool,
    push: bool,
}

/// `yoink build` — run `docker build` for every selected service that
/// declares a `build:` block. Tags the result on the operator's
/// local daemon as `<image>:<tag>`, ready for `yoink up --no-registry`.
async fn cmd_build(config: &Config, build: BuildOptions<'_>) -> Result<()> {
    let BuildOptions {
        services,
        tag_args,
        allow_dirty,
        no_cache,
        push,
    } = build;
    let (tag_overrides, git_fallback_failure) =
        parse_tag_overrides(tag_args, services, allow_dirty, &config.services)?;
    let services_filter = services_filter(services);
    let explicit_services = services_filter.is_some();

    let mut built_any = false;
    for svc in config.selected_services(services_filter) {
        if svc.build.is_none() {
            // Explicit `--service api` against a service without a
            // `build:` block is operator error — they expected a
            // build. Bare `yoink build` (no filter) just skips
            // registry-only services silently.
            if explicit_services {
                anyhow::bail!(
                    "service {:?} has no `build:` block — add one or build the image yourself",
                    svc.name
                );
            }
            continue;
        }
        // `yoink build` has no `--here` and no content-digest tag.
        check_git_fallback(
            [svc],
            &tag_overrides,
            git_fallback_failure.as_ref(),
            false,
            false,
        )?;
        let tag = yoink::features::build::resolve_service_tag(svc, &tag_overrides)?;
        yoink::features::build::build_service(config, svc, &tag, no_cache, push)
            .await
            .with_context(|| format!("build {}", svc.name))?;
        built_any = true;
    }
    if !built_any {
        anyhow::bail!(
            "no services with a `build:` block matched. \
             Add `build:` to a service or pass --service to one that has it."
        );
    }
    Ok(())
}

async fn cmd_status(config: &Config, json: bool) -> Result<()> {
    let ops = build_real_ops(config, None).await?;
    let report = StatusReport::collect(&ops, config)
        .await
        .context("collect status")?;
    if json {
        // serde_json::to_string_pretty over StatusReport (derives Serialize on
        // each level) — stable contract for CI parsing.
        let out = serde_json::to_string_pretty(&report).context("serialize status as json")?;
        println!("{out}");
    } else {
        println!("{}", output::format_status_table(&report));
    }
    report_unreachable_hosts(&report)
}

/// Print each host that did not answer to stderr, then fail so the
/// command exits non-zero. The reachable hosts are already printed.
fn report_unreachable_hosts(report: &StatusReport) -> Result<()> {
    for f in &report.failed {
        eprintln!("{f}");
    }
    if !report.failed.is_empty() {
        anyhow::bail!(
            "{} of {} host(s) did not answer",
            report.failed.len(),
            report.failed.len() + report.hosts.len()
        );
    }
    Ok(())
}

#[allow(clippy::too_many_lines)]
async fn cmd_rollback(
    config: &Config,
    service_filter: Option<&str>,
    host_filter: Option<&str>,
    to: Option<&str>,
    all_hosts: bool,
    dry_run: bool,
) -> Result<()> {
    use yoink::features::rollback::{self, Source, Target};

    // Validate --service filter if given.
    if let Some(name) = service_filter {
        anyhow::ensure!(
            config.service(name).is_some(),
            "service {name:?} is not declared in the loaded config"
        );
    }

    // Validate --host filter if given.
    if let Some(addr) = host_filter {
        anyhow::ensure!(
            config.host(addr).is_some(),
            "host {addr:?} is not declared in the loaded config"
        );
    }

    let ops = build_real_ops(config, None).await?;

    // On each host, the newest retained generation of each service
    // (or the newest one with the `--to` tag), see
    // `rollback::retained_generations`.
    let target = to.map_or(Target::Previous, Target::Tag);
    let plan = rollback::plan(
        &ops,
        config,
        &config.fleet_matching(host_filter),
        service_filter,
        target,
    )
    .await?;
    // `cmd_up` has no host filter: it deploys one tag to every host of
    // the service. Check all services before the first deploy.
    let rollouts = rollback::rollouts(config, &plan, host_filter, to.is_some(), all_hosts)?;
    for (host, svc_name) in &plan.skipped {
        if plan.services.contains_key(svc_name) {
            continue;
        }
        match to {
            None => info_eprintln!("[{host}] {svc_name}: no previous generation found, skipping"),
            Some(tag) => {
                info_eprintln!("[{host}] {svc_name}: no stopped generation with tag {tag}");
            }
        }
    }
    if rollouts.is_empty() {
        eprintln!("nothing to roll back");
        return Ok(());
    }

    if dry_run {
        eprintln!("dry-run -- would roll back:");
        for r in &rollouts {
            for (host, source) in &r.hosts {
                let svc = &r.service;
                let tag = &r.tag;
                match source {
                    Source::Container(_) if to.is_none() => println!("  [{host}] {svc} -> {tag}"),
                    Source::Container(_) => {
                        println!("  [{host}] {svc} -> {tag} ({})", source.describe());
                    }
                    _ => println!(
                        "  [{host}] {svc} -> {tag} (--all-hosts: {})",
                        source.describe()
                    ),
                }
            }
        }
        return Ok(());
    }

    for r in rollouts {
        for (host, source) in &r.hosts {
            if !matches!(source, Source::Container(_)) {
                info_eprintln!(
                    "[{host}] {}: {}, deploying {} (--all-hosts)",
                    r.service,
                    source.describe(),
                    r.tag
                );
            }
        }
        info_eprintln!(
            "rolling {} back to tag {} on {} host(s)",
            r.service,
            r.tag,
            r.hosts.len()
        );
        let svc_slice = std::slice::from_ref(&r.service);
        let tag_arg = format!("{}={}", r.service, r.tag);
        let tag_args = std::slice::from_ref(&tag_arg);
        cmd_up(
            config,
            UpOptions {
                services: svc_slice,
                tag_args,
                allow_dirty: true,
                dry_run: false,
                format: DryRunFormat::Text,
                no_registry: false,
                transport: yoink::transport::Transport::Auto,
                build: false,
                rebuild_proxy: false,
                force: false,
                here: false,
                plan: false,
                watch: false,
                config_path: std::path::Path::new(""),
            },
        )
        .await?;
    }

    Ok(())
}

async fn cmd_prune(config: &Config, dry_run: bool, keep: Option<u8>) -> Result<()> {
    use yoink::features::prune;
    let ops: std::sync::Arc<dyn DockerOps> =
        std::sync::Arc::new(build_real_ops(config, None).await?);
    let keep = prune::keep_generations(config, keep);
    let report = prune::run(&ops, config, dry_run, keep)
        .await
        .context("prune")?;
    for g in &report.kept {
        info_eprintln!("{}", g.line(dry_run));
    }
    let items = if dry_run {
        &report.planned
    } else {
        &report.removed
    };
    if items.is_empty() {
        eprintln!("nothing to prune");
        return Ok(());
    }
    let verb = if dry_run { "would remove" } else { "removed" };
    for item in items {
        let svc = item.service.as_deref().unwrap_or("?");
        let reason = item.reason.label();
        println!(
            "[{}] {verb} {} (service={svc}, {reason})",
            item.host, item.container
        );
    }
    Ok(())
}

async fn load_secrets_bundle(config: &Config) -> Result<Option<SecretsBundle>> {
    secrets::load_bundle(config)
        .await
        .context("load secrets bundle")
}

/// If any host has `address_secret:` set, eagerly load the secrets
/// bundle and populate `host.address` from it. Idempotent — calling
/// twice is safe. Skipped (no work, no bundle access) when no host
/// is sealed.
///
/// Best-effort: if the bundle fails to load (sealed file missing,
/// identity unavailable, decrypt error), the function logs a debug
/// trace and returns Ok with `host.address` left empty. Bootstrap
/// commands (`yoink secrets …`, `yoink hosts …`, `yoink init`) need
/// to run before the bundle exists; making the resolver hard-fail
/// here would block them. Deploy commands that actually consume
/// `host.address` surface a clear error when it's empty.
/// True when `name` is set in the env to anything operators
/// reasonably write for "on" (`1`, `true`, `yes`, `on`, case-
/// insensitive). Any other value (including unset) is false.
fn env_flag_truthy(name: &str) -> bool {
    std::env::var(name)
        .ok()
        .map(|v| v.trim().to_ascii_lowercase())
        .is_some_and(|v| matches!(v.as_str(), "1" | "true" | "yes" | "on"))
}

/// Best-effort: warn (or hard-fail under `--require-latest-config`)
/// when the config file has commits on its branch's upstream that
/// the operator hasn't pulled. Silent on non-git contexts, missing
/// upstream, detached HEAD, etc. Does not fetch — reflects the
/// operator's most recent `git fetch`.
fn check_config_freshness(path: &std::path::Path, require_latest: bool) -> Result<()> {
    let Some(lag) = yoink::base::git::commits_behind_upstream_for_path(path) else {
        return Ok(());
    };
    let plural = if lag.commits_behind == 1 { "" } else { "s" };
    if require_latest {
        anyhow::bail!(
            "{} is {} commit{plural} behind {} — pull before deploying \
             (or unset --require-latest-config / YOINK_REQUIRE_LATEST_CONFIG \
             to bypass)",
            path.display(),
            lag.commits_behind,
            lag.upstream,
        );
    }
    eprintln!(
        "\x1b[33mwarning:\x1b[0m {} is {} commit{plural} behind \
         {} — pull before deploying to avoid shipping a stale config",
        path.display(),
        lag.commits_behind,
        lag.upstream,
    );
    Ok(())
}

/// What a command needs from the `address_secret:` hosts at startup.
enum HostAddresses {
    /// The command contacts no host. Do not decrypt for it.
    NotNeeded,
    /// The command contacts hosts. A keychain refusal stops it here,
    /// with that reason, instead of later on an empty address.
    Required,
    /// The command exists to show what is wrong. It runs on without
    /// the addresses.
    BestEffort,
    /// Shell completion: best effort, and a TAB press must never open
    /// a keychain dialog.
    Quiet,
}

/// The match has no wildcard arm on purpose. A new top-level command
/// does not compile until someone decides whether it contacts a host.
///
/// The check stops at the top level: `Secrets { .. }` covers every
/// `yoink secrets` subcommand. None of them contacts a host today. One
/// that does must get its own arm here.
fn host_addresses(command: &Command) -> HostAddresses {
    match command {
        Command::Init { .. }
        | Command::Completions { .. }
        | Command::ProxyRender
        | Command::ProxyDockerfile
        | Command::Secrets { .. }
        // A local build contacts no host. `add` reloads the config and
        // resolves again before it deploys.
        | Command::Build { .. }
        | Command::Add { .. }
        | Command::Validate { check_hosts: false }
        | Command::Complete {
            what: CompleteKind::Services | CompleteKind::Configs,
        }
        | Command::Hosts {
            action: HostsAction::Add { .. } | HostsAction::Remove { .. },
        } => HostAddresses::NotNeeded,

        Command::Complete {
            what: CompleteKind::Hosts,
        } => HostAddresses::Quiet,

        Command::Doctor { .. }
        | Command::Hosts {
            action: HostsAction::List,
        } => HostAddresses::BestEffort,

        Command::Validate { check_hosts: true }
        | Command::Preflight { .. }
        | Command::Up { .. }
        | Command::Status { .. }
        | Command::Rollback { .. }
        | Command::Prune { .. }
        | Command::Down { .. }
        | Command::Maintenance { .. }
        | Command::Exec { .. }
        | Command::Logs { .. }
        | Command::Version { .. }
        | Command::Shell { .. }
        | Command::Pf { .. }
        | Command::Vscode { .. }
        | Command::Debug { .. }
        | Command::Tui { .. }
        | Command::Restart { .. }
        | Command::Kill { .. }
        | Command::Pull { .. }
        | Command::History { .. }
        | Command::Audit { .. }
        | Command::Top { .. }
        | Command::Networks { .. }
        | Command::Volumes { .. }
        | Command::Dump { .. }
        | Command::Lock { .. }
        | Command::Diff { .. } => HostAddresses::Required,
    }
}

async fn resolve_sealed_host_addresses(config: &mut Config, lenient: bool) -> Result<()> {
    use yoink::secrets::SecretsError;
    if !config.any_host_address_sealed() {
        return Ok(());
    }
    let bundle = match secrets::load_bundle(config).await {
        Ok(b) => b,
        // The keychain said no, or could not answer and no key file
        // exists. Stop here with that reason: carrying on would fail
        // later with an unrelated connect error on an empty address.
        Err(SecretsError::NoAgeIdentity(e)) if e.is_keychain() && !lenient => {
            return Err(e.into());
        }
        Err(e) => {
            tracing::debug!(
                error = %e,
                "skipping address_secret resolution: secrets bundle unavailable",
            );
            return Ok(());
        }
    };
    if let Err(e) = config.resolve_host_addresses(bundle.as_ref()) {
        tracing::debug!(error = %e, "skipping address_secret resolution");
    }
    Ok(())
}

/// Build a `RealDockerOps` aware of any `hosts[].ssh_key_secret`
/// entries — decrypts them into 0600 tempfiles held inside the ops
/// object and threads the paths into bollard + `ssh_probe`.
///
/// `bundle` is the caller's pre-loaded secrets bundle (e.g. `cmd_up`
/// already loads it for service-level secrets). Pass `None` when the
/// caller doesn't otherwise need the bundle — it'll be loaded on
/// demand only if a host actually declares `ssh_key_secret:`.
async fn build_real_ops(config: &Config, bundle: Option<&SecretsBundle>) -> Result<RealDockerOps> {
    // Fast path: no host needs a managed key. Skip bundle access
    // entirely so commands that don't otherwise touch secrets pay
    // nothing.
    if config.host_ssh_keys().next().is_none() {
        return Ok(RealDockerOps::new());
    }
    let owned_bundle;
    let bundle = if let Some(b) = bundle {
        Some(b)
    } else {
        owned_bundle = load_secrets_bundle(config).await?;
        owned_bundle.as_ref()
    };
    let km = yoink::ssh::keys::prepare(config, bundle).context("prepare per-host ssh keys")?;
    Ok(RealDockerOps::with_key_manager(km.map(std::sync::Arc::new)))
}

/// Resolve `(service, optional host)` to exactly one running container
/// via the `yoink.service=<name>` label. Errors with the candidate set
/// when the user doesn't pin a host on a multi-replica service, so an
/// `exec` or `logs` command can't accidentally hit the wrong replica.
/// Every running replica of `service` (optionally filtered to a host).
/// Used by both the strict `resolve_running_container` (errors on >1)
/// and the replica-aware shell/logs paths (auto-pick / multiplex).
/// Per-host listings run in parallel — for a fleet of N hosts this is
/// one round-trip instead of N. Same fan-out shape used elsewhere in
/// the CLI (deploy, prune, prefetch).
async fn list_running_replicas(
    ops: &dyn DockerOps,
    config: &Config,
    service: &str,
    host_filter: Option<&str>,
) -> Result<Vec<(yoink::base::host::Host, yoink::docker_ops::ContainerInfo)>> {
    let label = format!("yoink.service={service}");
    let futs = config.fleet_matching(host_filter).into_iter().map(|host| {
        let label = &label;
        async move {
            let containers = ops
                .list_containers_by_label(&host, label)
                .await
                .with_context(|| format!("list containers on {}", host.address))?;
            anyhow::Ok((host, containers))
        }
    });
    let per_host = futures_util::future::try_join_all(futs).await?;
    let mut candidates = Vec::new();
    for (host, containers) in per_host {
        for c in containers {
            if c.is_running() {
                candidates.push((host.clone(), c));
            }
        }
    }
    Ok(candidates)
}

/// Strict resolver — errors on zero or many candidates. Used by gestures
/// that target *one* container (`exec`, `restart`, `version`, `logs`
/// without multiplexing).
async fn resolve_running_container(
    ops: &dyn DockerOps,
    config: &Config,
    service: &str,
    host_filter: Option<&str>,
) -> Result<(yoink::base::host::Host, String)> {
    let candidates = list_running_replicas(ops, config, service, host_filter).await?;
    match candidates.len() {
        0 => Err(no_replicas_err(service, host_filter)),
        1 => {
            let (h, c) = candidates.into_iter().next().expect("len == 1");
            Ok((h, c.name))
        }
        _ => {
            let listing = candidates
                .iter()
                .map(|(h, c)| format!("  {} → {}", h.address, c.name))
                .collect::<Vec<_>>()
                .join("\n");
            anyhow::bail!(
                "service {service:?} has multiple replicas; pin one with --host:\n{listing}"
            )
        }
    }
}

/// Standard "no running replicas" error, shared by every gesture
/// that targets a service by name (`shell`, `logs`, `exec`, …).
fn no_replicas_err(service: &str, host_filter: Option<&str>) -> anyhow::Error {
    anyhow::anyhow!(
        "no running container with yoink.service={service}{}",
        host_filter
            .map(|h| format!(" on host {h}"))
            .unwrap_or_default()
    )
}

/// Replica-aware picker: prefer the first explicitly healthy replica;
/// fall back to the first running. The fall-back covers services with
/// no `healthcheck_path:` (where `health_hint()` is always `None`) so
/// `yoink shell <svc>` still works on them.
fn pick_healthy_replica(
    candidates: Vec<(yoink::base::host::Host, yoink::docker_ops::ContainerInfo)>,
) -> Option<(yoink::base::host::Host, yoink::docker_ops::ContainerInfo)> {
    if let Some(idx) = candidates
        .iter()
        .position(|(_, c)| c.health_hint() == Some(yoink::docker_ops::HealthStatus::Healthy))
    {
        return candidates.into_iter().nth(idx);
    }
    candidates.into_iter().next()
}

async fn cmd_exec(
    config: &Config,
    service: &str,
    host_filter: Option<&str>,
    cmd: Vec<String>,
) -> Result<()> {
    let ops = build_real_ops(config, None).await?;
    let (host, container) = resolve_running_container(&ops, config, service, host_filter).await?;
    let result = ops
        .exec_oneshot(&host, &container, cmd)
        .await
        .with_context(|| format!("exec in {}@{container}", host.address))?;
    if !result.stdout.is_empty() {
        print!("{}", result.stdout);
    }
    if !result.stderr.is_empty() {
        eprint!("{}", result.stderr);
    }
    match result.exit_code {
        Some(0) => Ok(()),
        Some(code) => anyhow::bail!("command exited with code {code}"),
        None => anyhow::bail!("Docker reported no exit code for the command"),
    }
}

async fn cmd_logs(
    config: &Config,
    service: &str,
    host_filter: Option<&str>,
    follow: bool,
    tail: u32,
) -> Result<()> {
    let ops: std::sync::Arc<dyn DockerOps> =
        std::sync::Arc::new(build_real_ops(config, None).await?);
    let candidates = list_running_replicas(ops.as_ref(), config, service, host_filter).await?;
    if candidates.is_empty() {
        return Err(no_replicas_err(service, host_filter));
    }
    if follow {
        cmd_logs_follow(ops, candidates, tail).await
    } else {
        cmd_logs_tail(&*ops, candidates, tail).await
    }
}

/// `[host/container] ` prefix, or empty when there's only one replica
/// (preserved so shell pipelines piping `yoink logs` into `grep` keep
/// working unchanged for the single-replica case).
fn replica_prefix(
    host: &yoink::base::host::Host,
    info: &yoink::docker_ops::ContainerInfo,
    multi: bool,
) -> String {
    if multi {
        format!("[{}/{}] ", host.address, info.name)
    } else {
        String::new()
    }
}

/// Multiplexed `--follow` path: one stream task per replica fanned
/// into a shared mpsc. `drop(tx)` after the spawn loop closes the
/// channel once every per-replica task exits.
async fn cmd_logs_follow(
    ops: std::sync::Arc<dyn DockerOps>,
    candidates: Vec<(yoink::base::host::Host, yoink::docker_ops::ContainerInfo)>,
    tail: u32,
) -> Result<()> {
    let multi = candidates.len() > 1;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    for (host, info) in candidates {
        let ops = ops.clone();
        let tx = tx.clone();
        let prefix = replica_prefix(&host, &info, multi);
        tokio::spawn(async move {
            let mut stream = match ops.open_log_stream(&host, &info.name, tail).await {
                Ok(rx) => rx,
                Err(e) => {
                    let _ = tx.send(format!("{prefix}log stream failed: {e}"));
                    return;
                }
            };
            while let Some(line) = stream.recv().await {
                let formatted = if prefix.is_empty() {
                    line.message
                } else {
                    format!("{prefix}{}", line.message)
                };
                if tx.send(formatted).is_err() {
                    return;
                }
            }
        });
    }
    drop(tx);
    let ctrlc = tokio::signal::ctrl_c();
    tokio::pin!(ctrlc);
    loop {
        tokio::select! {
            line = rx.recv() => match line {
                Some(s) => println!("{s}"),
                None => break,
            },
            _ = &mut ctrlc => break,
        }
    }
    Ok(())
}

/// One-shot tail path: fetch each replica's recent log buffer and
/// print, prefixing per-line when there's >1 replica. `fetch_recent_logs`
/// returns lines with trailing newlines preserved, so prefixes are
/// inserted before each `\n`-delimited segment.
async fn cmd_logs_tail(
    ops: &dyn DockerOps,
    candidates: Vec<(yoink::base::host::Host, yoink::docker_ops::ContainerInfo)>,
    tail: u32,
) -> Result<()> {
    let multi = candidates.len() > 1;
    for (host, info) in candidates {
        let lines = ops
            .fetch_recent_logs(&host, &info.name, tail)
            .await
            .with_context(|| format!("fetch logs {}@{}", host.address, info.name))?;
        let prefix = replica_prefix(&host, &info, multi);
        for l in lines {
            if prefix.is_empty() {
                print!("{l}");
            } else {
                for raw in l.split_inclusive('\n') {
                    print!("{prefix}{raw}");
                }
            }
        }
    }
    Ok(())
}

async fn cmd_version(config: &Config, service: &str) -> Result<()> {
    let ops = build_real_ops(config, None).await?;
    let report = StatusReport::collect_for_service(&ops, config, service)
        .await
        .context("collect status")?;
    let mut printed = false;
    for host in &report.hosts {
        for c in &host.containers {
            if !c.is_running() {
                continue;
            }
            let version = c.yoink_version.as_deref().unwrap_or("?");
            println!("{}: {} → {} ({})", host.host, c.name, version, c.state);
            printed = true;
        }
    }
    if !printed {
        anyhow::bail!("no running container for service {service:?}");
    }
    Ok(())
}

/// Which flavor of PTY session `cmd_pty` opens — same byte-pump
/// otherwise, the `Debug` arm just exec's an alpine sidecar in the
/// target's pid+net namespaces (and gets force-removed on exit).
enum PtyMode {
    Exec,
    Debug { image: String },
}

/// `yoink pf` — bind a laptop port to a container port. Foreground;
/// holds the tunnel until SIGINT. Picks the published-port fast path
/// when available (`auto` mode), or spawns a socat sidecar for
/// services that don't expose host ports — the secure-by-default
/// shape (api/web behind Caddy in production).
#[allow(clippy::fn_params_excessive_bools)] // operator-facing flags, explicit at the CLI; bundling into a struct hides them.
#[allow(clippy::too_many_arguments, clippy::too_many_lines)] // mirrors the CLI surface 1:1; struct would force a noop builder.
async fn cmd_pf(
    config: &Config,
    service_name: &str,
    port_arg: Option<&str>,
    host_filter: Option<&str>,
    replica: usize,
    open_browser: bool,
    scheme_override: yoink::features::pf::SchemeOverride,
    json: bool,
    mode: yoink::features::pf::Mode,
) -> Result<()> {
    use yoink::features::pf;
    use yoink::ssh::tunnel::SshTunnel;

    let service = pf::resolve_service(config, service_name)?;

    // Resolve `(LOCAL, CONTAINER)`. The container port comes from
    // either an explicit arg, the unique publish (when there is
    // exactly one), or service.run.port (the healthcheck port,
    // which is the right default for non-published services).
    let ports = match port_arg {
        Some(arg) => parse_pf_port_arg(arg)?,
        None => {
            if let Some(ep) = pf::sole_publish(service) {
                PfPorts {
                    local: Some(ep.host_port),
                    written_local: None,
                    container: ep.container_port,
                }
            } else if let Some(p) = service.run.port {
                PfPorts {
                    local: None,
                    written_local: None,
                    container: p,
                }
            } else {
                anyhow::bail!(
                    "service {service_name:?} has no `publish:` and no `run.port:` — \
                     specify the container port explicitly, e.g. `yoink pf {service_name} 8080`"
                );
            }
        }
    };
    let (local_port_request, container_port) = (ports.local, ports.container);

    // Pick the host: respect --host if given; otherwise the first
    // host the service applies to. Reject if zero applicable hosts.
    let applicable: Vec<_> = config
        .fleet_for(service)
        .into_iter()
        .filter(|h| host_filter.is_none_or(|f| f == h.address))
        .collect();
    let host = match applicable.as_slice() {
        [] => anyhow::bail!(
            "service {service_name:?} has no applicable host{}",
            host_filter.map_or(String::new(), |f| format!(" matching --host={f}")),
        ),
        [single] => single.clone(),
        many if host_filter.is_some() => many[0].clone(),
        many => anyhow::bail!(
            "service {service_name:?} runs on {} hosts; pin one with --host:\n{}",
            many.len(),
            many.iter()
                .map(|h| format!("  {}", h.address))
                .collect::<Vec<_>>()
                .join("\n"),
        ),
    };

    if u32::try_from(replica).map_or(true, |r| r >= service.run.replicas) {
        anyhow::bail!(
            "service {service_name:?} has {} replica(s); --replica {replica} is out of range",
            service.run.replicas,
        );
    }

    let ops: std::sync::Arc<dyn yoink::docker_ops::DockerOps> =
        std::sync::Arc::new(build_real_ops(config, None).await?);
    let keyfile = ops.ssh_keyfile(&host);
    yoink::ssh::probe::probe(&host, keyfile.as_deref().and_then(|p| p.to_str()))
        .await
        .map_err(|e| anyhow::anyhow!("ssh probe to {}: {e}", host.address))?;

    // Resolve the path: published host endpoint OR sidecar handle.
    // `sidecar` is bound here so its Drop fires after SIGINT.
    let networks = config.networks_for(service);
    // A LOCAL that the operator wrote also picks the host port when
    // the container port has more than one, see `pf::resolve_endpoint`.
    let resolved = pf::resolve_target(
        ops.clone(),
        &host,
        service,
        &networks,
        container_port,
        ports.written_local,
        mode,
    )
    .await?;
    let (remote_dial_host, remote_port, mode_label, sidecar) = match resolved {
        pf::ResolvedTarget::Published(ep) => (ep.host_ip, ep.host_port, "published", None),
        pf::ResolvedTarget::Sidecar(handle) => {
            let port = handle.host_port();
            (
                pf::SIDECAR_DIAL_HOST.to_string(),
                port,
                "sidecar",
                Some(handle),
            )
        }
    };

    let tunnel = SshTunnel::open_with_local_port(
        &host,
        &remote_dial_host,
        remote_port,
        local_port_request,
        pf::TUNNEL_READY_TIMEOUT,
        keyfile.as_deref(),
    )
    .await
    .with_context(|| {
        format!(
            "open ssh tunnel to {}:{remote_dial_host}:{remote_port}",
            host.address
        )
    })?;

    let local_port = tunnel.local_port();
    let url = pf::forward_url(local_port, container_port, scheme_override);

    if json {
        let line = serde_json::json!({
            "service": service_name,
            "host": host.address,
            "mode": mode_label,
            "remote_ip": remote_dial_host,
            "remote_port": remote_port,
            "container_port": container_port,
            "local_port": local_port,
            "url": url,
        });
        println!("{line}");
    } else {
        eprintln!(
            "→ {} ({} via {mode_label}) ⇆ {url}\n  Ctrl-C to close",
            service_name, host.address
        );
    }

    if open_browser && let Err(e) = pf::open_in_browser(&url) {
        eprintln!("✗ failed to open browser: {e}\n  paste into one yourself: {url}");
    }

    // Hold open until SIGINT. Order matters: close the sidecar
    // FIRST (the bollard SSH connection is still live and warm),
    // THEN drop the SshTunnel (synchronously kills the ssh -L
    // child). Reverse order saw bollard return SendRequest errors
    // on the docker remove call, presumably because something in
    // the tunnel teardown was poking the same SSH stack bollard
    // uses.
    tokio::signal::ctrl_c()
        .await
        .context("install SIGINT handler")?;
    if let Some(sc) = sidecar {
        sc.close().await;
    }
    drop(tunnel);
    if !json {
        eprintln!("\n✓ tunnel closed");
    }
    Ok(())
}

fn parse_humantime(s: &str) -> Result<Duration, String> {
    humantime::parse_duration(s).map_err(|e| format!("invalid duration {s:?}: {e}"))
}

/// The ports of a `yoink pf` invocation.
#[derive(Debug, PartialEq, Eq)]
struct PfPorts {
    /// The local port of the tunnel. `None` or `Some(0)`: the OS picks.
    local: Option<u16>,
    /// LOCAL as the operator wrote it in `LOCAL:CONTAINER`. Only this
    /// picks one of several host ports (`pf::resolve_endpoint`): for a
    /// bare `CONTAINER`, the local port is a copy of the container
    /// port and must not override the default pick.
    written_local: Option<u16>,
    container: u16,
}

/// Parse `LOCAL:CONTAINER` or just `CONTAINER`. Empty / non-numeric
/// segments reject with a stable message for shell-completion friendliness.
fn parse_pf_port_arg(arg: &str) -> Result<PfPorts> {
    let (local, container) = match arg.split_once(':') {
        Some((l, c)) => (Some(l), c),
        None => (None, arg),
    };
    let container: u16 = container
        .parse()
        .with_context(|| format!("container port {container:?} not in 0..=65535"))?;
    let local = local
        .map(|s| {
            s.parse::<u16>()
                .with_context(|| format!("local port {s:?} not in 0..=65535"))
        })
        .transpose()?;
    Ok(PfPorts {
        local: local.or(Some(container)),
        written_local: local,
        container,
    })
}

async fn cmd_pty(
    config: &Config,
    service: &str,
    host_filter: Option<&str>,
    mode: PtyMode,
) -> Result<()> {
    use crossterm::terminal::{disable_raw_mode, enable_raw_mode, size};

    let ops: std::sync::Arc<dyn DockerOps> =
        std::sync::Arc::new(build_real_ops(config, None).await?);
    // For shell, we don't need a single-replica guarantee — pick a
    // healthy replica (or the first running one) and tell the operator
    // which one we landed on.
    let candidates = list_running_replicas(ops.as_ref(), config, service, host_filter).await?;
    if candidates.is_empty() {
        return Err(no_replicas_err(service, host_filter));
    }
    let multi = candidates.len() > 1;
    let (host, info) = pick_healthy_replica(candidates).expect("non-empty checked above");
    let container = info.name.clone();
    if multi {
        eprintln!(
            "→ {}/{} ({})",
            host.address,
            container,
            info.health_hint()
                .map_or("running", yoink::docker_ops::HealthStatus::as_str),
        );
    }

    let (cols, rows) = size().context("query terminal size")?;

    enable_raw_mode().context("enable raw mode")?;
    let result = pty_session(ops.clone(), &host, &container, &mode, rows, cols).await;
    let _ = disable_raw_mode();
    // Newline so the operator's next shell prompt isn't glued to the
    // last line of in-container output.
    let mut stdout = io::stdout();
    let _ = stdout.write_all(b"\r\n");
    let _ = stdout.flush();
    result
}

async fn pty_session(
    ops: std::sync::Arc<dyn DockerOps>,
    host: &Host,
    container: &str,
    mode: &PtyMode,
    rows: u16,
    cols: u16,
) -> Result<()> {
    use futures_util::StreamExt;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use yoink::docker_ops::ExecKind;

    let session = match mode {
        PtyMode::Exec => {
            let cmd = vec![
                "/bin/sh".into(),
                "-c".into(),
                "if command -v bash >/dev/null 2>&1; then exec bash; else exec /bin/sh; fi".into(),
            ];
            ops.exec_interactive(host, container, cmd, rows, cols)
                .await
                .with_context(|| format!("exec interactive {}@{container}", host.address))?
        }
        PtyMode::Debug { image } => ops
            .start_debug_sidecar(host, container, image, rows, cols)
            .await
            .with_context(|| format!("start debug sidecar on {}", host.address))?,
    };

    let session_id = session.id.clone();
    let session_kind = session.kind;
    let yoink::docker_ops::ExecSession {
        mut stdin,
        mut output,
        ..
    } = session;

    // Pump exec output → terminal stdout. Runs in a background task so
    // the main task can pump stdin → exec.stdin concurrently. Returns
    // when the docker stream EOFs (container shell exited).
    let output_task = tokio::spawn(async move {
        let mut stdout = tokio::io::stdout();
        while let Some(item) = output.next().await {
            match item {
                Ok(bytes) if bytes.is_empty() => {}
                Ok(bytes) => {
                    if stdout.write_all(&bytes).await.is_err() {
                        return;
                    }
                    let _ = stdout.flush().await;
                }
                Err(e) => {
                    tracing::warn!(error = %e, "exec output stream error");
                    return;
                }
            }
        }
    });

    // Pump terminal stdin → exec.stdin. We treat stdin as raw bytes
    // (the terminal is in raw mode already, so each keypress is the
    // exact byte sequence the in-container shell expects).
    let stdin_task = tokio::spawn(async move {
        let mut stdin_in = tokio::io::stdin();
        let mut buf = [0u8; 1024];
        loop {
            match stdin_in.read(&mut buf).await {
                Ok(0) | Err(_) => return,
                Ok(n) => {
                    if stdin.write_all(&buf[..n]).await.is_err() {
                        return;
                    }
                    let _ = stdin.flush().await;
                }
            }
        }
    });

    // SIGWINCH → resize_exec / resize_container_tty. macOS + Linux
    // both have it; the docker daemon needs the new size so apps
    // like `top` and `vim` re-flow.
    let resize_ops = ops.clone();
    let resize_host = host.clone();
    let resize_id = session_id.clone();
    let resize_task = tokio::spawn(async move {
        use tokio::signal::unix::{SignalKind, signal};
        let Ok(mut sig) = signal(SignalKind::window_change()) else {
            return;
        };
        while sig.recv().await.is_some() {
            let Ok((cols, rows)) = crossterm::terminal::size() else {
                continue;
            };
            let res = match session_kind {
                ExecKind::Exec => {
                    resize_ops
                        .resize_exec(&resize_host, &resize_id, rows, cols)
                        .await
                }
                ExecKind::Sidecar => {
                    resize_ops
                        .resize_container_tty(&resize_host, &resize_id, rows, cols)
                        .await
                }
            };
            if let Err(e) = res {
                tracing::warn!(error = %e, "resize failed");
            }
        }
    });

    // The output task ending means the container shell exited (Ctrl-D
    // / `exit`). The stdin task only ends when our process's stdin is
    // closed, which won't happen normally — abort it on output EOF.
    let _ = output_task.await;
    stdin_task.abort();
    resize_task.abort();

    // Sidecar cleanup — `auto_remove` should handle it but belt + braces.
    if matches!(session_kind, ExecKind::Sidecar)
        && let Err(e) = ops.force_remove_container(host, &session_id).await
    {
        tracing::debug!(error = %e, "sidecar cleanup (probably already auto-removed)");
    }

    Ok(())
}

#[allow(clippy::needless_pass_by_value)]
async fn cmd_tui(config: &Config, config_path: PathBuf, mode: Mode, mouse: bool) -> Result<()> {
    let config = config.clone();
    let ops: std::sync::Arc<dyn yoink::docker_ops::DockerOps> =
        std::sync::Arc::new(build_real_ops(&config, None).await?);
    tui::run(&config, config_path, ops, mode, mouse)
        .await
        .context("run TUI")
}

/// Output format for `yoink up --dry-run`. Mirrors `diff::Format` but
/// is `clap::ValueEnum`-derivable so the CLI surface stays at the
/// binary boundary.
#[derive(Debug, Clone, Copy, Default, clap::ValueEnum)]
enum DryRunFormat {
    #[default]
    Text,
    Markdown,
    Json,
}

/// Output format for read-only listings (`history`, `top`, …). `text`
/// is the default human-readable table; `json` is a stable schema for
/// pipelines.
#[derive(Debug, Clone, Copy, Default, clap::ValueEnum)]
enum TableFormat {
    #[default]
    Text,
    Json,
}

/// CLI shape for `--transport`; mirrors `yoink::transport::Transport` so
/// the value-enum stays bound to the binary surface.
#[derive(Debug, Clone, Copy, Default, clap::ValueEnum)]
enum TransportMode {
    #[default]
    Auto,
    Unregistry,
    Tarball,
}

impl From<TransportMode> for yoink::transport::Transport {
    fn from(m: TransportMode) -> Self {
        match m {
            TransportMode::Auto => Self::Auto,
            TransportMode::Unregistry => Self::Unregistry,
            TransportMode::Tarball => Self::Tarball,
        }
    }
}

impl From<DryRunFormat> for yoink::features::diff::Format {
    fn from(f: DryRunFormat) -> Self {
        match f {
            DryRunFormat::Text => Self::Text,
            DryRunFormat::Markdown => Self::Markdown,
            DryRunFormat::Json => Self::Json,
        }
    }
}

async fn run_dry_run(
    ops: &dyn DockerOps,
    config: &Config,
    tag_overrides: &std::collections::BTreeMap<String, String>,
    services_filter: Option<&[String]>,
    secrets: Option<&yoink::base::bundle::SecretsBundle>,
    force: bool,
    format: DryRunFormat,
) -> Result<()> {
    let report =
        yoink::features::diff::compute(ops, config, tag_overrides, services_filter, secrets, force)
            .await
            .context("compute dry-run diff")?;
    print!("{}", report.render(format.into()));
    Ok(())
}

async fn cmd_restart(config: &Config, service: &str, host_filter: Option<&str>) -> Result<()> {
    let ops = build_real_ops(config, None).await?;
    let (host, container) = resolve_running_container(&ops, config, service, host_filter).await?;
    let drain = std::time::Duration::from_secs(10);
    info_eprintln!("stopping {}@{container} (drain {drain:?})…", host.address);
    ops.stop_container(&host, &container, drain)
        .await
        .with_context(|| format!("stop {}@{container}", host.address))?;
    info_eprintln!("starting {}@{container}…", host.address);
    ops.start_container(&host, &container)
        .await
        .with_context(|| format!("start {}@{container}", host.address))?;
    info_eprintln!("ok");
    Ok(())
}

async fn cmd_kill(
    config: &Config,
    service: &str,
    host_filter: Option<&str>,
    yes: bool,
) -> Result<()> {
    let ops = build_real_ops(config, None).await?;
    let (host, container) = resolve_running_container(&ops, config, service, host_filter).await?;
    if !yes {
        confirm_destructive(&format!(
            "about to SIGKILL {}/{container} — the in-process drain is skipped.",
            host.address
        ))?;
    }
    ops.kill_container(&host, &container)
        .await
        .with_context(|| format!("kill {}@{container}", host.address))?;
    info_eprintln!("killed {}/{container}", host.address);
    Ok(())
}

async fn cmd_pull(
    config: &Config,
    service: &str,
    tag_override: Option<&str>,
    host_filter: Option<&str>,
) -> Result<()> {
    let svc_cfg = config
        .service(service)
        .with_context(|| format!("service {service:?} not in config"))?;
    let hosts = config.require_fleet_matching(host_filter)?;
    let tag = tag_override
        .map(str::to_string)
        .or_else(|| svc_cfg.tag.clone())
        .unwrap_or_else(|| {
            // Bare `git` version — same fallback `up` uses when no tag is given.
            git::version(std::path::Path::new("."), true).unwrap_or_else(|_| "latest".into())
        });
    let bundle = load_secrets_bundle(config).await?;
    let credentials = deploy::registry_credentials(config, bundle.as_ref(), &svc_cfg.image);
    let ops = build_real_ops(config, bundle.as_ref()).await?;
    // Fan out across hosts so a slow daemon doesn't block the others.
    let pulls = hosts.into_iter().map(|host| {
        let image = svc_cfg.image.clone();
        let tag = tag.clone();
        let credentials = credentials.clone();
        let ops = &ops;
        async move {
            info_eprintln!(
                "→ {}: pulling {}",
                host.address,
                yoink::base::image::image_reference(&image, &tag),
            );
            ops.pull_image(&host, &image, &tag, credentials)
                .await
                .with_context(|| format!("pull on {}", host.address))
                .map(|()| host.address)
        }
    });
    let results = futures_util::future::join_all(pulls).await;
    let mut had_err = false;
    for r in results {
        match r {
            Ok(addr) => eprintln!("✓ {addr}"),
            Err(e) => {
                eprintln!("✗ {e:#}");
                had_err = true;
            }
        }
    }
    if had_err {
        anyhow::bail!("one or more pulls failed");
    }
    Ok(())
}

/// One row of `yoink history`.
struct HistoryEntry {
    when: Option<i64>,
    host: String,
    container: String,
    /// The tag that `yoink rollback --to` matches.
    tag: String,
    state: String,
    deployed_by: String,
    /// `current`, `previous`, `retained`, or `None` for no rollback
    /// target.
    rollback: Option<&'static str>,
}

/// The history rows of one host's containers of one service.
/// `in_fleet` is false for a host that is not in the `hosts:` of the
/// service: its containers are no rollback targets.
fn history_entries(
    host: &str,
    in_fleet: bool,
    containers: Vec<yoink::docker_ops::ContainerInfo>,
) -> Vec<HistoryEntry> {
    use yoink::features::rollback::{RollbackStatus, rollback_status, rollback_tag};
    let status = if in_fleet {
        rollback_status(&containers)
    } else {
        vec![RollbackStatus::None; containers.len()]
    };
    containers
        .into_iter()
        .zip(status)
        .map(|(c, status)| HistoryEntry {
            // Sort key = deployed-at when present, else created_unix.
            when: c.yoink_deployed_at.or(c.created_unix),
            host: host.to_string(),
            tag: rollback_tag(&c).unwrap_or_else(|| "?".into()),
            state: c.state.as_str().to_string(),
            deployed_by: c.yoink_deployed_by.unwrap_or_else(|| "?".into()),
            rollback: status.label(),
            container: c.name,
        })
        .collect()
}

fn history_text(entries: &[HistoryEntry]) -> Result<String> {
    use std::fmt::Write as _;
    let mut buf = String::new();
    writeln!(
        buf,
        "{:<22}  {:<28}  {:<10}  {:<10}  {:<8}  {:<10}  when",
        "host", "container", "version", "state", "rollback", "deployed-by"
    )?;
    for e in entries {
        let when_str = match e.when {
            Some(t) if t > 0 => output::format_relative_time(Some(t)),
            _ => "?".into(),
        };
        writeln!(
            buf,
            "{:<22}  {:<28}  {:<10}  {:<10}  {:<8}  {:<10}  {when_str}",
            e.host,
            e.container,
            e.tag,
            e.state,
            e.rollback.unwrap_or("-"),
            e.deployed_by
        )?;
    }
    Ok(buf)
}

async fn cmd_history(
    config: &Config,
    service: &str,
    limit: usize,
    format: TableFormat,
) -> Result<()> {
    let ops = build_real_ops(config, None).await?;
    let label = format!("yoink.service={service}");
    // Fan out across hosts. Each call returns running + exited
    // containers labeled with this service.
    let probes = config.fleet().into_iter().map(|host| {
        let label = label.clone();
        let ops = &ops;
        async move {
            let containers = ops.list_containers_by_label(&host, &label).await?;
            anyhow::Ok((host.address, containers))
        }
    });
    let mut entries: Vec<HistoryEntry> = Vec::new();
    for r in futures_util::future::join_all(probes).await {
        let (host_addr, containers) = r?;
        let in_fleet = config
            .service(service)
            .is_some_and(|svc| config.runs_on(svc, &host_addr));
        entries.extend(history_entries(&host_addr, in_fleet, containers));
    }
    entries.sort_by_key(|e| std::cmp::Reverse(e.when.unwrap_or(0)));
    if entries.is_empty() {
        anyhow::bail!("no yoink-managed containers found for service {service:?}");
    }
    let trimmed: Vec<_> = entries.into_iter().take(limit).collect();

    match format {
        TableFormat::Json => {
            let out: Vec<serde_json::Value> = trimmed
                .iter()
                .map(|e| {
                    serde_json::json!({
                        "host": e.host,
                        "container": e.container,
                        "version": e.tag,
                        "state": e.state,
                        "rollback": e.rollback,
                        "deployed_by": e.deployed_by,
                        "deployed_at_unix": e.when,
                    })
                })
                .collect();
            println!("{}", serde_json::to_string_pretty(&out)?);
        }
        TableFormat::Text => page_output(&history_text(&trimmed)?),
    }
    Ok(())
}

async fn cmd_audit(config: &Config, action: AuditAction) -> Result<()> {
    match action {
        AuditAction::Log {
            host,
            service,
            deploy_id,
            event,
            origin,
            since,
            limit,
            format,
        } => {
            cmd_audit_log(
                config,
                host.as_deref(),
                service.as_deref(),
                deploy_id.as_deref(),
                &event,
                origin.as_deref(),
                &since,
                limit,
                format,
            )
            .await
        }
        AuditAction::Run { deploy_id, format } => cmd_audit_run(config, &deploy_id, format).await,
        AuditAction::Gc {
            keep,
            host,
            dry_run,
        } => cmd_audit_gc(config, &keep, host.as_deref(), dry_run).await,
    }
}

/// Read the operator-side JSONL log + every host's on-host JSONL log,
/// merge, dedupe on `event_id`, filter, sort newest-first, format.
/// Per-host fetch failures print a stderr warning but don't abort.
#[allow(clippy::too_many_arguments)]
async fn cmd_audit_log(
    config: &Config,
    host_filter: Option<&str>,
    service_filter: Option<&str>,
    deploy_id_filter: Option<&str>,
    event_filter: &[String],
    origin_filter: Option<&str>,
    since: &str,
    limit: usize,
    format: TableFormat,
) -> Result<()> {
    use yoink::base::host::Host;
    use yoink::docker_ops::DockerOps as _;
    use yoink::features::audit::{
        FetchOptions, event_is_about, event_name, event_summary, fetch_events,
    };

    if let Some(o) = origin_filter
        && !matches!(o, "operator" | "host")
    {
        anyhow::bail!("--origin must be 'operator' or 'host', got {o:?}");
    }
    let hosts: Vec<Host> = config.fleet();
    if hosts.is_empty() && origin_filter == Some("host") {
        anyhow::bail!("no hosts match the filter (or no hosts configured)");
    }

    let opts = FetchOptions {
        host_filter: host_filter.map(str::to_string),
        since_secs: parse_since(since)?,
        origin: origin_filter.map(str::to_string),
    };
    // Resolve `ssh_key_secret:` keypair tempfiles only when we'll
    // actually SSH out — `--origin operator` reads the local file
    // and never touches a host, so skip the bundle load entirely.
    let docker_ops = if origin_filter == Some("operator") {
        None
    } else {
        Some(build_real_ops(config, None).await?)
    };
    let outcome = fetch_events(&hosts, &opts, |h| {
        docker_ops.as_ref().and_then(|o| o.ssh_keyfile(h))
    })
    .await;
    for (source, msg) in &outcome.errors {
        eprintln!("yoink audit: {source}: {msg}");
    }

    let event_set: std::collections::HashSet<&str> =
        event_filter.iter().map(String::as_str).collect();
    let mut events = outcome.events;
    events.retain(|ev| {
        if let Some(svc) = service_filter
            && !event_is_about(ev, svc)
        {
            return false;
        }
        if let Some(id) = deploy_id_filter
            && !ev.deploy_id.starts_with(id)
        {
            return false;
        }
        if !event_set.is_empty() && !event_set.contains(event_name(&ev.kind)) {
            return false;
        }
        true
    });
    events.truncate(limit);

    if events.is_empty() {
        eprintln!("no audit events match the filters");
        return Ok(());
    }

    match format {
        TableFormat::Json => {
            for ev in &events {
                println!("{}", serde_json::to_string(ev)?);
            }
        }
        TableFormat::Text => {
            use std::fmt::Write as _;
            let mut buf = String::new();
            writeln!(
                buf,
                "{:<24}  {:<8}  {:<22}  {:<24}  {:<28}  details",
                "ts", "origin", "host", "deploy_id", "event"
            )?;
            for ev in &events {
                let name = event_name(&ev.kind);
                let details = event_summary(&ev.kind);
                let id_short: String = ev.deploy_id.chars().take(24).collect();
                let host_display = if ev.host.is_empty() { "—" } else { &ev.host };
                writeln!(
                    buf,
                    "{:<24}  {:<8}  {:<22}  {:<24}  {:<28}  {}",
                    ev.ts, ev.origin, host_display, id_short, name, details
                )?;
            }
            page_output(&buf);
        }
    }
    Ok(())
}

async fn cmd_audit_run(config: &Config, deploy_id: &str, format: TableFormat) -> Result<()> {
    cmd_audit_log(
        config,
        None,
        None,
        Some(deploy_id),
        &[],
        None,
        // Pulling rotated files too: a run from weeks ago could have
        // landed in a rotated file already.
        "365d",
        usize::MAX,
        format,
    )
    .await
}

async fn cmd_audit_gc(
    config: &Config,
    keep: &str,
    host_filter: Option<&str>,
    dry_run: bool,
) -> Result<()> {
    use yoink::base::host::Host;
    use yoink::docker_ops::DockerOps as _;
    let secs = parse_since(keep)?;
    let cutoff_unix = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
        .saturating_sub(secs);

    let hosts: Vec<Host> = config.fleet_matching(host_filter);
    if hosts.is_empty() {
        anyhow::bail!("no hosts match the filter (or no hosts configured)");
    }

    // Resolve sealed SSH keys for hosts that need them. `build_real_ops`
    // short-circuits to a no-key handle when no host declares one, so
    // the common path doesn't pay for sealed-bundle decryption.
    let ops = build_real_ops(config, None).await?;

    let mut removed = 0_usize;
    for host in hosts {
        let key_path = ops.ssh_keyfile(&host);
        let result = audit_gc_one(&host, key_path.as_deref(), cutoff_unix, dry_run).await;
        match result {
            Ok(n) => {
                removed += n;
                if n > 0 {
                    eprintln!(
                        "[{}] {} {n} rotated audit file(s)",
                        host.address,
                        if dry_run { "would remove" } else { "removed" }
                    );
                }
            }
            Err(e) => eprintln!("[{}] gc failed: {e}", host.address),
        }
    }
    if removed == 0 {
        eprintln!("no rotated audit files older than {keep}");
    }
    Ok(())
}

async fn audit_gc_one(
    host: &yoink::base::host::Host,
    key_path: Option<&std::path::Path>,
    cutoff_unix: u64,
    dry_run: bool,
) -> Result<usize> {
    use yoink::features::audit::{HOST_AUDIT_DIR_SH, LEGACY_HOST_AUDIT_DIR, run_audit_shell};
    // POSIX-portable enough for the fleet we target. `-printf '%T@ %p'`
    // gives `<float-mtime> <path>` per line. Both the current and the
    // legacy directory are covered, so the path is the full one.
    let list_script = format!(
        "D={HOST_AUDIT_DIR_SH}; L={LEGACY_HOST_AUDIT_DIR}; \
         find \"$D\" \"$L\" -maxdepth 1 -type f -name 'events-*.jsonl' \
              -printf '%T@ %p\\n' 2>/dev/null || true"
    );
    let listing = run_audit_shell(host, key_path, &list_script).await?;

    let mut to_remove: Vec<String> = Vec::new();
    for line in listing.lines() {
        let mut parts = line.trim().splitn(2, char::is_whitespace);
        let Some(mtime_str) = parts.next() else {
            continue;
        };
        let Some(name) = parts.next() else { continue };
        // `find -printf '%T@'` emits a float "<seconds>.<nanos>"; we
        // only need second-resolution for the retention compare. Cast
        // is safe: mtimes are non-negative, and 2^64 seconds is ~5.8e11
        // years past the heat death of the universe.
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let mtime_secs = mtime_str.parse::<f64>().unwrap_or(0.0) as u64;
        if mtime_secs < cutoff_unix {
            to_remove.push(name.to_string());
        }
    }
    if to_remove.is_empty() || dry_run {
        return Ok(to_remove.len());
    }

    let names = to_remove
        .iter()
        .map(|n| format!("'{}'", n.replace('\'', "'\\''")))
        .collect::<Vec<_>>()
        .join(" ");
    let rm_script = format!("rm -f {names}");
    run_audit_shell(host, key_path, &rm_script).await?;
    Ok(to_remove.len())
}

/// Whole-second view of [`parse_humantime`], for the audit-side
/// `--since` / `--keep` flags that operate on epoch seconds.
fn parse_since(s: &str) -> Result<u64> {
    parse_humantime(s)
        .map(|d| d.as_secs())
        .map_err(|e| anyhow::anyhow!(e))
}

struct TopRow {
    cpu_pct: f64,
    host: String,
    service: String,
    container: String,
    mem_used: i64,
    mem_limit: Option<i64>,
    created: Option<i64>,
}

async fn cmd_top(config: &Config, limit: usize, format: TableFormat) -> Result<()> {
    use yoink::features::output::{format_bytes, format_relative_time};
    let ops = build_real_ops(config, None).await?;
    let report = StatusReport::collect(&ops, config)
        .await
        .context("collect status")?;

    let mut targets: Vec<(String, String)> = Vec::new();
    for h in &report.hosts {
        for c in &h.containers {
            if c.is_running() {
                targets.push((h.host.clone(), c.name.clone()));
            }
        }
    }
    let stat_futs = targets.iter().map(|(host_addr, name)| {
        let host = config.host(host_addr);
        let ops = &ops;
        async move {
            let h = host?;
            ops.container_stats(&h, name).await.ok()
        }
    });
    let stats: Vec<Option<yoink::docker_ops::ContainerStats>> =
        futures_util::future::join_all(stat_futs).await;

    let mut rows: Vec<TopRow> = targets
        .into_iter()
        .zip(stats)
        .filter_map(|((host_addr, name), s)| {
            let s = s?;
            let container_info = report
                .hosts
                .iter()
                .find(|h| h.host == host_addr)
                .and_then(|h| h.containers.iter().find(|c| c.name == name));
            Some(TopRow {
                cpu_pct: s.cpu_pct,
                host: host_addr,
                service: container_info
                    .and_then(|c| c.yoink_service.clone())
                    .unwrap_or_else(|| "-".into()),
                container: name,
                mem_used: s.mem_used,
                mem_limit: s.mem_limit,
                created: container_info.and_then(|c| c.created_unix),
            })
        })
        .collect();
    rows.sort_by(|a, b| {
        b.cpu_pct
            .partial_cmp(&a.cpu_pct)
            .unwrap_or(std::cmp::Ordering::Equal)
    });

    let trimmed: Vec<TopRow> = rows.into_iter().take(limit).collect();

    match format {
        TableFormat::Json => {
            let out: Vec<serde_json::Value> = trimmed
                .iter()
                .map(|r| {
                    serde_json::json!({
                        "host": r.host,
                        "service": r.service,
                        "container": r.container,
                        "cpu_pct": r.cpu_pct,
                        "mem_used_bytes": r.mem_used,
                        "mem_limit_bytes": r.mem_limit,
                        "created_unix": r.created,
                    })
                })
                .collect();
            println!("{}", serde_json::to_string_pretty(&out)?);
        }
        TableFormat::Text => {
            println!(
                "{:<22}  {:<14}  {:<28}  {:>6}  {:>20}  created",
                "host", "service", "container", "cpu%", "mem"
            );
            for r in trimmed {
                let mem_str = match r.mem_limit {
                    Some(limit) if limit > 0 => {
                        format!("{} / {}", format_bytes(r.mem_used), format_bytes(limit))
                    }
                    _ => format_bytes(r.mem_used),
                };
                let created_str = format_relative_time(r.created);
                let cpu = r.cpu_pct;
                let host = r.host;
                let service = r.service;
                let container = r.container;
                println!(
                    "{host:<22}  {service:<14}  {container:<28}  {cpu:>5.1}%  {mem_str:>20}  {created_str}"
                );
            }
        }
    }
    report_unreachable_hosts(&report)
}

async fn cmd_networks(config: &Config, host_filter: Option<&str>) -> Result<()> {
    let hosts = config.require_fleet_matching(host_filter)?;
    let ops = build_real_ops(config, None).await?;
    let probes = hosts.into_iter().map(|host| {
        let ops = &ops;
        async move {
            let nets = ops.list_networks(&host).await?;
            anyhow::Ok(nets)
        }
    });
    let mut all = Vec::new();
    for r in futures_util::future::join_all(probes).await {
        all.extend(r?);
    }
    all.sort_by(|a, b| (a.host.as_str(), a.name.as_str()).cmp(&(b.host.as_str(), b.name.as_str())));
    println!(
        "{:<22}  {:<28}  {:<8}  {:<8}  {:>4}  internal",
        "host", "name", "driver", "scope", "ctrs"
    );
    for n in all {
        let internal = if n.internal { "yes" } else { "no" };
        let host = n.host;
        let name = n.name;
        let driver = n.driver;
        let scope = n.scope;
        let count = n.container_count;
        println!("{host:<22}  {name:<28}  {driver:<8}  {scope:<8}  {count:>4}  {internal}");
    }
    Ok(())
}

async fn cmd_volumes(config: &Config, host_filter: Option<&str>) -> Result<()> {
    let hosts = config.require_fleet_matching(host_filter)?;
    let ops = build_real_ops(config, None).await?;
    let probes = hosts.into_iter().map(|host| {
        let ops = &ops;
        async move {
            let vols = ops.list_volumes(&host).await?;
            anyhow::Ok(vols)
        }
    });
    let mut all = Vec::new();
    for r in futures_util::future::join_all(probes).await {
        all.extend(r?);
    }
    all.sort_by(|a, b| (a.host.as_str(), a.name.as_str()).cmp(&(b.host.as_str(), b.name.as_str())));
    println!(
        "{:<22}  {:<40}  {:<10}  mountpoint",
        "host", "name", "driver"
    );
    for v in all {
        let host = v.host;
        let name = v.name;
        let driver = v.driver;
        let mp = v.mountpoint;
        println!("{host:<22}  {name:<40}  {driver:<10}  {mp}");
    }
    Ok(())
}

/// Substrings in env-var keys that mark the value as secret-ish —
/// those values render as `"<redacted>"` in the dump. Same heuristic
/// the TUI's container-detail pane uses; mirrored here so the dump
/// stays paste-safe.
const SECRET_KEY_HINTS: &[&str] = &[
    "TOKEN",
    "SECRET",
    "PASSWORD",
    "PASS",
    "KEY",
    "DSN",
    "CREDENTIAL",
    "SIGNING",
    "JWT",
    "COOKIE",
    "WEBHOOK",
    "BEARER",
    "PRIVATE",
    "SALT",
];

fn is_secret_key(key: &str) -> bool {
    let upper = key.to_ascii_uppercase();
    SECRET_KEY_HINTS.iter().any(|h| upper.contains(h))
}

/// Redact userinfo (`user:password@`) from URL-shaped values so a
/// credential-bearing URL doesn't leak the password when the env var
/// name itself doesn't trip `is_secret_key`.
fn redact_value(value: &str) -> String {
    let Some(scheme_end) = value.find("://") else {
        return value.to_string();
    };
    let after = &value[scheme_end + 3..];
    let Some(at) = after.find('@') else {
        return value.to_string();
    };
    let host_part = &after[at..];
    let userinfo = &after[..at];
    let user = userinfo.split_once(':').map_or(userinfo, |(u, _)| u);
    format!(
        "{}://{}:<redacted>{}",
        &value[..scheme_end],
        user,
        host_part
    )
}

#[allow(clippy::too_many_lines)]
async fn cmd_dump(config: &Config, log_tail: u32) -> Result<()> {
    use serde_json::json;
    use yoink::deploy;
    use yoink::deploy::lock::LOCK_NAME;
    use yoink::docker;

    // Best-effort secrets load — drift hashes are accurate when it
    // succeeds, marked "?" otherwise. Failure is logged via tracing
    // (silenced inside dump output). Loaded first so build_real_ops
    // can reuse it for any per-host ssh_key_secret resolution.
    let secrets = yoink::secrets::load_bundle(config).await.ok().flatten();
    let ops = std::sync::Arc::new(build_real_ops(config, secrets.as_ref()).await?)
        as std::sync::Arc<dyn DockerOps>;

    let mut hosts_json = Vec::new();
    let mut issues: Vec<String> = Vec::new();

    for host in config.fleet() {
        let address = host.address.clone();
        let mut host_obj = json!({
            "address": address,
            "user": host.user,
        });

        match ops.version(&host).await {
            Ok(v) => {
                host_obj["docker"] = json!({
                    "server_version": v.server_version,
                    "api_version": v.api_version,
                    "os": v.os,
                    "arch": v.arch,
                });
                host_obj["reachable"] = json!(true);
            }
            Err(e) => {
                host_obj["reachable"] = json!(false);
                host_obj["unreachable_error"] = json!(format!("{e:#}"));
                issues.push(format!("host {address} unreachable: {e}"));
                hosts_json.push(host_obj);
                continue;
            }
        }

        host_obj["host_info"] = match ops.host_info(&host).await {
            Ok(i) => json!({
                "n_cpu": i.n_cpu,
                "mem_total": i.mem_total,
                "containers": i.containers,
                "containers_running": i.containers_running,
                "images": i.images,
                "kernel": i.kernel,
                "operating_system": i.operating_system,
            }),
            Err(_) => serde_json::Value::Null,
        };
        host_obj["networks"] =
            serde_json::to_value(ops.list_networks(&host).await.unwrap_or_default())
                .unwrap_or(serde_json::Value::Null);
        host_obj["volumes"] =
            serde_json::to_value(ops.list_volumes(&host).await.unwrap_or_default())
                .unwrap_or(serde_json::Value::Null);

        // Lock state — find the sentinel by name.
        let lock_state = ops
            .list_running_containers(&host)
            .await
            .ok()
            .and_then(|cs| cs.into_iter().find(|c| c.name == LOCK_NAME))
            .map(|c| {
                json!({
                    "held": true,
                    "acquired_unix": c.created_unix,
                })
            })
            .unwrap_or(json!({ "held": false }));
        host_obj["deploy_lock"] = lock_state;

        // All yoink-managed containers (running + exited).
        let containers = ops
            .list_containers_by_label(&host, "yoink.managed=true")
            .await
            .unwrap_or_default();
        let mut container_objs = Vec::new();
        for c in containers {
            // Per-container stats (skip if not running).
            let stats = if c.is_running() {
                ops.container_stats(&host, &c.name).await.ok().map(|s| {
                    json!({
                        "cpu_pct": s.cpu_pct,
                        "mem_used": s.mem_used,
                        "mem_limit": s.mem_limit,
                    })
                })
            } else {
                None
            };
            let inspect = ops.inspect_container(&host, &c.name).await.ok();
            let log_tail_lines = ops
                .fetch_recent_logs(&host, &c.name, log_tail)
                .await
                .ok()
                .map(|ls| {
                    ls.into_iter()
                        .map(|l| l.trim_end_matches('\n').to_string())
                        .collect::<Vec<_>>()
                });

            // Drift hash for yoink-managed containers we have a config
            // for. Tag fallback: config's tag if set, else the
            // container's own yoink_version.
            let drift = c.yoink_service.as_deref().and_then(|name| {
                let svc = config.service(name)?;
                let tag = svc.tag.clone().or_else(|| c.yoink_version.clone())?;
                let desired =
                    deploy::build_desired_spec(config, svc, &tag, secrets.as_ref()).ok()?;
                let desired_hash = docker::compute_spec_hash(&desired);
                let running_hash = c.yoink_spec_hash.clone()?;
                Some(json!({
                    "status": if desired_hash == running_hash { "sync" } else { "drift" },
                    "desired_spec_hash": desired_hash,
                    "running_spec_hash": running_hash,
                    "tag_used_for_desired": tag,
                }))
            });
            if let Some(d) = &drift
                && d["status"] == "drift"
            {
                issues.push(format!(
                    "container {} ({}) is drifted from current config",
                    c.name,
                    c.yoink_service.as_deref().unwrap_or("?")
                ));
            }
            if !c.is_running() {
                issues.push(format!(
                    "container {} state={} (status: {})",
                    c.name, c.state, c.status_text
                ));
            }

            // Inspect with env redacted.
            let inspect_json = inspect.map(|i| {
                let env: Vec<serde_json::Value> = i
                    .env
                    .iter()
                    .map(|kv| {
                        let (k, v) = kv.split_once('=').unwrap_or((kv.as_str(), ""));
                        if is_secret_key(k) {
                            json!({"key": k, "value": "<redacted>"})
                        } else {
                            json!({"key": k, "value": redact_value(v)})
                        }
                    })
                    .collect();
                json!({
                    "image": i.image,
                    "image_id": i.image_id,
                    "command": i.command,
                    "working_dir": i.working_dir,
                    "state": i.state,
                    "status": i.status,
                    "started_at": i.started_at,
                    "finished_at": i.finished_at,
                    "exit_code": i.exit_code,
                    "restart_count": i.restart_count,
                    "restart_policy": i.restart_policy,
                    "pid": i.pid,
                    "ports": i.ports,
                    "mounts": i.mounts,
                    "networks": i.networks,
                    "labels": i.labels,
                    "env": env,
                })
            });

            container_objs.push(json!({
                "name": c.name,
                "image": c.image,
                "state": c.state,
                "status_text": c.status_text,
                "created_unix": c.created_unix,
                "yoink_service": c.yoink_service,
                "yoink_version": c.yoink_version,
                "yoink_spec_hash": c.yoink_spec_hash,
                "yoink_deployed_by": c.yoink_deployed_by,
                "yoink_deployed_at": c.yoink_deployed_at,
                "networks": c.networks,
                "other_labels": c.other_labels,
                "stats": stats,
                "inspect": inspect_json,
                "log_tail": log_tail_lines,
                "drift": drift,
            }));
        }
        host_obj["containers"] = json!(container_objs);

        hosts_json.push(host_obj);
    }

    let dump = json!({
        "yoink": {
            "version": env!("CARGO_PKG_VERSION"),
            "generated_at_unix": std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_secs()),
            "secrets_bundle_loaded": secrets.is_some(),
        },
        "config": {
            "deploy": {
                "networks": config.networks(),
            },
            "hosts": config.fleet().iter().map(|h| {
                json!({"address": h.address, "user": h.user})
            }).collect::<Vec<_>>(),
            "services": config.services.iter().map(|s| {
                let networks = config.networks_for(s);
                json!({
                    "name": s.name,
                    "image": s.image,
                    "tag_pinned": s.tag,
                    "networks": networks,
                    "env_keys": s.env.keys().collect::<Vec<_>>(),
                    "secret_keys": s.secrets,
                    "env_from_secret_keys": s.env_from_secrets.keys().collect::<Vec<_>>(),
                    "host_filter": s.hosts,
                    "replicas": s.run.replicas,
                    "port": s.run.port,
                    "healthcheck_path": s.run.healthcheck_path,
                    "healthcheck_cmd": s.run.healthcheck_cmd,
                    "healthcheck": s.run.healthcheck.map(|yoink::config::HealthcheckMode::Docker| "docker"),
                    "publish": s.run.publish,
                    "binds": s.run.binds,
                    "volumes": s.run.volumes,
                    "files": s.run.files,
                    "labels": s.labels,
                })
            }).collect::<Vec<_>>(),
            "registry_server": config.configured_registries().next().map(|r| r.server.clone()),
            "registry_servers": config.configured_registries().map(|r| r.server.clone()).collect::<Vec<_>>(),
            "secrets_provider": config.secrets.as_ref().map(|s| match s {
                yoink::config::SecretsConfig::Age { .. } => "age",
                yoink::config::SecretsConfig::Command { .. } => "command",
            }),
        },
        "hosts": hosts_json,
        "issues": issues,
    });

    println!("{}", serde_json::to_string_pretty(&dump)?);
    Ok(())
}

async fn cmd_validate(config: &Config, check_hosts: bool) -> Result<()> {
    // `Config::load_from_path` (called from `run`) already ran the
    // structural checks — duplicate names/addresses, missing fields,
    // unknown YAML keys. If we got this far the config is well-formed.
    println!(
        "✓ config OK — {} services across {} hosts",
        config.service_count(),
        config.host_count()
    );
    // Caddy schema validation: render the proxy config and run it
    // through `caddy validate` in an ephemeral container. Catches
    // schema errors (invalid `caddy_extra_json`, bad TLS config,
    // unknown handler module) BEFORE deploy time. Best-effort —
    // skips silently if docker isn't on the operator's machine.
    if config.proxy_enabled() {
        validate_proxy_render(config).await?;
    }
    if check_hosts {
        cmd_preflight(config, None).await?;
    }
    Ok(())
}

/// True when an error chain ends in a keychain refusal or a keychain
/// that could not answer.
fn is_keychain_error(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        cause
            .downcast_ref::<yoink::sealed::SealedError>()
            .is_some_and(yoink::sealed::SealedError::is_keychain)
    })
}

async fn cmd_doctor(config: &Config, json: bool) -> Result<()> {
    use yoink::features::doctor::{Severity, run_doctor, tally};

    // A sealed ssh key needs the identity. If the keychain will not hand
    // it out, doctor must still run and say so: the secrets check
    // reports it, and the host checks fail on their own terms.
    let ops = match build_real_ops(config, None).await {
        Ok(ops) => ops,
        Err(e) if is_keychain_error(&e) => yoink::docker_ops::RealDockerOps::new(),
        Err(e) => return Err(e),
    };
    let ops: std::sync::Arc<dyn yoink::docker_ops::DockerOps> = std::sync::Arc::new(ops);
    let findings = run_doctor(config, ops).await;

    if json {
        println!("{}", serde_json::to_string_pretty(&findings)?);
    } else {
        for f in &findings {
            let icon = match f.severity {
                Severity::Pass => "✓",
                Severity::Warn => "!",
                Severity::Error => "✗",
            };
            eprintln!("{icon} [{}] {}", f.category, f.title);
            if let Some(d) = &f.detail {
                for line in d.lines() {
                    eprintln!("    {line}");
                }
            }
            if let Some(fix) = &f.fix {
                eprintln!("    fix: {fix}");
            }
        }
        eprintln!();
        let (pass, warn, err) = tally(&findings);
        eprintln!("summary: {pass} pass, {warn} warn, {err} error");
    }

    let (_, _, errors) = tally(&findings);
    if errors > 0 {
        anyhow::bail!("doctor found blocking issues");
    }
    Ok(())
}

async fn validate_proxy_render(config: &Config) -> Result<()> {
    let bundle = load_secrets_bundle(config).await?;
    let mut config = config.clone();
    yoink::proxy::caddy::expand_caddyfile_snippets(&mut config)
        .await
        .context("expand caddy_extra_caddyfile snippets")?;
    let json = yoink::proxy::caddy::render(&config, |_| Vec::new(), bundle.as_ref())
        .context("render Caddy config")?;
    let body = serde_json::to_string(&json).context("serialize rendered config")?;

    // Probe for a local docker daemon. Skip gracefully if absent.
    let docker_avail = tokio::process::Command::new("docker")
        .arg("version")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .await
        .is_ok_and(|s| s.success());
    if !docker_avail {
        eprintln!(
            "  (skipping Caddy schema check — docker not available locally; \
             pass --check-hosts or run on a host with docker installed)"
        );
        return Ok(());
    }

    // With `proxy.xcaddy:` the proxy image is built per-host as
    // `yoink-caddy:<hash>` and doesn't exist on the operator's machine,
    // so spawning `docker run yoink-caddy:<hash>` here would 404. Skip
    // — the rendered config still ran through `proxy::caddy::render`
    // above (catches schema errors), and Caddy refuses bad configs at
    // `/load` time on the host anyway.
    if config.xcaddy().is_some() {
        eprintln!(
            "  (skipping Caddy schema check — proxy.xcaddy is set; the proxy image only \
             exists on hosts. Caddy will reject any bad config at /load time.)"
        );
        return Ok(());
    }

    let image = config.proxy_image();
    let mut child = tokio::process::Command::new("docker")
        // JSON is Caddy's native config format — no `--adapter` flag.
        // (`--adapter caddyfile` would convert from Caddyfile syntax;
        // we feed JSON directly.)
        .args([
            "run",
            "--rm",
            "-i",
            &image,
            "caddy",
            "validate",
            "--config",
            "/dev/stdin",
        ])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .context("spawn `docker run caddy validate`")?;
    {
        use tokio::io::AsyncWriteExt;
        let mut stdin = child.stdin.take().expect("piped stdin");
        stdin
            .write_all(body.as_bytes())
            .await
            .context("write rendered config to caddy validate stdin")?;
        // Drop closes stdin → caddy reads EOF → validation runs.
    }
    let output = child
        .wait_with_output()
        .await
        .context("wait on `docker run caddy validate`")?;
    if output.status.success() {
        println!("✓ Caddy config schema valid");
        Ok(())
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let extras: Vec<&str> = config
            .services
            .iter()
            .filter(|s| s.caddy_extra_json.is_some())
            .map(|s| s.name.as_str())
            .collect();
        let hint = if extras.is_empty() {
            String::new()
        } else {
            format!(
                "\n\nhint: services with caddy_extra_json: {} — \
                 run `yoink proxy-render` to inspect the rendered config",
                extras.join(", "),
            )
        };
        anyhow::bail!("Caddy rejected the rendered config:\n{stderr}{hint}");
    }
}

fn cmd_proxy_dockerfile(config: &Config) -> Result<()> {
    let xcaddy = config.xcaddy().ok_or_else(|| {
        anyhow::anyhow!(
            "proxy.xcaddy is not set — there's no Dockerfile to render. Add a \
                 `proxy.xcaddy.plugins:` block first."
        )
    })?;
    let dockerfile = yoink::proxy::xcaddy::render_dockerfile(xcaddy);
    print!("{dockerfile}");
    Ok(())
}

async fn cmd_proxy_render(config: &Config) -> Result<()> {
    if !config.proxy_enabled() {
        anyhow::bail!(
            "proxy is not enabled — no service has `domain:` and `proxy.enabled` is unset"
        );
    }
    // Loads the secrets bundle when configured so `tls_*_secret` and
    // `client_auth.trust_pool_secret` references resolve. Empty
    // upstream lookup → render uses service-name fallbacks.
    let bundle = load_secrets_bundle(config).await?;
    let mut config = config.clone();
    yoink::proxy::caddy::expand_caddyfile_snippets(&mut config)
        .await
        .context("expand caddy_extra_caddyfile snippets")?;
    let json = yoink::proxy::caddy::render(&config, |_| Vec::new(), bundle.as_ref())
        .context("render Caddy config")?;
    let pretty = serde_json::to_string_pretty(&json).context("serialize rendered config")?;
    println!("{pretty}");
    Ok(())
}

async fn cmd_lock(config: &Config, action: LockAction) -> Result<()> {
    use yoink::deploy::lock::LOCK_NAME;
    match action {
        LockAction::Status => {
            let ops = build_real_ops(config, None).await?;
            // Fan out across hosts — one slow daemon shouldn't make
            // the others wait. Per-host errors surface as Err inline.
            let probes = config.fleet().into_iter().map(|host| {
                let ops = &ops;
                async move {
                    let containers = ops.list_running_containers(&host).await?;
                    let held = containers
                        .iter()
                        .find(|c| c.name == LOCK_NAME)
                        .map(|c| output::format_relative_time(c.created_unix));
                    anyhow::Ok((host.address, held))
                }
            });
            let results = futures_util::future::join_all(probes).await;
            for r in results {
                match r {
                    Ok((addr, Some(age))) => println!("{addr}: HELD (acquired {age})"),
                    Ok((addr, None)) => println!("{addr}: free"),
                    Err(e) => eprintln!("{e:#}"),
                }
            }
        }
        LockAction::Release { host, yes } => {
            let hosts = config.require_fleet_matching(host.as_deref())?;
            if !yes {
                eprintln!(
                    "force-releasing the deploy lock while another operator is deploying \
                     will corrupt that deploy. pass --yes to confirm."
                );
                anyhow::bail!("aborted");
            }
            // After the checks: with a managed ssh key, building the
            // client loads the secrets bundle.
            let ops = build_real_ops(config, None).await?;
            for h in hosts {
                match ops.force_remove_container(&h, LOCK_NAME).await {
                    Ok(()) => eprintln!("{}: released", h.address),
                    Err(e) => eprintln!("{}: {e:#}", h.address),
                }
            }
        }
    }
    Ok(())
}

async fn cmd_diff(config: &Config, service: &str, tag_override: Option<&str>) -> Result<()> {
    let svc_cfg = config
        .service(service)
        .with_context(|| format!("service {service:?} not in config"))?;
    let target_tag = tag_override
        .map(str::to_string)
        .or_else(|| svc_cfg.tag.clone())
        .unwrap_or_else(|| "<git>".into());

    let ops = build_real_ops(config, None).await?;
    let report = StatusReport::collect_for_service(&ops, config, service)
        .await
        .context("collect status")?;
    let mut printed = false;
    for host in &report.hosts {
        for c in &host.containers {
            if !c.is_running() {
                continue;
            }
            let current = c.yoink_version.as_deref().unwrap_or("?");
            let same = current == target_tag;
            let arrow = if same { "==" } else { "→" };
            println!(
                "{}/{}: {} {} {}{}",
                host.host,
                c.name,
                current,
                arrow,
                target_tag,
                if same { " (no change)" } else { "" }
            );
            printed = true;
        }
    }
    if !printed {
        println!(
            "no running container for {service:?} — `up` would create the first one with tag {target_tag}"
        );
    }
    println!(
        "\nspec: {} (env, ports, mounts compared at deploy time via spec hash)",
        yoink::base::image::image_reference(&svc_cfg.image, &target_tag),
    );
    Ok(())
}

fn cmd_completions(shell: clap_complete::Shell) {
    use clap::CommandFactory;
    let mut cmd = Cli::command();
    let bin_name = cmd.get_name().to_string();
    clap_complete::generate(shell, &mut cmd, bin_name, &mut io::stdout());
}

/// Print one value per line. Output is consumed by the bash/zsh
/// snippet in the CLI reference; stays terse on purpose. `Configs`
/// is handled in `run_bootstrap` because completing config paths is
/// the one case that *must* work without a config already loaded.
fn cmd_complete(config: &Config, what: CompleteKind) {
    match what {
        CompleteKind::Services => {
            for svc in &config.services {
                println!("{}", svc.name);
            }
        }
        CompleteKind::Hosts => {
            for host in config.fleet() {
                println!("{}", host.address);
            }
        }
        CompleteKind::Configs => {
            // Bootstrap should have caught this; render anyway in
            // case someone calls through `run()` directly.
            yoink::base::completion::print_yoink_configs();
        }
    }
}

/// Subcommands that don't need a `yoink.yaml`. Returns `Some(result)`
/// to short-circuit `run`'s config-load step, or `None` to fall
/// through.
fn run_bootstrap(command: &Command, config_path: &Path) -> Option<Result<()>> {
    // The keychain commands below do not need a project. They take the
    // config when it loads (for the recipients and the "this project"
    // marker) and work without it: a key of a deleted project can be
    // removed, and a key can be restored before the repo is cloned.
    let config = || match Config::load_from_path(config_path) {
        Ok(config) => Some(config),
        Err(e) => {
            // A config that exists but does not load is not "no
            // project". Say so: the recipients are unknown.
            if config_path.exists() {
                eprintln!(
                    "warning: {} did not load ({e}); continuing without the project",
                    config_path.display()
                );
            }
            None
        }
    };
    match command {
        Command::Secrets {
            action:
                SecretsAction::Key {
                    action: KeyAction::Remove { recipient, yes, .. },
                },
        } => Some(cmd_secrets_key_remove(recipient, *yes)),
        Command::Secrets {
            action:
                SecretsAction::Key {
                    action: KeyAction::List { all: true },
                },
        } => Some(cmd_secrets_key_list_all(config().as_ref())),
        // With a path or `-`. Without one, import looks for the key
        // file of the project, which needs the config.
        Command::Secrets {
            action:
                SecretsAction::Key {
                    action:
                        KeyAction::Import {
                            path: Some(path),
                            yes,
                            ..
                        },
                },
        } => Some(cmd_secrets_key_import(
            config().as_ref(),
            config_path,
            Some(path),
            *yes,
        )),
        Command::Completions { shell } => {
            cmd_completions(*shell);
            Some(Ok(()))
        }
        Command::Complete {
            what: CompleteKind::Configs,
        } => {
            // Configs completion *cannot* depend on a config already
            // existing — the whole point is to find one to use. Run
            // before the load step in `run()`.
            yoink::base::completion::print_yoink_configs();
            Some(Ok(()))
        }
        Command::Secrets {
            action:
                SecretsAction::Key {
                    action:
                        KeyAction::Generate {
                            out,
                            force,
                            print,
                            keychain,
                        },
                },
        } => Some(if *keychain {
            cmd_secrets_key_generate_keychain(config_path)
        } else {
            cmd_secrets_key_generate(out.clone(), *force, *print)
        }),
        Command::Init {
            host,
            force,
            interactive,
            service,
            port,
            no_port,
            image,
            no_secrets,
            create_ssh_key,
            proxy_email,
        } => Some(yoink::features::init::cmd_init(
            yoink::features::init::InitOpts {
                host: host.clone(),
                force: *force,
                interactive: *interactive,
                service: service.clone(),
                port: *port,
                no_port: *no_port,
                image: image.clone(),
                no_secrets: *no_secrets,
                create_ssh_key: create_ssh_key.clone(),
                proxy_email: proxy_email.clone(),
            },
        )),
        _ => None,
    }
}

fn cmd_hosts(config: &Config, config_path: PathBuf, action: HostsAction) -> Result<()> {
    match action {
        HostsAction::List => {
            for host in &config.hosts {
                let key_note = host
                    .ssh_key_secret
                    .as_deref()
                    .map(|n| format!("  ssh_key_secret={n}"))
                    .unwrap_or_default();
                // Prefer the resolved literal when available; fall
                // back to `<address_secret:KEY>` only when resolution
                // hasn't populated `address` yet (no bundle, or
                // running this command before the eager resolve in
                // `run`).
                let display_address = if !host.address.is_empty() {
                    host.address.clone()
                } else if let Some(secret) = host.address_secret.as_deref() {
                    format!("<address_secret:{secret}>")
                } else {
                    String::new()
                };
                let port_note = host.port.map(|p| format!("  port={p}")).unwrap_or_default();
                println!("{}@{}{}{}", host.user, display_address, port_note, key_note);
            }
            Ok(())
        }
        HostsAction::Add {
            address,
            port,
            address_secret,
            user,
            ssh_key_secret,
            name,
            dest_dir,
        } => cmd_hosts_add(
            config_path,
            address.as_deref(),
            port,
            address_secret.as_deref(),
            &user,
            ssh_key_secret.as_deref(),
            name.as_deref(),
            &dest_dir,
        ),
        HostsAction::Remove { name, dest_dir } => cmd_hosts_remove(&dest_dir, &name),
    }
}

/// `--address host:2200` carries the SSH port. Keep it out of
/// `address:` (ssh would read the whole string as a hostname) and
/// return it as the port, merged with `--port`.
fn split_hosts_add_address(
    address: Option<&str>,
    port: Option<u16>,
) -> Result<(Option<String>, Option<u16>)> {
    let Some(address) = address else {
        return Ok((None, port));
    };
    let (address, inline) = yoink::base::host::split_address_port(address)
        .map_err(|e| anyhow::anyhow!("--address: {e}"))?;
    match (port, inline) {
        (Some(flag), Some(inline)) if flag != inline => Err(anyhow::anyhow!(
            "--port {flag} conflicts with the port {inline} in --address"
        )),
        (flag, inline) => Ok((Some(address), flag.or(inline))),
    }
}

#[allow(
    clippy::needless_pass_by_value,
    clippy::items_after_statements,
    clippy::too_many_arguments
)]
fn cmd_hosts_add(
    config_path: PathBuf,
    address: Option<&str>,
    port: Option<u16>,
    address_secret: Option<&str>,
    user: &str,
    ssh_key_secret: Option<&str>,
    name: Option<&str>,
    dest_dir: &Path,
) -> Result<()> {
    let address = address.map(str::trim).filter(|s| !s.is_empty());
    let address_secret = address_secret.map(str::trim).filter(|s| !s.is_empty());
    match (address, address_secret) {
        (None, None) => {
            return Err(anyhow::anyhow!("set either --address or --address-secret"));
        }
        (Some(_), Some(_)) => {
            return Err(anyhow::anyhow!(
                "--address and --address-secret are mutually exclusive"
            ));
        }
        _ => {}
    }
    let (address, port) = split_hosts_add_address(address, port)?;
    let address = address.as_deref();
    let derived_name = match (name, address) {
        (Some(n), _) => n.to_string(),
        (None, Some(addr)) => addr.replace([':', '.'], "-"),
        (None, None) => {
            return Err(anyhow::anyhow!(
                "--name is required when --address-secret is used (no literal address to derive a name from)"
            ));
        }
    };
    if derived_name.is_empty()
        || !derived_name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err(anyhow::anyhow!(
            "host name {derived_name:?} must match [A-Za-z0-9_-]+"
        ));
    }

    // Resolve dest_dir relative to the config file's directory so the
    // fragment lands somewhere the include glob will pick it up,
    // regardless of where the operator runs the command from.
    let config_dir = config_path
        .parent()
        .map_or_else(|| PathBuf::from("."), Path::to_path_buf);
    let absolute_dir = if dest_dir.is_absolute() {
        dest_dir.to_path_buf()
    } else {
        config_dir.join(dest_dir)
    };
    std::fs::create_dir_all(&absolute_dir)
        .with_context(|| format!("create directory {}", absolute_dir.display()))?;
    let fragment_path = absolute_dir.join(format!("{derived_name}.yaml"));
    if fragment_path.exists() {
        return Err(anyhow::anyhow!(
            "fragment {} already exists; pick a different --name or `yoink hosts remove {derived_name}` first",
            fragment_path.display()
        ));
    }

    use std::fmt::Write as FmtWrite;
    let mut body = String::new();
    let _ = writeln!(
        body,
        "# {derived_name} — generated by `yoink hosts add` {date}",
        date = chrono_like_date()
    );
    body.push_str("hosts:\n");
    if let Some(addr) = address {
        let _ = writeln!(body, "  - address: {addr}");
    } else if let Some(secret) = address_secret {
        let _ = writeln!(body, "  - address_secret: {secret}");
    }
    if let Some(port) = port {
        let _ = writeln!(body, "    port: {port}");
    }
    let _ = writeln!(body, "    user: {user}");
    if let Some(secret) = ssh_key_secret {
        let _ = writeln!(body, "    ssh_key_secret: {secret}");
    }

    std::fs::write(&fragment_path, &body)
        .with_context(|| format!("write {}", fragment_path.display()))?;

    // Re-parse the entire fleet to confirm the new host doesn't
    // collide with an existing entry. On failure, roll back the write.
    if let Err(e) = Config::load_from_path(&config_path) {
        let _ = std::fs::remove_file(&fragment_path);
        return Err(anyhow::anyhow!(
            "config failed to reload after adding host {derived_name:?}: {e}"
        ));
    }
    let display_address = address
        .map(str::to_string)
        .or_else(|| address_secret.map(|s| format!("<address_secret:{s}>")))
        .unwrap_or_default();
    let port_note = port.map(|p| format!(", port {p}")).unwrap_or_default();
    eprintln!(
        "✓ added host {derived_name} ({user}@{display_address}{port_note}) to {}",
        fragment_path.display()
    );
    Ok(())
}

fn cmd_hosts_remove(dest_dir: &Path, name: &str) -> Result<()> {
    let path = dest_dir.join(format!("{name}.yaml"));
    if !path.exists() {
        return Err(anyhow::anyhow!(
            "no fragment at {}; nothing to remove",
            path.display()
        ));
    }
    std::fs::remove_file(&path).with_context(|| format!("remove {}", path.display()))?;
    eprintln!("✓ removed {}", path.display());
    Ok(())
}

#[allow(clippy::cast_possible_wrap)]
fn chrono_like_date() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or_default();
    // YYYY-MM-DD only — coarse-grained for an audit comment, no
    // dependency on chrono. Days since the unix epoch / seconds-per-day.
    let days = secs / 86_400;
    let (y, m, d) = days_to_ymd(days as i64);
    format!("{y:04}-{m:02}-{d:02}")
}

/// Days since 1970-01-01 → (year, month, day). Pure proleptic-Gregorian
/// arithmetic; correct for any positive day count well beyond what yoink
/// needs.
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss
)]
fn days_to_ymd(mut days: i64) -> (i32, u32, u32) {
    days += 719_468;
    let era = days.div_euclid(146_097);
    let doe = days.rem_euclid(146_097) as u32;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe as i32 + era as i32 * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    (y, m, d)
}

fn cmd_secrets(config: &Config, action: SecretsAction) -> Result<()> {
    match action {
        SecretsAction::Key { action } => match action {
            // These run before the config loads; see `run_bootstrap`.
            KeyAction::Generate { .. }
            | KeyAction::List { all: true }
            | KeyAction::Remove { .. } => {
                unreachable!("run_bootstrap handles this command without a config")
            }
            KeyAction::Public => cmd_secrets_key_public(config),
            KeyAction::Import { path, yes, .. } => cmd_secrets_key_import(
                Some(config),
                config.config_dir.as_deref().unwrap_or(Path::new(".")),
                path.as_deref(),
                yes,
            ),
            KeyAction::Export { out, force, .. } => {
                cmd_secrets_key_export(config, out.as_deref(), force)
            }
            KeyAction::List { all: false } => cmd_secrets_key_list(config),
        },
        SecretsAction::Edit => cmd_secrets_edit(config),
        SecretsAction::Show { reveal } => cmd_secrets_show(config, reveal),
        SecretsAction::Env { no_export, profile } => {
            cmd_secrets_env(config, no_export, profile.as_deref())
        }
        SecretsAction::Seal {
            r#in,
            as_pairs,
            out,
            replace,
            yes,
        } => cmd_secrets_seal(config, r#in.as_deref(), &as_pairs, out, replace, yes),
        SecretsAction::Rotate => cmd_secrets_rotate(config),
        SecretsAction::SshKey { action } => match action {
            SshKeyAction::Generate { seal_as, comment } => {
                cmd_secrets_ssh_key_generate(config, &seal_as, comment.as_deref())
            }
            SshKeyAction::Public { name } => cmd_secrets_ssh_key_public(config, &name),
        },
    }
}

fn cmd_secrets_ssh_key_generate(
    config: &Config,
    seal_as: &str,
    comment: Option<&str>,
) -> Result<()> {
    use yoink::sealed;
    let recipients = expect_age_block(config)?;
    let target = config.sealed_path()?;
    let pub_openssh = sealed::ssh_keygen_into_bundle(&target, recipients, seal_as, comment)?;
    eprintln!(
        "✓ sealed new ed25519 SSH private key as {seal_as:?} into {}",
        target.display()
    );
    println!("{pub_openssh}");
    Ok(())
}

fn cmd_secrets_ssh_key_public(config: &Config, name: &str) -> Result<()> {
    use ssh_key::PrivateKey;
    use yoink::sealed;

    let recipients = expect_age_block(config)?;
    let target = config.sealed_path()?;
    if !target.exists() {
        return Err(anyhow::anyhow!(
            "no sealed bundle at {}; nothing to derive {name:?} from",
            target.display()
        ));
    }
    let identity = sealed::load_identity(recipients)?;
    let ciphertext =
        std::fs::read(&target).with_context(|| format!("read {}", target.display()))?;
    let plaintext = sealed::unseal(&ciphertext, &identity)?;
    let bundle = sealed::parse_dotenv(&plaintext)?;
    let pem = bundle.get(name).ok_or_else(|| {
        anyhow::anyhow!(
            "{name:?} not found in the sealed bundle at {}",
            target.display()
        )
    })?;
    let key = PrivateKey::from_openssh(pem.as_bytes())
        .with_context(|| format!("{name:?} is not a valid OpenSSH-format private key"))?;
    let pub_openssh = key
        .public_key()
        .to_openssh()
        .context("encode public key as OpenSSH")?;
    // stdout: just the public key, one line, ready to pipe.
    println!("{pub_openssh}");
    Ok(())
}

fn cmd_secrets_key_public(config: &Config) -> Result<()> {
    use yoink::sealed;
    // Recipients from the config let the keychain lookup and the
    // keys-dir scan pick the identity for *this* project, not whichever
    // happened to load first.
    let identity = match sealed::load_identity(age_recipients(config)) {
        Ok(identity) => identity,
        // A refusal on the keychain prompt is its own error; "no
        // identity found" would point at the wrong fix.
        Err(e) if e.is_keychain() => return Err(e.into()),
        Err(e) => {
            return Err(anyhow::Error::new(e).context(
                "no age identity found — set YOINK_AGE_KEY / YOINK_AGE_KEY_FILE, \
                 or place a key in ~/.config/yoink/keys/",
            ));
        }
    };
    println!("{}", identity.to_public());
    Ok(())
}

/// The `secrets.recipients:` of the config, or empty without an age block.
fn age_recipients(config: &Config) -> &[String] {
    use yoink::config::SecretsConfig;
    match &config.secrets {
        Some(SecretsConfig::Age { recipients, .. }) => recipients,
        _ => &[],
    }
}

/// The credential store, or an error on a platform without one.
fn require_keychain() -> Result<&'static dyn yoink::base::keychain::IdentityStore> {
    let store = yoink::base::keychain::system_store();
    if !store.supported() {
        anyhow::bail!("`--keychain` is supported on macOS only");
    }
    Ok(store)
}

/// A keychain-only identity is lost with the keychain. Say so when the
/// project has no second recipient to fall back on.
fn warn_keychain_only(recipients: &[String], public: &str) {
    let others = recipients.iter().filter(|r| r.as_str() != public).count();
    if others > 0 {
        return;
    }
    eprintln!();
    eprintln!("warning: this identity now lives only in the keychain. A reset keychain or a");
    eprintln!("new Mac without a migration loses it, and then secrets.age cannot be decrypted.");
    eprintln!("Keep a second way in:");
    eprintln!("  • add a backup recipient: `yoink secrets key generate --print`, store the");
    eprintln!("    secret in a password manager, and add its recipient to `secrets.recipients:`");
    eprintln!("  • or keep a copy: `yoink secrets key export --keychain` into a password manager");
}

fn cmd_secrets_key_generate_keychain(config_path: &Path) -> Result<()> {
    use yoink::sealed;
    let store = require_keychain()?;
    // A fresh identity has a fresh recipient, so no item can exist yet.
    let (secret, public) = sealed::keygen();
    store.set(
        &public,
        secret.as_str(),
        &yoink::base::keychain::label_for(&project_name(config_path)),
    )?;
    eprintln!(
        "stored identity in the keychain (service {})",
        yoink::base::keychain::SERVICE
    );
    eprintln!("public recipient: {public}");
    eprintln!();
    eprintln!("Add this to yoink.yaml:");
    eprintln!();
    eprintln!("  secrets:\n    provider: age\n    recipients:\n      - {public}");
    eprintln!();
    eprintln!("yoink finds this key automatically once the recipient is in yoink.yaml.");
    // A new identity is in no config yet, so it is always the only copy.
    warn_keychain_only(&[], &public);
    // stdout: the recipient alone, ready to pipe.
    println!("{public}");
    Ok(())
}

/// Why `import --keychain` must leave the source key file in place, or
/// `None` when it can offer to delete it. The file goes only when yoink
/// will find the key in the keychain afterwards and nothing else still
/// points at the file.
fn import_keeps_file(
    file: &Path,
    extra_identities: usize,
    env_key_file: Option<&str>,
    recipient_in_config: bool,
) -> Option<String> {
    use yoink::sealed::AGE_KEY_FILE_ENV;
    let same_file = |a: &Path, b: &Path| match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => a == b,
    };
    if extra_identities > 0 {
        return Some(format!(
            "it holds {extra_identities} more identity line(s), and only the first was imported"
        ));
    }
    if env_key_file.is_some_and(|e| same_file(Path::new(e.trim()), file)) {
        return Some(format!(
            "{AGE_KEY_FILE_ENV} points at it, and that variable is read before the keychain"
        ));
    }
    if !recipient_in_config {
        return Some(
            "its recipient is not in `secrets.recipients:` of a loaded config, so yoink \
             would not look for it in the keychain"
                .into(),
        );
    }
    None
}

fn cmd_secrets_key_import(
    config: Option<&Config>,
    config_path: &Path,
    path: Option<&str>,
    yes: bool,
) -> Result<()> {
    use std::io::Read as _;
    use yoink::base::prompt::{ConfirmKind, confirm};
    use yoink::sealed;

    let store = require_keychain()?;
    let recipients = config.map_or(&[][..], age_recipients);

    let read_file = |p: &Path| -> Result<zeroize::Zeroizing<String>> {
        Ok(zeroize::Zeroizing::new(
            std::fs::read_to_string(p).with_context(|| format!("read {}", p.display()))?,
        ))
    };
    // Source: stdin, a named file, or the file that holds this
    // project's identity.
    let (raw, file) = match path {
        Some("-") => {
            let mut raw = zeroize::Zeroizing::new(String::new());
            std::io::stdin()
                .read_to_string(&mut raw)
                .context("read the identity from stdin")?;
            (raw, None)
        }
        Some(p) => {
            let p = PathBuf::from(p);
            (read_file(&p)?, Some(p))
        }
        None => {
            let Some((_, p)) = sealed::file_identity_for(recipients)? else {
                anyhow::bail!(
                    "no key file holds an identity for this project's recipients — \
                     pass a path, or `-` to read the identity from stdin"
                );
            };
            (read_file(&p)?, Some(p))
        }
    };
    // Only the first identity of the input is imported. A file with
    // more must stay: deleting it would lose the others.
    let extra_identities = sealed::identity_line_count(&raw).saturating_sub(1);
    let identity = sealed::parse_identity_text(&raw)?;
    let public = identity.to_public().to_string();
    let secret = sealed::identity_secret(&identity);

    store.set(
        &public,
        secret.as_str(),
        &yoink::base::keychain::label_for(&project_name(config_path)),
    )?;
    // Read back before anything is deleted.
    // The store has no cache, so this is a real read of the item.
    match store.get(&public)? {
        Some(back) if back.as_str() == secret.as_str() => {}
        _ => anyhow::bail!(
            "the keychain did not return the identity that was stored; the key file is untouched"
        ),
    }
    eprintln!("stored identity {public} in the keychain");
    if !recipients.is_empty() && !recipients.contains(&public) {
        eprintln!(
            "note: {public} is not in this project's `secrets.recipients:`, so yoink will not use it here"
        );
    }

    // True while another copy of this identity exists: a key file that
    // stays on disk, or the place that stdin was piped from (the
    // documented restore from a password manager).
    let mut other_copy = file.is_none();
    if let Some(p) = file {
        let env_file = std::env::var(sealed::AGE_KEY_FILE_ENV).ok();
        let keep_because = import_keeps_file(
            &p,
            extra_identities,
            env_file.as_deref(),
            recipients.contains(&public),
        );
        if let Some(why) = keep_because {
            other_copy = true;
            eprintln!("kept {}: {why}", p.display());
        } else if confirm(
            &format!("delete the key file {}?", p.display()),
            ConfirmKind::DefaultNo,
            yes,
        )? {
            // Unlinked, not wiped: an SSD gives no guarantee that an
            // overwrite reaches the old blocks.
            std::fs::remove_file(&p).with_context(|| format!("delete {}", p.display()))?;
            eprintln!("deleted {}", p.display());
        } else {
            other_copy = true;
            eprintln!(
                "kept {} — the key is still on disk in plaintext",
                p.display()
            );
        }
    }
    // Another plaintext copy that yoink still finds on its own.
    if let Some((_, extra)) = sealed::file_identity_for(std::slice::from_ref(&public))? {
        other_copy = true;
        eprintln!(
            "note: {} holds the same identity in plaintext",
            extra.display()
        );
    }
    if path == Some("-") {
        eprintln!("note: keep the source of this key as your backup");
    }
    if !other_copy {
        warn_keychain_only(recipients, &public);
    }
    Ok(())
}

fn cmd_secrets_key_export(config: &Config, out: Option<&Path>, force: bool) -> Result<()> {
    use yoink::sealed;
    if let Some(ci_var) = detected_ci_env()
        && !is_truthy_env("YOINK_ALLOW_REVEAL_IN_CI")
    {
        anyhow::bail!(
            "refusing to export the age identity: detected CI environment (${ci_var} is set). \
             If this is intentional, set YOINK_ALLOW_REVEAL_IN_CI=1"
        );
    }
    let store = require_keychain()?;
    let recipients = age_recipients(config);
    if recipients.is_empty() {
        anyhow::bail!("no `secrets.recipients:` in the config, so there is no identity to look up");
    }
    // The same lookup as identity resolution, so the two agree about
    // each item. Resolution ignores a locked keychain and a broken
    // item; here they are the answer when nothing else is found, or an
    // intact key would look lost.
    let lookup = sealed::keychain_identity(store, recipients)?;
    let Some(identity) = lookup.identity else {
        if let Some(reason) = lookup.unavailable {
            // Export reads the keychain only, so the general advice
            // (set YOINK_AGE_KEY, generate a key) does not apply.
            let fix = if yoink::base::keychain::in_ssh_session() {
                "This looks like an SSH session, where macOS cannot ask for permission. \
                 Run this command on the Mac itself"
            } else {
                "Unlock the keychain and allow yoink"
            };
            anyhow::bail!("the keychain could not be read: {reason}. {fix}");
        }
        if let Some((recipient, why)) = lookup.skipped.first() {
            anyhow::bail!("the keychain item for {recipient} {why}");
        }
        anyhow::bail!("the keychain holds no identity for this project's recipients");
    };
    let public = identity.to_public().to_string();
    let secret = sealed::identity_secret(&identity);
    if let Some(path) = out {
        if path.exists() && !force {
            anyhow::bail!(
                "{} already exists — pass --force to overwrite",
                path.display()
            );
        }
        let body = format!("# public key: {public}\n{}\n", secret.as_str());
        sealed::write_atomically_secret(path, body.as_bytes())?;
        eprintln!("wrote identity {public} to {} (mode 0600)", path.display());
    } else {
        // stdout: the secret alone, so a pipe captures exactly the key.
        eprintln!("identity {public} — secret on stdout:");
        println!("{}", secret.as_str());
    }
    Ok(())
}

/// The project a key belongs to, for the keychain item name: the name
/// of the folder that holds the config. `path` is the config file
/// (`-c`, also when it does not exist yet) or its folder.
fn project_name(path: &Path) -> String {
    let dir = if path.is_dir() {
        path.to_path_buf()
    } else {
        path.parent()
            .filter(|d| !d.as_os_str().is_empty())
            .map_or_else(|| PathBuf::from("."), Path::to_path_buf)
    };
    std::fs::canonicalize(&dir)
        .ok()
        .and_then(|d| d.file_name().map(|n| n.to_string_lossy().into_owned()))
        .unwrap_or_else(|| "unknown project".into())
}

/// `yoink secrets key list --all`: every yoink key on this machine.
fn cmd_secrets_key_list_all(config: Option<&Config>) -> Result<()> {
    use yoink::sealed;
    let recipients = config.map_or(&[][..], age_recipients);
    let here = |public: &str| {
        if recipients.iter().any(|r| r == public) {
            "  (this project)"
        } else {
            ""
        }
    };
    let store = yoink::base::keychain::system_store();
    let items = store.list()?;
    let files = sealed::file_identities()?;
    if items.is_empty() && files.is_empty() {
        eprintln!("no yoink keys on this machine");
        return Ok(());
    }
    let width = items.iter().map(|i| i.label.len()).max().unwrap_or(0);
    if !items.is_empty() {
        println!("keychain:");
        for item in &items {
            println!(
                "  {:<width$}  {}{}",
                item.label,
                item.recipient,
                here(&item.recipient)
            );
        }
    }
    if !files.is_empty() {
        println!("key files:");
        for (public, path) in &files {
            println!("  {}  {public}{}", path.display(), here(public));
        }
    }
    Ok(())
}

/// True when `YOINK_AGE_KEY` or `YOINK_AGE_KEY_FILE` holds a value.
fn env_is_set() -> bool {
    use yoink::sealed::{AGE_KEY_ENV, AGE_KEY_FILE_ENV};
    [AGE_KEY_ENV, AGE_KEY_FILE_ENV]
        .iter()
        .any(|name| std::env::var(name).is_ok_and(|v| !v.trim().is_empty()))
}

/// One row of `yoink secrets key list`.
struct KeyRow {
    /// `None` for a row that names something yoink could not read.
    source: Option<yoink::sealed::IdentitySource>,
    label: String,
    recipient: String,
    note: String,
}

/// Every identity yoink can see for a project, in resolution order.
fn collect_key_rows(recipients: &[String]) -> Result<Vec<KeyRow>> {
    use yoink::sealed::{self, IdentitySource};
    let in_config = |public: &str| recipients.iter().any(|r| r == public);
    let note = |public: &str| {
        if recipients.is_empty() || in_config(public) {
            String::new()
        } else {
            "not in secrets.recipients".to_string()
        }
    };
    let unreadable = |label: String, why: &str| KeyRow {
        source: None,
        label,
        recipient: "-".into(),
        note: why.into(),
    };
    let mut rows: Vec<KeyRow> = Vec::new();

    if let Ok(raw) = std::env::var(sealed::AGE_KEY_ENV)
        && !raw.trim().is_empty()
    {
        let label = IdentitySource::EnvKey.to_string();
        rows.push(match sealed::parse_identity(raw.trim()) {
            Ok(id) => {
                let recipient = id.to_public().to_string();
                KeyRow {
                    source: Some(IdentitySource::EnvKey),
                    label,
                    note: note(&recipient),
                    recipient,
                }
            }
            Err(_) => unreadable(label, "not a valid identity"),
        });
    }
    if let Ok(path) = std::env::var(sealed::AGE_KEY_FILE_ENV)
        && !path.trim().is_empty()
    {
        let path = PathBuf::from(path.trim());
        let label = format!("{} ({})", sealed::AGE_KEY_FILE_ENV, path.display());
        let identity = sealed::load_identity_from_file(&path).ok();
        rows.push(match identity {
            Some(id) => {
                let recipient = id.to_public().to_string();
                KeyRow {
                    source: Some(IdentitySource::EnvFile(path)),
                    label,
                    note: note(&recipient),
                    recipient,
                }
            }
            None => unreadable(label, "cannot read an identity"),
        });
    }
    // Names only: this list must not open a keychain prompt, also when
    // an environment variable already supplies the identity. Whether an
    // item really holds its identity shows in the star and in the
    // message below, which come from the real resolution.
    let stored: Vec<String> = match yoink::base::keychain::system_store().list() {
        Ok(items) => items.into_iter().map(|i| i.recipient).collect(),
        Err(e) => {
            rows.push(unreadable("keychain".into(), &e.to_string()));
            Vec::new()
        }
    };
    for recipient in recipients.iter().filter(|r| stored.contains(r)) {
        rows.push(KeyRow {
            source: Some(IdentitySource::Keychain),
            label: "keychain".into(),
            recipient: recipient.clone(),
            note: String::new(),
        });
    }
    let legacy = sealed::legacy_identity_path()?;
    for (recipient, path) in sealed::file_identities()? {
        // Key files of other projects stay out of the list. The legacy
        // file is always shown: yoink loads it without a recipient match.
        let is_legacy = path == legacy;
        if !is_legacy && !in_config(&recipient) {
            continue;
        }
        rows.push(KeyRow {
            label: format!("file {}", path.display()),
            source: Some(if is_legacy {
                IdentitySource::Legacy(path)
            } else {
                IdentitySource::KeysDir(path)
            }),
            note: note(&recipient),
            recipient,
        });
    }
    Ok(rows)
}

fn cmd_secrets_key_list(config: &Config) -> Result<()> {
    use yoink::sealed;
    let recipients = age_recipients(config);
    let rows = collect_key_rows(recipients)?;
    if rows.is_empty() {
        eprintln!("no identity found for this project");
        return Ok(());
    }
    // The star follows the real resolution, not the row order. Prompts
    // are off for it: this list must never open a keychain dialog.
    //
    // That has one blind spot. If the keychain holds an item that needs
    // your permission, a real command would ask and use the keychain,
    // while the quiet lookup here falls through to a key file. A star
    // on that file would be wrong, so then no row gets one.
    // True when prompts are already off for the whole run (an SSH
    // session). A real command then gets the same answer as this list.
    let run_is_quiet = yoink::base::keychain::prompts_off();
    let (resolved, unread) = {
        let quiet = yoink::base::keychain::no_prompts();
        if quiet.active() {
            // The reason, when any item could not be read. Also when
            // another recipient's item was readable: a real command asks
            // for the first one before it gets that far.
            let unread = sealed::keychain_lookup(recipients)
                .ok()
                .and_then(|l| l.unavailable);
            (sealed::resolve_identity(recipients), unread)
        } else {
            (
                Err(sealed::SealedError::NoRecipients),
                Some("prompts could not be turned off".to_string()),
            )
        }
    };
    // The quiet answer is wrong only where the keychain decides: the
    // lookup got past the environment variables (which outrank the
    // keychain, and whose own errors must be shown as they are).
    let keychain_decides = match &resolved {
        Ok(r) => !matches!(
            r.source,
            sealed::IdentitySource::EnvKey | sealed::IdentitySource::EnvFile(_)
        ),
        Err(e) => e.is_keychain() || unread.is_some() && !env_is_set(),
    };
    let resolved = match unread {
        Some(reason) if keychain_decides && !run_is_quiet => {
            Err(sealed::SealedError::KeychainUnavailable { reason })
        }
        _ => resolved,
    };
    let used = resolved
        .as_ref()
        .ok()
        .map(|r| (&r.source, r.identity.to_public().to_string()));
    let width = rows.iter().map(|r| r.label.len()).max().unwrap_or(0);
    for row in &rows {
        // Source and recipient: two keychain rows share one source.
        let is_used = used.as_ref().is_some_and(|(source, recipient)| {
            row.source.as_ref() == Some(*source) && row.recipient == *recipient
        });
        let star = if is_used { "*" } else { " " };
        let note = if row.note.is_empty() {
            String::new()
        } else {
            format!("  ({})", row.note)
        };
        println!("{star} {:<width$}  {}{note}", row.label, row.recipient);
    }
    eprintln!();
    match resolved {
        Ok(_) => eprintln!("* = the identity yoink uses"),
        // The keychain item was not read. That is not a lost key.
        Err(sealed::SealedError::KeychainUnavailable { reason }) => {
            eprintln!("no star: the keychain item was not read ({reason}).");
            if run_is_quiet {
                eprintln!("{}", yoink::base::keychain::advice());
            } else {
                eprintln!(
                    "A command that uses the key, for example `yoink secrets show`, \
                     asks for permission and then uses it."
                );
            }
        }
        Err(e) => eprintln!("yoink cannot load an identity: {e}"),
    }
    Ok(())
}

fn cmd_secrets_key_remove(recipient: &str, yes: bool) -> Result<()> {
    use yoink::base::prompt::{ConfirmKind, confirm};
    let store = require_keychain()?;
    if !confirm(
        &format!(
            "delete the keychain identity for {recipient}? Without another copy, \
             secrets sealed to it cannot be decrypted."
        ),
        ConfirmKind::Destructive,
        yes,
    )? {
        anyhow::bail!("aborted");
    }
    if store.delete(recipient)? {
        eprintln!("deleted the keychain identity for {recipient}");
        Ok(())
    } else {
        anyhow::bail!("the keychain holds no identity for {recipient}")
    }
}

fn cmd_secrets_key_generate(out: Option<PathBuf>, force: bool, print: bool) -> Result<()> {
    use yoink::sealed;
    let (secret, public) = sealed::keygen();
    let recipient_block =
        format!("  secrets:\n    provider: age\n    recipients:\n      - {public}");

    if print {
        // Explicit stdout mode — operator pipes / pastes themselves.
        // Discipline: only the *secret itself* goes to stdout, so a
        // pipe like `... --print | gh secret set YOINK_AGE_KEY`
        // captures exactly the key bytes. Everything else (header,
        // recipient, follow-up instructions) goes to stderr where the
        // operator reads it without contaminating the pipe.
        eprintln!("New age identity. Save the secret somewhere — yoink won't.");
        eprintln!();
        eprintln!("Secret (private — never commit) — piped to stdout:");
        println!("{}", secret.as_str());
        eprintln!();
        eprintln!("Public recipient (add to yoink.yaml):");
        eprintln!();
        eprintln!("{recipient_block}");
        eprintln!();
        eprintln!("Suggested next steps:");
        eprintln!(
            "  • Pipe into a CI secret: `yoink secrets key generate --print | gh secret set YOINK_AGE_KEY`"
        );
        eprintln!("  • Or pipe into a password manager (`op item create … password=-`).");
        eprintln!("  • Clear your terminal scrollback when done.");
        return Ok(());
    }

    // Default: write to ~/.config/yoink/keys/<public>.key. Filename =
    // public recipient lets `load_identity` find it cheaply (and lets
    // multiple projects coexist — one identity per project, no
    // collisions). `--out` overrides the destination.
    let path = if let Some(p) = out {
        p
    } else {
        let dir = sealed::keys_dir()?;
        std::fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
        sealed::keys_dir_path_for(&public)?
    };
    if path.exists() && !force {
        return Err(anyhow::anyhow!(
            "{} already exists — pass --force to overwrite",
            path.display()
        ));
    }
    let body = format!(
        "# created: {}\n# public key: {public}\n{}\n",
        chrono_like_now(),
        secret.as_str(),
    );
    sealed::write_atomically_secret(&path, body.as_bytes())?;
    eprintln!("wrote identity to {} (mode 0600)", path.display());
    eprintln!("public recipient: {public}");
    eprintln!();
    eprintln!("Add this to yoink.yaml:");
    eprintln!();
    eprintln!("{recipient_block}");
    if path.starts_with(sealed::keys_dir().unwrap_or_default()) {
        // In the default keys dir — yoink will discover it
        // automatically next time, no env var needed.
        eprintln!();
        eprintln!("yoink will discover this key automatically when sealing/unsealing.");
    } else {
        // Project-local or operator-chosen path — they own the
        // gitignore / env-var dance.
        eprintln!();
        eprintln!("Make sure {} is gitignored, then:", path.display());
        eprintln!("  export YOINK_AGE_KEY_FILE={}", path.display());
    }
    Ok(())
}

fn cmd_secrets_edit(config: &Config) -> Result<()> {
    use std::collections::BTreeMap;
    use yoink::sealed;

    let recipients = expect_age_block(config)?;
    let path = config.sealed_path()?;

    // Decrypt the current bundle (or start with an empty template).
    let (original_bundle, plaintext) = if path.exists() {
        let bytes =
            std::fs::read(&path).with_context(|| format!("read sealed file {}", path.display()))?;
        let identity = sealed::load_identity(recipients)?;
        let pt = sealed::unseal(&bytes, &identity)?;
        let bundle = sealed::parse_dotenv(&pt)?;
        (bundle, pt)
    } else {
        (
            BTreeMap::new(),
            Zeroizing::new(String::from("# yoink secrets — KEY=value, one per line\n")),
        )
    };

    // Write dotenv sorted by key so the operator sees a stable diff.
    let initial = if original_bundle.is_empty() {
        plaintext.to_string()
    } else {
        sealed::render_dotenv(&original_bundle)
    };

    // Open editor; None means the editor exited non-zero → treat as
    // "cancelled", not an error (same UX as `git commit` / `kubectl edit`).
    let Some(edited) = open_in_editor(&initial)? else {
        eprintln!("edit cancelled");
        return Ok(());
    };

    let edited_bundle = sealed::parse_dotenv(&edited)?;

    // Diff: compute added / changed / removed key sets.
    let mut added: Vec<&str> = Vec::new();
    let mut changed: Vec<&str> = Vec::new();
    let mut removed: Vec<&str> = Vec::new();

    for (k, v) in &edited_bundle {
        match original_bundle.get(k.as_str()) {
            None => added.push(k),
            Some(orig) if orig != v => changed.push(k),
            _ => {}
        }
    }
    for k in original_bundle.keys() {
        if !edited_bundle.contains_key(k.as_str()) {
            removed.push(k);
        }
    }

    if added.is_empty() && changed.is_empty() && removed.is_empty() {
        eprintln!("no changes");
        return Ok(());
    }

    // Re-seal the full (edited) bundle and write atomically.
    let canonical = sealed::render_dotenv(&edited_bundle);
    let sealed_bytes = sealed::seal(canonical.as_bytes(), recipients)?;
    sealed::write_atomically_secret(&path, &sealed_bytes)?;

    // Print summary — key names only, never values.
    if !added.is_empty() {
        added.sort_unstable();
        eprintln!("  added:   {}", added.join(", "));
    }
    if !changed.is_empty() {
        changed.sort_unstable();
        eprintln!("  changed: {}", changed.join(", "));
    }
    if !removed.is_empty() {
        removed.sort_unstable();
        eprintln!("  removed: {}", removed.join(", "));
    }
    eprintln!(
        "sealed {} key(s) to {}",
        edited_bundle.len(),
        path.display()
    );
    Ok(())
}

fn cmd_secrets_show(config: &Config, reveal: bool) -> Result<()> {
    use yoink::config::SecretsConfig;
    use yoink::sealed;
    if reveal
        && let Some(ci_var) = detected_ci_env()
        && !is_truthy_env("YOINK_ALLOW_REVEAL_IN_CI")
    {
        // CI runners log stdout into build artifacts that get
        // shared / archived / scraped — `--reveal` printing real
        // values there is almost always a mistake. Force operators
        // to override consciously when they really mean it.
        return Err(anyhow::anyhow!(
            "refusing to print real secret values: detected CI environment (${ci_var} is set). \
             If this is intentional (you're capturing the bundle into a managed secret store, \
             not into build logs), set YOINK_ALLOW_REVEAL_IN_CI=1"
        ));
    }
    let SecretsConfig::Age { recipients, .. } = expect_secrets_provider_age(config)? else {
        unreachable!()
    };
    let path = config.sealed_path()?;
    let bytes =
        std::fs::read(&path).with_context(|| format!("read sealed file {}", path.display()))?;
    let identity = sealed::load_identity(recipients)?;
    let plaintext = sealed::unseal(&bytes, &identity)?;
    let parsed = sealed::parse_dotenv(&plaintext)?;
    for (k, v) in &parsed {
        if reveal {
            println!("{k}={}", v.as_str());
        } else {
            println!("{k}={}", mask_value(v.as_str()));
        }
    }
    Ok(())
}

fn cmd_secrets_env(config: &Config, no_export: bool, profile_name: Option<&str>) -> Result<()> {
    use yoink::config::SecretsConfig;
    use yoink::sealed;
    if let Some(ci_var) = detected_ci_env()
        && !is_truthy_env("YOINK_ALLOW_REVEAL_IN_CI")
    {
        return Err(anyhow::anyhow!(
            "refusing to print real secret values: detected CI environment (${ci_var} is set). \
             `secrets env` is meant for sourcing into a local dev shell, not CI logs. \
             If this is intentional, set YOINK_ALLOW_REVEAL_IN_CI=1"
        ));
    }
    let SecretsConfig::Age {
        recipients,
        profiles,
        ..
    } = expect_secrets_provider_age(config)?
    else {
        unreachable!()
    };
    // Resolve the profile up front so we fail before unsealing if it
    // doesn't exist — better diagnostic than "key X is missing" when
    // the operator typo'd the profile name.
    let profile = match profile_name {
        Some(name) => Some(profiles.get(name).ok_or_else(|| {
            let known = if profiles.is_empty() {
                "(none defined in secrets.profiles)".into()
            } else {
                profiles.keys().cloned().collect::<Vec<_>>().join(", ")
            };
            anyhow::anyhow!("unknown profile {name:?}; known: {known}")
        })?),
        None => None,
    };
    let path = config.sealed_path()?;
    let bytes =
        std::fs::read(&path).with_context(|| format!("read sealed file {}", path.display()))?;
    let identity = sealed::load_identity(recipients)?;
    let plaintext = sealed::unseal(&bytes, &identity)?;
    let parsed = sealed::parse_dotenv(&plaintext)?;

    // Resolve the profile against the unsealed bundle. With a
    // non-empty `include`, walk the include list (typically small —
    // O(profile keys)) and look each up in the bundle, instead of
    // walking the whole bundle and filtering. Sorted for stable
    // output order.
    let resolved: Vec<(String, &str)> = if let Some(p) = profile {
        let mut out: Vec<(String, &str)> = if p.include.is_empty() {
            parsed
                .iter()
                .map(|(k, v)| {
                    let env_name = p.rename.get(k).cloned().unwrap_or_else(|| k.clone());
                    (env_name, v.as_str())
                })
                .collect()
        } else {
            let mut acc = Vec::with_capacity(p.include.len());
            for key in &p.include {
                let value = parsed.get(key).ok_or_else(|| {
                    anyhow::anyhow!(
                        "profile {:?} references key {key:?} which is not present in the sealed bundle",
                        profile_name.unwrap_or("?")
                    )
                })?;
                let env_name = p.rename.get(key).cloned().unwrap_or_else(|| key.clone());
                acc.push((env_name, value.as_str()));
            }
            acc
        };
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out
    } else {
        parsed
            .iter()
            .map(|(k, v)| (k.clone(), v.as_str()))
            .collect()
    };

    // GitHub Actions auto-mask: when the operator's environment has
    // `GITHUB_ENV` (always true on a runner), prepend per-value
    // `::add-mask::` lines so any later log of the value gets
    // redacted. Removes the per-key copy-paste boilerplate from CI
    // workflows and makes "I forgot to mask this new key" impossible.
    let in_github_actions = std::env::var_os("GITHUB_ENV").is_some();
    if in_github_actions {
        for (_name, value) in &resolved {
            // Wrap the whole `::add-mask::<value>` payload in a
            // single-quoted shell string so the log redaction matches
            // the literal value, even if it contains shell
            // metacharacters.
            println!(
                "echo {}",
                posix_single_quote(&format!("::add-mask::{value}"))
            );
        }
    }

    if let Some(p) = profile {
        for u in &p.unset {
            println!("unset '{u}'");
        }
    }

    let prefix = if no_export { "" } else { "export " };
    for (name, value) in &resolved {
        println!("{prefix}{name}={}", posix_single_quote(value));
    }
    Ok(())
}

/// POSIX-safe single-quote escape: wrap in `'…'`, and replace each
/// embedded `'` with `'\''` (close-quote, escaped quote, reopen).
/// Passes through newlines, `$`, backticks, and backslashes literally,
/// so values round-trip into the shell exactly as sealed.
fn posix_single_quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for ch in s.chars() {
        if ch == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

#[allow(clippy::too_many_lines, clippy::items_after_statements)]
fn cmd_secrets_seal(
    config: &Config,
    input: Option<&Path>,
    as_pairs: &[String],
    out: Option<PathBuf>,
    replace: bool,
    yes: bool,
) -> Result<()> {
    use yoink::sealed;
    let recipients = expect_age_block(config)?;
    // Cap input at 10 MiB regardless of source — protects against
    // a wrong-file paste (a 5GB image) just as much as an unbounded
    // stdin stream. Real secrets bundles are kilobytes.
    const SEAL_INPUT_CAP: u64 = 10 * 1024 * 1024;
    let new_entries = if as_pairs.is_empty() {
        let plaintext = match input {
            Some(p) if p.as_os_str() != "-" => {
                use std::io::Read;
                let f = std::fs::File::open(p)
                    .with_context(|| format!("open input {}", p.display()))?;
                let mut buf = String::new();
                f.take(SEAL_INPUT_CAP + 1)
                    .read_to_string(&mut buf)
                    .with_context(|| format!("read input {}", p.display()))?;
                if buf.len() as u64 > SEAL_INPUT_CAP {
                    return Err(anyhow::anyhow!(
                        "input file {} is larger than {SEAL_INPUT_CAP} bytes — refusing to seal an oversized bundle",
                        p.display()
                    ));
                }
                buf
            }
            _ => {
                use std::io::Read;
                let mut buf = String::new();
                io::stdin()
                    .take(SEAL_INPUT_CAP + 1)
                    .read_to_string(&mut buf)?;
                if buf.len() as u64 > SEAL_INPUT_CAP {
                    return Err(anyhow::anyhow!(
                        "stdin produced more than {SEAL_INPUT_CAP} bytes — refusing to seal an oversized bundle"
                    ));
                }
                buf
            }
        };
        sealed::parse_dotenv(&plaintext)?
    } else {
        parse_as_pairs(as_pairs, SEAL_INPUT_CAP)?
    };

    let target = match out {
        Some(p) => p,
        None => config.sealed_path()?,
    };

    // Load existing bundle (if any). On the first seal — when
    // `secrets.age` doesn't exist yet — there's nothing to merge
    // with, so an empty existing map is fine.
    let existing: std::collections::BTreeMap<String, Zeroizing<String>> = if target.exists() {
        let identity = sealed::load_identity(recipients).context(
            "decrypt existing sealed bundle to merge new keys (use --replace to skip the merge \
             and wholesale-rewrite the bundle)",
        )?;
        let bytes = std::fs::read(&target)
            .with_context(|| format!("read sealed file {}", target.display()))?;
        let plaintext = sealed::unseal(&bytes, &identity)?;
        sealed::parse_dotenv(&plaintext)?
    } else {
        std::collections::BTreeMap::new()
    };

    let (final_map, summary) = if replace {
        // Wholesale-rewrite. If the rewrite would drop existing keys,
        // confirm — losing sealed values silently is the footgun this
        // change exists to prevent.
        let dropped: Vec<&String> = existing
            .keys()
            .filter(|k| !new_entries.contains_key(k.as_str()))
            .collect();
        if !dropped.is_empty() && !yes {
            eprintln!(
                "--replace will drop {} existing key(s) from {}: {}",
                dropped.len(),
                target.display(),
                dropped
                    .iter()
                    .map(|s| s.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            );
            eprint!("Proceed? [y/N] ");
            use std::io::Write;
            io::stderr().flush().ok();
            let mut answer = String::new();
            io::stdin().read_line(&mut answer)?;
            if !matches!(answer.trim(), "y" | "Y" | "yes") {
                return Err(anyhow::anyhow!("aborted"));
            }
        }
        let summary = format!(
            "wrote {} key(s) to {} (replaced; was {})",
            new_entries.len(),
            target.display(),
            existing.len()
        );
        (new_entries, summary)
    } else {
        // Merge: new entries overlay existing ones.
        let mut merged = existing.clone();
        let added: Vec<String> = new_entries
            .keys()
            .filter(|k| !existing.contains_key(k.as_str()))
            .cloned()
            .collect();
        let updated: Vec<String> = new_entries
            .keys()
            .filter(|k| existing.contains_key(k.as_str()))
            .cloned()
            .collect();
        merged.extend(new_entries);
        let summary = format!(
            "sealed {} key(s) to {} ({} added, {} updated, {} preserved; total {})",
            added.len() + updated.len(),
            target.display(),
            added.len(),
            updated.len(),
            existing.len() - updated.len(),
            merged.len(),
        );
        (merged, summary)
    };

    let canonical = sealed::render_dotenv(&final_map);
    let sealed_bytes = sealed::seal(canonical.as_bytes(), recipients)?;
    sealed::write_atomically_secret(&target, &sealed_bytes)?;
    println!("{summary}");
    Ok(())
}

/// Parse `--as KEY=value` and `--as KEY=@PATH` pairs into a sealable
/// map. Each entry is verified at parse time so a typo at the front of
/// the list doesn't get a partial seal — either every pair is valid or
/// the whole call errors.
fn parse_as_pairs(
    as_pairs: &[String],
    cap_bytes: u64,
) -> Result<std::collections::BTreeMap<String, Zeroizing<String>>> {
    let mut out = std::collections::BTreeMap::new();
    for raw in as_pairs {
        let (key, rhs) = raw.split_once('=').ok_or_else(|| {
            anyhow::anyhow!(
                "--as expects `KEY=value` or `KEY=@PATH`, got {raw:?} (no `=` separator)"
            )
        })?;
        let key = key.trim();
        if key.is_empty() {
            return Err(anyhow::anyhow!(
                "--as got an empty KEY in {raw:?}; expected `KEY=value` or `KEY=@PATH`"
            ));
        }
        let value = if let Some(path_str) = rhs.strip_prefix('@') {
            use std::io::Read;
            let path = Path::new(path_str);
            let f = std::fs::File::open(path)
                .with_context(|| format!("--as {key}=@{path_str}: open"))?;
            let mut buf = String::new();
            f.take(cap_bytes + 1)
                .read_to_string(&mut buf)
                .with_context(|| format!("--as {key}=@{path_str}: read"))?;
            if buf.len() as u64 > cap_bytes {
                return Err(anyhow::anyhow!(
                    "--as {key}=@{path_str}: file is larger than {cap_bytes} bytes"
                ));
            }
            buf
        } else {
            rhs.to_string()
        };
        if out.insert(key.to_string(), Zeroizing::new(value)).is_some() {
            return Err(anyhow::anyhow!(
                "--as {key}=… given more than once; pass each KEY at most once"
            ));
        }
    }
    Ok(out)
}

fn cmd_secrets_rotate(config: &Config) -> Result<()> {
    use yoink::sealed;

    let current_recipients = expect_age_block(config)?;
    let path = config.sealed_path()?;
    if !path.exists() {
        return Err(anyhow::anyhow!(
            "{} doesn't exist — nothing to rotate. `yoink secrets edit` to create it first",
            path.display()
        ));
    }

    // Decrypt with the current identity before generating the new key.
    let bytes =
        std::fs::read(&path).with_context(|| format!("read sealed file {}", path.display()))?;
    let identity = sealed::load_identity(current_recipients)?;
    let plaintext = sealed::unseal(&bytes, &identity)?;
    let parsed = sealed::parse_dotenv(&plaintext)?;
    let canonical = sealed::render_dotenv(&parsed);

    // Generate the new identity. The secret never lands on disk.
    let (new_secret, new_public) = sealed::keygen();

    // Re-seal under [current recipients ∪ new_public].
    let mut next: Vec<String> = current_recipients.clone();
    if !next.iter().any(|r| r == &new_public) {
        next.push(new_public.clone());
    }
    let resealed = sealed::seal(canonical.as_bytes(), &next)?;
    sealed::write_atomically_secret(&path, &resealed)?;

    eprintln!(
        "re-sealed {} key(s) to {} ({} recipients)",
        parsed.len(),
        path.display(),
        next.len()
    );
    eprintln!();
    eprintln!("New CI identity (paste into GitHub Actions secret YOINK_AGE_KEY):");
    eprintln!();
    // The secret itself is the only stdout output — designed to pipe
    // into a CI secret store (`… --print | gh secret set YOINK_AGE_KEY`).
    println!("{}", new_secret.as_str());
    eprintln!();
    eprintln!("New public recipient (add to yoink.yaml under `secrets.recipients:`):");
    eprintln!();
    eprintln!("  - {new_public}");
    eprintln!();
    eprintln!("Next steps:");
    eprintln!("  1. Add the new recipient to yoink.yaml. This command did not change");
    eprintln!("     yoink.yaml. Until you add it, the next `yoink secrets edit` or");
    eprintln!("     `yoink secrets seal` re-seals without the new recipient.");
    eprintln!("  2. Update the YOINK_AGE_KEY GitHub secret to the value above.");
    eprintln!("  3. Once CI is happily decrypting with the new key, remove the OLD");
    eprintln!("     recipient from yoink.yaml and run `yoink secrets seal < /dev/null`");
    eprintln!("     to drop it from the sealed file.");
    Ok(())
}

fn expect_secrets_provider_age(config: &Config) -> Result<&yoink::config::SecretsConfig> {
    use yoink::config::SecretsConfig;
    match config.secrets.as_ref() {
        Some(s @ SecretsConfig::Age { .. }) => Ok(s),
        Some(SecretsConfig::Command { .. }) => Err(anyhow::anyhow!(
            "yoink.yaml configures `provider: command` — `yoink secrets` only manages age-sealed files. \
             To rotate values in your external secret store, use that store's CLI directly."
        )),
        None => Err(anyhow::anyhow!(
            "no `secrets:` block in yoink.yaml — add `secrets: {{ provider: age, recipients: [...] }}` first (see `yoink secrets key generate`)"
        )),
    }
}

fn expect_age_block(config: &Config) -> Result<&Vec<String>> {
    use yoink::config::SecretsConfig;
    let SecretsConfig::Age { recipients, .. } = expect_secrets_provider_age(config)? else {
        unreachable!()
    };
    if recipients.is_empty() {
        return Err(anyhow::anyhow!(
            "no `secrets.recipients:` configured — add at least one age public key (`age1...`) to yoink.yaml"
        ));
    }
    Ok(recipients)
}

/// Open `initial` content in `$EDITOR` (falling back to `$VISUAL`,
/// then `nano`, then `vi`) and return the edited text.
///
/// Returns `Ok(Some(text))` on success, `Ok(None)` when the editor
/// exits non-zero (user cancelled — same semantics as `git commit`
/// and `kubectl edit`). Use `?` to propagate spawn/IO errors.
///
/// Before the temp file is removed, its contents are overwritten with
/// NUL bytes so the plaintext secrets can't be recovered from disk via
/// forensic tools, even on filesystems that don't immediately reclaim
/// pages.
fn open_in_editor(initial: &str) -> Result<Option<String>> {
    let editor = std::env::var("EDITOR")
        .or_else(|_| std::env::var("VISUAL"))
        .unwrap_or_else(|_| "nano".to_string());
    // `$EDITOR` commonly carries flags (`code --wait`, `nvim --noplugin`,
    // `emacsclient -nw`). Treat the whole string as a shell-style cmd
    // by splitting on ASCII whitespace; the first token is the program
    // and the rest are forwarded as args before the scratch path.
    let mut tokens = editor.split_ascii_whitespace();
    let program = tokens
        .next()
        .ok_or_else(|| anyhow::anyhow!("EDITOR/VISUAL is empty"))?;
    let editor_args: Vec<&str> = tokens.collect();

    // tempfile::NamedTempFile gives us:
    //   - randomized filename (no PID-predictable path another user
    //     on the box could pre-create as a symlink)
    //   - RAII cleanup, so the plaintext is removed even if a panic
    //     unwinds past the explicit drop below
    //   - O_EXCL semantics under the hood
    let mut scratch = yoink::sealed::secret_tempfile_builder(Some(0o600))
        .suffix(".env")
        .prefix("yoink-secrets-")
        .tempfile()
        .context("create scratch file")?;
    {
        use std::io::Write as _;
        scratch
            .as_file_mut()
            .write_all(initial.as_bytes())
            .with_context(|| format!("write {}", scratch.path().display()))?;
    }

    let status = std::process::Command::new(program)
        .args(&editor_args)
        .arg(scratch.path())
        .status()
        .with_context(|| format!("launch editor {editor:?}"))?;

    if !status.success() {
        // Secure-wipe before RAII drop so plaintext can't be recovered
        // from disk after cancellation either.
        secure_wipe_tempfile(&mut scratch);
        return Ok(None);
    }

    let edited = std::fs::read_to_string(scratch.path())
        .with_context(|| format!("read edited file {}", scratch.path().display()))?;

    // Overwrite with zeros before the file is unlinked. This is a
    // best-effort defence: modern SSDs and memory-mapped filesystems
    // don't guarantee physical erasure, but it raises the bar for a
    // simple data-recovery pass on a shared or cloud host.
    secure_wipe_tempfile(&mut scratch);
    // Drop runs unlink(2); explicit `close()` would let us surface a
    // cleanup error but we'd rather not fail the seal on a tmpfs hiccup.
    drop(scratch);
    Ok(Some(edited))
}

/// Overwrite a `NamedTempFile`'s contents with NUL bytes so the
/// plaintext doesn't survive as slack space after the file is deleted.
/// Errors are swallowed — a wipe failure must not prevent the caller
/// from completing its primary operation or cleaning up.
fn secure_wipe_tempfile(f: &mut tempfile::NamedTempFile) {
    use std::io::{Seek, SeekFrom, Write as _};
    // Use a fixed-size zero chunk and repeat writes to avoid a u64→usize
    // truncation on 32-bit targets (secret files are small in practice,
    // but the cast would be unsound on platforms where usize < u64).
    const CHUNK: usize = 4096;
    // Obtain file length; bail silently on any error.
    let Ok(meta) = f.as_file().metadata() else {
        return;
    };
    let file_len = meta.len();
    if file_len == 0 {
        return;
    }
    let zeros = [0u8; CHUNK];
    let file = f.as_file_mut();
    let _ = file.seek(SeekFrom::Start(0));
    let mut remaining = file_len;
    while remaining > 0 {
        // Safe: min(remaining, CHUNK as u64) ≤ CHUNK which fits in usize.
        let n = usize::try_from(remaining.min(CHUNK as u64)).unwrap_or(CHUNK);
        if file.write_all(&zeros[..n]).is_err() {
            break;
        }
        remaining -= n as u64;
    }
    let _ = file.flush();
}

fn mask_value(s: &str) -> String {
    let visible: usize = if s.len() <= 4 { 0 } else { 2 };
    let prefix: String = s.chars().take(visible).collect();
    let masked = "•".repeat(s.chars().count().saturating_sub(visible).min(16));
    format!("{prefix}{masked}")
}

/// Returns the name of the first CI-environment env var that is set,
/// or None for an interactive shell. The CI=1 convention is set by
/// most providers but not all (some only set their own per-product
/// var); checking the union catches more cases.
fn detected_ci_env() -> Option<&'static str> {
    const CI_ENV_VARS: &[&str] = &[
        "CI",
        "GITHUB_ACTIONS",
        "GITLAB_CI",
        "CIRCLECI",
        "BUILDKITE",
        "TRAVIS",
        "TF_BUILD", // Azure Pipelines
        "TEAMCITY_VERSION",
        "BITBUCKET_BUILD_NUMBER",
        "DRONE",
        "JENKINS_URL",
    ];
    CI_ENV_VARS
        .iter()
        .copied()
        .find(|name| std::env::var_os(name).is_some())
}

/// Strict truthy parse for guard-override env vars. `"1"`, `"true"`,
/// `"yes"`, `"on"` (case-insensitive) flip; everything else — empty
/// string, `"0"`, `"false"`, `"no"`, `"off"`, unset — does not. Avoids
/// the trap where a misconfigured workflow sets the override to an
/// empty value (e.g. `FOO: ${{ secrets.MISSING }}`) and silently
/// bypasses the guard.
fn is_truthy_env(name: &str) -> bool {
    let Some(raw) = std::env::var_os(name) else {
        return false;
    };
    let s = raw.to_string_lossy();
    matches!(
        s.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    )
}

fn chrono_like_now() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or_default();
    format!("unix={secs}")
}

#[cfg(test)]
mod tests {
    use super::{
        Cli, Command, GitFallbackFailure, PfPorts, check_git_fallback, history_entries,
        history_text, parse_as_pairs, parse_pf_port_arg, parse_tag_overrides_with,
    };

    fn history_container(
        name: &str,
        state: &str,
        hash: &str,
        tag: &str,
        created: i64,
    ) -> yoink::docker_ops::ContainerInfo {
        yoink::docker_ops::ContainerInfo {
            host: "h1".into(),
            name: name.into(),
            image: format!("registry.example.com/api:{tag}"),
            state: state.into(),
            status_text: String::new(),
            created_unix: Some(created),
            yoink_service: Some("api".into()),
            yoink_version: None,
            yoink_spec_hash: Some(hash.into()),
            yoink_deployed_by: Some("ci".into()),
            yoink_deployed_at: None,
            networks: Vec::new(),
            other_labels: std::collections::BTreeMap::new(),
        }
    }

    /// `yoink history` shows the tag that `rollback --to` matches (from
    /// the image reference when the container has no `yoink.version`
    /// label) and which generations are rollback targets.
    #[test]
    fn history_shows_tags_and_rollback_targets() {
        let rows = history_entries(
            "h1",
            true,
            vec![
                history_container("api-1", "exited", "s1", "v1", 100),
                history_container("api-2", "exited", "s2", "v2", 200),
                history_container("api-3", "running", "s3", "v3", 300),
                history_container("api-4", "exited", "s4", "v4", 400),
            ],
        );
        let text = history_text(&rows).unwrap();
        let lines: Vec<Vec<&str>> = text
            .lines()
            .map(|l| l.split_whitespace().collect())
            .collect();
        assert_eq!(
            lines[0][..6],
            [
                "host",
                "container",
                "version",
                "state",
                "rollback",
                "deployed-by"
            ]
        );
        let cols: Vec<(&str, &str, &str)> = lines[1..].iter().map(|l| (l[1], l[2], l[4])).collect();
        assert_eq!(
            cols,
            [
                ("api-1", "v1", "retained"),
                ("api-2", "v2", "previous"),
                ("api-3", "v3", "current"),
                ("api-4", "v4", "-"),
            ]
        );
    }

    /// A container without the label and with a bare image ID has no
    /// tag: `yoink history` shows `?`, not the hex of the ID.
    #[test]
    fn history_shows_no_tag_for_a_bare_image_id() {
        let mut c = history_container("api-1", "exited", "s1", "v1", 100);
        c.image = "sha256:0123456789abcdef".into();
        let running = history_container("api-2", "running", "s2", "v2", 200);
        let rows = history_entries("h1", true, vec![c, running]);
        assert_eq!(rows[0].tag, "?");
        assert_eq!(rows[0].rollback, None);
    }

    /// A host that is not in the `hosts:` of the service has no
    /// rollback targets in `yoink history`.
    #[test]
    fn history_marks_no_target_on_a_host_outside_the_fleet() {
        let rows = history_entries(
            "h1",
            false,
            vec![
                history_container("api-1", "exited", "s1", "v1", 100),
                history_container("api-2", "running", "s2", "v2", 200),
            ],
        );
        let marks: Vec<Option<&str>> = rows.iter().map(|r| r.rollback).collect();
        assert_eq!(marks, [None, None]);
    }

    #[test]
    fn rollback_parses_all_hosts() {
        use clap::Parser as _;
        let cli = Cli::try_parse_from([
            "yoink",
            "rollback",
            "-s",
            "api",
            "--to",
            "v1",
            "--all-hosts",
        ])
        .unwrap();
        assert!(matches!(
            cli.command,
            Command::Rollback {
                all_hosts: true,
                ..
            }
        ));
    }

    #[test]
    fn rollback_to_requires_a_service() {
        use clap::Parser as _;
        assert!(Cli::try_parse_from(["yoink", "rollback", "--to", "v1"]).is_err());
        let cli = Cli::try_parse_from(["yoink", "rollback", "-s", "api", "--to", "v1"]).unwrap();
        assert!(matches!(
            cli.command,
            Command::Rollback { ref to, .. } if to.as_deref() == Some("v1")
        ));
    }

    #[test]
    fn prune_keep_accepts_zero_to_twenty() {
        use clap::Parser as _;
        for (arg, ok) in [("0", true), ("20", true), ("21", false), ("-1", false)] {
            let parsed = Cli::try_parse_from(["yoink", "prune", "--keep", arg]);
            assert_eq!(parsed.is_ok(), ok, "--keep {arg}");
        }
        let cli = Cli::try_parse_from(["yoink", "prune"]).unwrap();
        assert!(matches!(cli.command, Command::Prune { keep: None, .. }));
    }

    /// A bare `yoink pf worker 80` passed 80 as LOCAL to the host port
    /// pick, so a binding on host port 80 won over the documented
    /// default (IPv4 first, then the lowest port). Only a LOCAL that the
    /// operator wrote picks the host port. The tunnel still binds
    /// local port 80 for the bare form.
    #[test]
    fn bare_pf_port_does_not_pick_the_host_port() {
        let ports = |local, written_local, container| PfPorts {
            local,
            written_local,
            container,
        };
        assert_eq!(parse_pf_port_arg("80").unwrap(), ports(Some(80), None, 80));
        assert_eq!(
            parse_pf_port_arg("18081:80").unwrap(),
            ports(Some(18081), Some(18081), 80)
        );
        assert_eq!(
            parse_pf_port_arg("0:80").unwrap(),
            ports(Some(0), Some(0), 80)
        );
        assert!(parse_pf_port_arg("x:80").is_err());

        let cfg = yoink::config::Config::parse_str(
            "hosts: [{ address: h, user: u }]\nservices:\n  - name: worker\n    image: w\n    \
             tag: v1\n    run: { port: 80, publish: [\"[::1]:80:80\", \"127.0.0.1:18080:80\"] }\n",
        )
        .unwrap();
        let pick = |arg| {
            let p = parse_pf_port_arg(arg).unwrap();
            let ep = yoink::features::pf::resolve_endpoint(
                &cfg.services[0],
                p.container,
                p.written_local,
            )
            .unwrap();
            (ep.host_ip, ep.host_port)
        };
        assert_eq!(pick("80"), ("127.0.0.1".into(), 18080));
        assert_eq!(pick("80:80"), ("::1".into(), 80));
    }

    /// `import --keychain` deletes a key file only when nothing is lost:
    /// yoink will find the key in the keychain, and no variable or
    /// second identity still depends on the file.
    #[test]
    fn import_keeps_the_file_unless_deleting_is_safe() {
        use super::import_keeps_file;
        use std::path::Path;
        let file = Path::new("/tmp/yoink-test-does-not-exist.key");
        assert!(import_keeps_file(file, 0, None, true).is_none());
        // A second identity in the file.
        assert!(
            import_keeps_file(file, 1, None, true)
                .unwrap()
                .contains("more identity")
        );
        // YOINK_AGE_KEY_FILE points at the file.
        assert!(
            import_keeps_file(file, 0, Some(" /tmp/yoink-test-does-not-exist.key "), true)
                .unwrap()
                .contains("YOINK_AGE_KEY_FILE")
        );
        assert!(import_keeps_file(file, 0, Some("/tmp/other.key"), true).is_none());
        // The recipient is not in a loaded config.
        assert!(
            import_keeps_file(file, 0, None, false)
                .unwrap()
                .contains("recipients")
        );
    }

    /// `lock release --host x` built the Docker client before it
    /// checked the host. With a host that has `ssh_key_secret:`, that
    /// loads the secrets bundle first, so a mistyped host got a secrets
    /// error (or a keychain prompt) instead of the unknown-host error.
    /// The sealed file here does not exist, so a bundle load fails.
    #[tokio::test]
    async fn lock_release_checks_the_host_before_it_builds_the_client() {
        let cfg = yoink::config::Config::parse_str(
            "hosts:\n  - { address: web-1, user: root, ssh_key_secret: DEPLOY_KEY }\n\
             secrets:\n  provider: age\n  file: lock-test-does-not-exist.age\n  \
             recipients: [age1lvc8nwnhjruuaagj99nj3zp0djh7m7tvqs055yfl8mjcahxuvu4sn954gy]\n\
             services: []\n",
        )
        .unwrap();
        let release = |yes| super::LockAction::Release {
            host: Some("web-9".into()),
            yes,
        };
        for yes in [true, false] {
            let msg = format!(
                "{:#}",
                super::cmd_lock(&cfg, release(yes)).await.unwrap_err()
            );
            assert!(msg.contains("unknown --host \"web-9\""), "got: {msg}");
        }
        // Without --yes, the command stops before it builds the client.
        let release = super::LockAction::Release {
            host: Some("web-1".into()),
            yes: false,
        };
        let msg = format!("{:#}", super::cmd_lock(&cfg, release).await.unwrap_err());
        assert_eq!(msg, "aborted");
    }

    fn tag_test_services() -> Vec<yoink::config::ServiceConfig> {
        yoink::config::Config::parse_str(
            r#"
hosts:
  - { address: h, user: u }
services:
  - name: redis
    image: redis
    tag: "7"
    run: { port: 6379, healthcheck_path: / }
  - name: api
    image: ghcr.io/me/api
    run: { port: 8080, healthcheck_path: / }
  - name: web
    image: ghcr.io/me/web
    build: { context: . }
    run: { port: 3000, healthcheck_path: / }
"#,
        )
        .unwrap()
        .services
    }

    /// Run the parse and the fallback check the way `yoink up` does,
    /// with the git lookup failing with `why`.
    fn up_with_failed_git(
        filter: &[&str],
        why: GitFallbackFailure,
        build: bool,
    ) -> anyhow::Result<()> {
        let services = tag_test_services();
        let filter: Vec<String> = filter.iter().map(ToString::to_string).collect();
        let (out, failure) = parse_tag_overrides_with(&[], &filter, &services, || Err(why))?;
        assert!(out.is_empty(), "a failed lookup must not add overrides");
        check_git_fallback(
            services.iter().filter(|s| filter.contains(&s.name)),
            &out,
            failure.as_ref(),
            build,
            true,
        )
    }

    #[test]
    fn dirty_tree_explains_the_git_fallback() {
        let err = up_with_failed_git(&["redis", "api"], GitFallbackFailure::Dirty, false)
            .unwrap_err()
            .to_string();
        assert_eq!(
            err,
            "service \"api\" has no `tag:` in config and no `--tag` was given. \
             With `--service`, yoink falls back to the git commit SHA, but only \
             from a clean working tree, and this tree has uncommitted changes. \
             Pass `--tag api=<tag>`, commit or stash your changes, or pass \
             `--here` to use the SHA of the current commit (`--here` does not \
             look at uncommitted changes)."
        );
    }

    #[test]
    fn git_failure_explains_the_fallback_without_suggesting_here() {
        let why = GitFallbackFailure::Git("fatal: not a git repository".into());
        let err = up_with_failed_git(&["api"], why, false)
            .unwrap_err()
            .to_string();
        assert!(err.contains("service \"api\""), "got: {err}");
        assert!(err.contains("fatal: not a git repository"), "got: {err}");
        assert!(err.contains("`--tag api=<tag>`"), "got: {err}");
        // `--here` needs the same git SHA, so it is not a way out.
        assert!(!err.contains("--here"), "got: {err}");
    }

    #[test]
    fn allow_dirty_explains_the_fallback_is_off() {
        let err = up_with_failed_git(&["api"], GitFallbackFailure::AllowDirty, false)
            .unwrap_err()
            .to_string();
        assert!(err.contains("`--allow-dirty` turns that fallback off"));
        assert!(err.contains("`--tag api=<tag>`"), "got: {err}");
        assert!(err.contains("`--here`"), "got: {err}");
    }

    #[test]
    fn failed_git_lookup_is_harmless_when_build_supplies_the_tag() {
        // `up --build`: `web` has a `build:` block and gets a
        // content-digest tag after the build, so nothing is missing.
        up_with_failed_git(&["web"], GitFallbackFailure::Dirty, true).unwrap();
        // Without `--build` the same service does need the fallback.
        let err = up_with_failed_git(&["web"], GitFallbackFailure::Dirty, false)
            .unwrap_err()
            .to_string();
        assert!(err.contains("service \"web\""), "got: {err}");
        // `--build` does not help a service without a `build:` block.
        let err = up_with_failed_git(&["web", "api"], GitFallbackFailure::Dirty, true)
            .unwrap_err()
            .to_string();
        assert!(err.contains("service \"api\""), "got: {err}");
    }

    #[test]
    fn build_command_message_does_not_suggest_here() {
        let services = tag_test_services();
        let filter = ["web".to_string()];
        let (out, failure) =
            parse_tag_overrides_with(&[], &filter, &services, || Err(GitFallbackFailure::Dirty))
                .unwrap();
        let web = services.iter().find(|s| s.name == "web").unwrap();
        let err = check_git_fallback([web], &out, failure.as_ref(), false, false)
            .unwrap_err()
            .to_string();
        assert!(err.contains("commit or stash your changes."), "got: {err}");
        assert!(!err.contains("--here"), "got: {err}");
    }

    #[test]
    fn no_service_filter_keeps_the_plain_no_tag_error() {
        let services = tag_test_services();
        let (out, failure) = parse_tag_overrides_with(&[], &[], &services, || {
            panic!("git must not be consulted without --service")
        })
        .unwrap();
        assert!(out.is_empty());
        assert_eq!(failure, None);
        check_git_fallback(&services, &out, failure.as_ref(), false, true).unwrap();
        let api = services.iter().find(|s| s.name == "api").unwrap();
        let err = yoink::features::build::resolve_service_tag(api, &out)
            .unwrap_err()
            .to_string();
        assert_eq!(
            err,
            "service \"api\" has no `tag:` set and no `--tag api=…` override"
        );
    }

    #[test]
    fn service_filter_git_fallback_does_not_shadow_config_tag() {
        let services = tag_test_services();
        let filter = ["redis".to_string(), "api".to_string()];
        let (out, failure) =
            parse_tag_overrides_with(&[], &filter, &services, || Ok("abc1234".into())).unwrap();
        assert_eq!(failure, None);
        // `redis` pins `tag: "7"` in the config; the implicit git SHA
        // must not override it.
        assert_eq!(out.get("redis"), None);
        // `api` has no config tag, so it still gets the fallback.
        assert_eq!(out.get("api").map(String::as_str), Some("abc1234"));
    }

    #[test]
    fn git_is_not_consulted_when_every_selected_service_is_pinned() {
        let services = tag_test_services();
        let filter = ["redis".to_string()];
        let (out, failure) = parse_tag_overrides_with(&[], &filter, &services, || {
            panic!("git must not be consulted when nothing needs the fallback")
        })
        .unwrap();
        assert!(out.is_empty());
        assert_eq!(failure, None);
    }

    #[test]
    fn explicit_bare_tag_still_overrides_config_tag() {
        let services = tag_test_services();
        let filter = ["redis".to_string()];
        let (out, _) = parse_tag_overrides_with(&["8".to_string()], &filter, &services, || {
            panic!("git must not be consulted when --tag is given")
        })
        .unwrap();
        assert_eq!(out.get("redis").map(String::as_str), Some("8"));
    }

    #[test]
    fn as_pair_literal_value() {
        let m = parse_as_pairs(&["FOO=bar".into()], 1024).unwrap();
        assert_eq!(m.get("FOO").map(|z| z.as_str()), Some("bar"));
    }

    #[test]
    fn as_pair_value_can_contain_equals_and_at() {
        let m = parse_as_pairs(&["URL=http://x.example.com/a=1".into()], 1024).unwrap();
        assert_eq!(
            m.get("URL").map(|z| z.as_str()),
            Some("http://x.example.com/a=1")
        );
    }

    #[test]
    fn as_pair_at_path_reads_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("body");
        std::fs::write(&path, "multi\nline\nvalue").unwrap();
        let arg = format!("KEY=@{}", path.display());
        let m = parse_as_pairs(&[arg], 1024).unwrap();
        assert_eq!(m.get("KEY").map(|z| z.as_str()), Some("multi\nline\nvalue"));
    }

    #[test]
    fn as_pair_missing_separator_errors() {
        let err = parse_as_pairs(&["NO_EQUALS".into()], 1024).unwrap_err();
        assert!(format!("{err:#}").contains("--as expects"));
    }

    #[test]
    fn as_pair_empty_key_errors() {
        let err = parse_as_pairs(&["=value".into()], 1024).unwrap_err();
        assert!(format!("{err:#}").contains("empty KEY"));
    }

    #[test]
    fn as_pair_duplicate_key_errors() {
        let err = parse_as_pairs(&["K=a".into(), "K=b".into()], 1024).unwrap_err();
        assert!(format!("{err:#}").contains("more than once"));
    }

    #[test]
    fn as_pair_at_path_respects_cap() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("big");
        std::fs::write(&path, vec![b'x'; 100]).unwrap();
        let arg = format!("KEY=@{}", path.display());
        let err = parse_as_pairs(&[arg], 50).unwrap_err();
        assert!(format!("{err:#}").contains("larger than"));
    }

    /// A project dir whose `yoink.yaml` includes `hosts/*.yaml`, the
    /// shape `yoink hosts add` writes fragments for.
    fn hosts_add_project() -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("yoink.yaml");
        std::fs::write(&config_path, "include: [hosts/*.yaml]\nservices: []\n").unwrap();
        (dir, config_path)
    }

    fn hosts_add(
        config_path: &std::path::Path,
        address: &str,
        port: Option<u16>,
        name: &str,
    ) -> anyhow::Result<()> {
        super::cmd_hosts_add(
            config_path.to_path_buf(),
            Some(address),
            port,
            None,
            "root",
            None,
            Some(name),
            std::path::Path::new("hosts"),
        )
    }

    #[test]
    fn hosts_add_splits_port_out_of_address() {
        let (dir, config_path) = hosts_add_project();
        hosts_add(&config_path, "100.122.184.6:2200", None, "sshoddur-1").unwrap();
        let body = std::fs::read_to_string(dir.path().join("hosts/sshoddur-1.yaml")).unwrap();
        assert!(body.contains("  - address: 100.122.184.6\n"), "{body}");
        assert!(body.contains("    port: 2200\n"), "{body}");
        let cfg = yoink::config::Config::load_from_path(&config_path).unwrap();
        assert_eq!(cfg.hosts[0].address, "100.122.184.6");
        assert_eq!(cfg.hosts[0].port, Some(2200));
    }

    #[test]
    fn hosts_add_port_flag_writes_port() {
        let (dir, config_path) = hosts_add_project();
        hosts_add(&config_path, "prod-eu-1", Some(2200), "prod").unwrap();
        let body = std::fs::read_to_string(dir.path().join("hosts/prod.yaml")).unwrap();
        assert!(body.contains("  - address: prod-eu-1\n"), "{body}");
        assert!(body.contains("    port: 2200\n"), "{body}");
    }

    #[test]
    fn hosts_add_without_port_writes_no_port_line() {
        let (dir, config_path) = hosts_add_project();
        hosts_add(&config_path, "prod-eu-1", None, "prod").unwrap();
        let body = std::fs::read_to_string(dir.path().join("hosts/prod.yaml")).unwrap();
        assert!(!body.contains("port:"), "{body}");
    }

    #[test]
    fn hosts_add_bracketed_ipv6_with_port() {
        let (_dir, config_path) = hosts_add_project();
        hosts_add(&config_path, "[2001:db8::1]:2200", None, "v6").unwrap();
        let cfg = yoink::config::Config::load_from_path(&config_path).unwrap();
        assert_eq!(cfg.hosts[0].address, "2001:db8::1");
        assert_eq!(cfg.hosts[0].port, Some(2200));
    }

    #[test]
    fn hosts_add_bare_ipv6_keeps_whole_address() {
        let (_dir, config_path) = hosts_add_project();
        hosts_add(&config_path, "2001:db8::22", None, "v6").unwrap();
        let cfg = yoink::config::Config::load_from_path(&config_path).unwrap();
        assert_eq!(cfg.hosts[0].address, "2001:db8::22");
        assert_eq!(cfg.hosts[0].port, None);
    }

    #[test]
    fn hosts_add_rejects_conflicting_ports() {
        let (dir, config_path) = hosts_add_project();
        let err = hosts_add(&config_path, "prod-eu-1:2200", Some(2222), "prod").unwrap_err();
        assert!(format!("{err}").contains("conflicts"), "{err}");
        assert!(!dir.path().join("hosts/prod.yaml").exists());
        // The same port given twice is fine.
        hosts_add(&config_path, "prod-eu-1:2200", Some(2200), "prod").unwrap();
    }

    /// A failed prefetch used to return before the run-end events. The
    /// audit log then had a `RunStarted` with no `LockReleased` and no
    /// `RunFinished`, and the `run_failed` webhook never fired.
    #[tokio::test]
    async fn up_prefetch_failure_still_emits_run_end_events() {
        use yoink::docker_ops::{DockerError, FakeDockerOps};
        use yoink::features::audit::{AuditEventKind, AuditSink, MemorySink};

        let config = yoink::config::Config::parse_str(
            "hosts:\n  - { address: h1, user: root }\nservices:\n  - name: api\n    image: img\n    tag: v1\n    run: {}\n",
        )
        .unwrap();
        let fake = FakeDockerOps::new();
        fake.push_pull_image(Err(DockerError::Invalid("pull denied".into())));
        let ops: std::sync::Arc<dyn yoink::docker_ops::DockerOps> = std::sync::Arc::new(fake);
        let host_sink = std::sync::Arc::new(MemorySink::new());
        let operator_sink = std::sync::Arc::new(MemorySink::new());
        let tag_overrides = std::collections::BTreeMap::new();

        let err = super::run_locked_up(
            ops,
            super::LockedUp {
                config: &config,
                tag_overrides: &tag_overrides,
                services_filter: None,
                bundle: None,
                prefetch: true,
                rebuild_proxy: false,
                options: yoink::deploy::ReconcileOptions::default(),
            },
            Vec::new(),
            host_sink.clone() as std::sync::Arc<dyn AuditSink>,
            operator_sink.clone() as std::sync::Arc<dyn AuditSink>,
        )
        .await
        .unwrap_err();

        assert!(
            format!("{err:#}").contains("prefetch images"),
            "got {err:#}"
        );
        let host_events = host_sink.events().await;
        assert!(
            host_events
                .iter()
                .any(|e| e.host == "h1" && matches!(e.kind, AuditEventKind::LockReleased)),
            "no LockReleased: {host_events:?}"
        );
        let operator_events = operator_sink.events().await;
        assert!(
            operator_events.iter().any(|e| matches!(
                &e.kind,
                AuditEventKind::RunFinished { ok: false, error: Some(msg), .. }
                    if msg.contains("pull denied")
            )),
            "no failed RunFinished: {operator_events:?}"
        );
    }
}
