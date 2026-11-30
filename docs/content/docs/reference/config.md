---
title: Configuration
description: The complete yoink.yaml schema with every field, its type, and its default.
weight: 5
---

The canonical source of the `yoink.yaml` schema is [`yoink/src/config/`](https://github.com/oddur/yoink/tree/main/yoink/src/config).

## Top level

| Field | Type | Default | Notes |
|---|---|---|---|
| `slug` | string | unset | One short line that the TUI shows as a banner in its top chrome. It marks the environment, for example `"PRODUCTION — TREAD CAREFULLY"`. |
| `hosts` | list of [Host](#host) | `[]` | Deploy targets. Config load accepts an empty list. A command that connects to a host needs a minimum of one entry. |
| `deploy` | [Deploy](#deploy) | `networks: [yoink]`, `keep_generations: 1` | Defaults that apply across services (networks, stopped generations that `yoink prune` keeps). |
| `secrets` | [Secrets](#secrets) | unset | Secret provider config. Required if a service uses `secrets:` or `env_from_secrets:`. |
| `registries` | list of [Registry](#registry) | `[]` | Image-pull credentials for more than one registry. Mutually exclusive with `registry`. |
| `registry` | [Registry](#registry) | unset | Image-pull credentials for one registry. Not necessary when yoink builds every service locally, or when all pulls come from public registries. |
| `proxy` | [Proxy](#proxy) | unset | Bundled Caddy reverse proxy. A service with `domain:` enables it. |
| `services` | list of [Service](#service) | `[]` | Services to deploy, inline or in fragments that `include:` loads. |
| `hooks` | [Hooks](#hooks) | `{}` | Top-level hooks that do not belong to one service: `pre_deploy:` and `post_deploy:`. |
| `webhooks` | list of [Webhook](#webhooks) | `[]` | Outbound HTTP notifications on run-level events. The computer that runs yoink sends them, best-effort. |
| `include` | list of glob | `[]` | Glob paths, relative to the config file, of the fragments to merge. See [Includes](#includes). |

## Host

Each host has exactly one of `address:` and `address_secret:`. Config load rejects a host that has neither field or both fields.

| Field | Type | Notes |
|---|---|---|
| `address` | string | Hostname or IP. Any value that your local SSH client accepts: a raw IP, a DNS name, a `~/.ssh/config` alias, or a tailnet hostname. |
| `address_secret` | string (optional) | Name of the sealed-secret entry that holds the address (IP or hostname). yoink resolves it at config-load time, after the bundle decrypts. It is for a sensitive address in a public repo, for example a public IP behind Cloudflare. |
| `user` | string | SSH user. Must be in the `docker` group on the host (or be `root`). |
| `port` | integer (optional) | SSH port, 1 to 65535. If unset, yoink passes no port and your SSH client selects it (22, or a `Port` line in `~/.ssh/config`). The port applies to every SSH connection that yoink makes to this host. Config load rejects a port in `address` (`address: host:2200`). yoink ignores `port` for `address: local`. |
| `ssh_key_secret` | string (optional) | Name of the sealed-secret entry that holds a PEM SSH private key. yoink decrypts the key into a per-process tempfile (mode `0o600`). yoink uses it for the docker daemon connection and the pre-flight ssh probe of this host. The deploy key can thus ship in the repo, encrypted in `secrets.age`, and your `ssh-agent` does not need it. |

```yaml
hosts:
  - { address: prod-eu-1, user: deploy }
  - { address: prod-us-1, user: deploy }

  # Deploy-key-in-repo flavour (for fresh VPS hosts without
  # ssh-agent already configured for them):
  - address: 1.2.3.4
    user: root
    ssh_key_secret: PROD_HOST_SSH_KEY

  # Address-in-repo-too flavour: the IP lives in `secrets.age`,
  # never in the committed yaml. Resolved at deploy time.
  - address_secret: DOCS_HOST_IP
    user: deploy
    ssh_key_secret: DOCS_DEPLOY_SSH_KEY
```

`yoink hosts add --address-secret <KEY> --user <USER> --name <NAME>` writes a host fragment with a sealed address. `--name` is required, because no literal address exists to make the fragment filename from.

## Deploy

| Field | Type | Default | Notes |
|---|---|---|---|
| `networks` | list of string | `[yoink]` | Declared docker networks, with a minimum of one entry. Services attach to them with `services[].networks:`. yoink creates each network that does not exist. The name `yoink-proxy-admin` is reserved for the proxy admin API, and config load rejects it. |
| `keep_generations` | integer, 0 to 20 | `1` | The number of rollback tags of each service that `yoink prune` keeps on each host, newest first. A generation is the set of containers with the same `yoink.spec_hash`. For each kept tag, yoink keeps the newest stopped generation with that tag and all of its containers. The running tag is not a rollback tag. These generations are the targets of `yoink rollback` and `yoink rollback --to`. With `0`, `yoink prune` removes all stopped containers. `yoink prune --keep <N>` overrides this value. See [Deploy mechanics](/docs/reference/deploy-mechanics#yoink-prune-rules). |
| `strategy` | `parallel` or `rolling` | not set | Deprecated. yoink does not read this field. When it is set, config load shows a warning. Remove it from the config. A later release removes the field. |
| `on_failure` | `halt` or `continue` | not set | Deprecated. yoink does not read this field. When it is set, config load shows a warning. Remove it from the config. A later release removes the field. |

## Secrets

The `provider:` field selects one of two providers.

### `provider: age` (default, batteries-included)

One sealed dotenv file sits in the repo next to `yoink.yaml`. At deploy time, yoink decrypts the file with your age **identity** (the private half of the keypair). [Identity resolution](/docs/reference/secrets#identity-resolution) gives the order in which yoink looks for the identity.

| Field | Type | Default | Notes |
|---|---|---|---|
| `provider` | string | required | `age` |
| `recipients` | list of string | `[]` | Public age **recipients** (`age1...`), one for each principal that must decrypt. yoink seals new writes against every entry. Decryption needs only one matching identity. Config load rejects an empty list. |
| `file` | string | `secrets.age` | Path of the sealed file, relative to the directory of the config file. yoink rejects `..` and absolute paths. |
| `profiles` | map of [SecretsProfile](#secretsprofile) | `{}` | Named env-shape recipes for downstream consumers (Terraform state-backend creds, provider tokens, CI shell exports). `yoink secrets env --profile <NAME>`, `hooks.pre_deploy[].secrets_profile` and `hooks.post_deploy[].secrets_profile` use them. See [Secrets profiles](#secrets-profiles). |

[Sealed secrets (age)](/docs/explanation/secrets#sealed-secrets-age) explains the recipient and identity model.

`yoink secrets key generate` writes a new identity to `~/.config/yoink/keys/<recipient>.key` (mode 0600). It prints the matching recipient (`age1…`), which goes into `recipients:`.

- `--out PATH` writes the identity to a specific file at mode 0600 instead.
- `--print` sends the identity to stdout, for a pipe into a CI secret store (`… --print | gh secret set YOINK_AGE_KEY`).

`yoink secrets key public` prints the recipient of the identity that yoink resolves. The output shows if the key in your shell is the key that `yoink.yaml` expects.

#### Secrets profiles

A profile names the env shape that one downstream tool expects. One profile drives a shell (Taskfile, CI workflow) and a yoink pre-deploy hook. The `bundle-key → env-var-name` mapping is thus in one place, next to the bundle.

##### `SecretsProfile`

| Field | Type | Default | Notes |
|---|---|---|---|
| `include` | list of string | `[]` | Allowlist of the bundle keys that this consumer uses. An empty list means every key in the bundle. If a listed key is not in the bundle, resolution stops with an error. |
| `rename` | map of string→string | `{}` | `bundle_key → env_var_name`. yoink applies the renames after `include`. Keys that are not in the map keep their name. Targets must match `[A-Za-z_][A-Za-z0-9_]*`. Lowercase is permitted for `TF_VAR_<varname>`. |
| `unset` | list of string | `[]` | Env vars that the importing shell clears before the exports arrive. For example, it clears a `B2_ENDPOINT` that a devbox `init_hook` leaked. Config load rejects a container hook that references a profile with `unset`, because a new container has no parent env to clear. |

Profile names must match `[a-z0-9-]+` (lowercase letters, digits, hyphens).

```yaml
secrets:
  provider: age
  recipients: [age1…]
  profiles:
    terraform-cloudflare:
      include: [CLOUDFLARE_API_TOKEN,
                TFSTATE_B2_KEY_ID, TFSTATE_B2_APPLICATION_KEY]
      rename:
        TFSTATE_B2_KEY_ID:          AWS_ACCESS_KEY_ID
        TFSTATE_B2_APPLICATION_KEY: AWS_SECRET_ACCESS_KEY
      unset: [B2_ENDPOINT, B2_BUCKET_NAME]
```

The profile in a Taskfile:

```yaml
env:
  YOINK_TF:
    sh: cd ../../deploy-prod && yoink secrets env --profile terraform-cloudflare
tasks:
  tf:plan:
    cmds:
      - eval "$YOINK_TF" && terraform plan
```

The profile in a subprocess pre-deploy hook:

```yaml
hooks:
  pre_deploy:
    - name: cloudflare-tf-apply
      working_dir: ../terraform/cloudflare
      cmd: ["sh", "-c",
            "terraform init -input=false && terraform apply -auto-approve"]
      secrets_profile: terraform-cloudflare
```

On a subprocess hook, yoink calls `Command::env_remove` for each `unset:` entry of the profile. [Run Terraform from a hook](/docs/how-to/terraform-from-hooks) gives the full procedure.

When `GITHUB_ENV` is set, `yoink secrets env` puts one `echo '::add-mask::<value>'` line for each revealed value before the exports. A new key in the profile thus needs no mask line in the CI workflow.

### `provider: command` (bring-your-own-tool)

yoink runs the configured command and reads a secrets bundle (dotenv or JSON) from stdout. Any external manager with a CLI connects this way: Doppler, 1Password, HashiCorp Vault, AWS Secrets Manager, Infisical, Bitwarden.

| Field | Type | Default | Notes |
|---|---|---|---|
| `provider` | string | required | `command` |
| `command` | list of string | required | Argv to spawn. The first element is the binary. No shell interprets the command. Pipes need the form `["sh", "-c", "..."]`. |
| `format` | string | `auto` | `auto` looks at the first non-whitespace byte (`{` → JSON, else dotenv). `dotenv` and `json` force the parser. |

```yaml
secrets:
  provider: command
  command: ["doppler", "secrets", "download", "--no-file", "--format", "env"]
```

[`provider: command`](/docs/reference/secrets#provider-command) gives the run rules and the bundle formats. The [secrets guide](/docs/explanation/secrets) has the config for each tool.

## Registry

| Field | Type | Notes |
|---|---|---|
| `server` | string | Registry hostname (for example `ghcr.io`). |
| `username_secret` | string | Name of the secret in your provider that holds the username. |
| `password_secret` | string | Name of the secret that holds the token or password. |

yoink resolves these secrets at deploy time. It passes them as `X-Registry-Auth` on each pull of an image from `server`. A pull from another registry is anonymous. As a result, a public image such as the default proxy image `caddy:2` still pulls.

To pull from more than one private registry, use the `registries:` list. Each pull uses the entry whose `server` hosts the image. Config load rejects a config that sets `registry:` and `registries:`, and a list that names one registry two times.

```yaml
registries:
  - { server: ghcr.io, username_secret: GHCR_USERNAME, password_secret: GHCR_TOKEN }
  - { server: quay.io, username_secret: QUAY_USERNAME, password_secret: QUAY_TOKEN }
```

## Proxy

The [proxy guide](/docs/explanation/proxy) explains how the bundled Caddy reverse proxy operates.

| Field | Type | Default | Notes |
|---|---|---|---|
| `enabled` | bool | `true` when a service has `domain:` | Forces the proxy on or off. For example, `true` when only `global_handlers:` configures the routes. |
| `email` | string | unset | Registration email for Let's Encrypt. **Required when a service uses `tls: auto`.** Not used when `proxy.tls:` is set. |
| `image` | string | `caddy:2` | Pre-built caddy image that yoink pulls from a registry. Mutually exclusive with `xcaddy:`. |
| `xcaddy` | [Xcaddy](#xcaddy) | unset | Compiles a custom caddy with plugins on each proxy host. Mutually exclusive with `image:`. |
| `cert_volume` | string | `yoink_caddy_data` | Named volume for ACME state and certs. If you remove the volume, Caddy requests new certs, and Let's Encrypt has strict rate limits. Config load rejects `yoink_caddy_config`: that volume holds the admin socket. |
| `bind` | string | unset (all interfaces) | Host IP that `:80` and `:443` bind to. For example, a Tailscale IP makes the proxy reachable only over the tailnet. Put an IPv6 address in brackets, for example `"[::1]"`. Config load rejects a value that is not an IP address, and an IPv6 address without brackets. The admin relay always publishes its port on `127.0.0.1`. |
| `tls` | [ProxyTls](#proxytls) | unset | Proxy-level TLS. Every routed service inherits this cert (and the optional mTLS) by default. When the field is set, ACME is off. |
| `config_extra` | string (JSON) | unset | Top-level Caddy JSON object. yoink deep-merges it into the rendered config before `/load`. It is for global Caddy config that has no typed field: `trusted_proxies`, `storage`, plugin app blocks. |
| `global_handlers` | list of string (JSON) | `[]` | Caddy handlers or routes that run for every request before a per-service route matches. It is for proxy-wide concerns: CrowdSec bouncer, Coraza WAF, fleet-wide rate limiting. |
| `global_handlers_after` | list of string (JSON) | `[]` | Same shape as `global_handlers:`, but the chain runs after the per-service routes match. It is for concerns that need the upstream response (response headers, access-log shaping). |

### Xcaddy

`xcaddy` builds a custom caddy on each proxy host, with no registry. The local tag is `yoink-caddy:<hash>`, where the hash covers the build inputs. Later `up` runs skip the build until an input changes.

| Field | Type | Default | Notes |
|---|---|---|---|
| `plugins` | list of string | required (non-empty) | One entry for each caddy module: a bare module path or a pinned one (`module@version`), as in `xcaddy build --with`. yoink sorts the entries before it hashes and renders them. |
| `caddy_version` | string | xcaddy's latest tagged release | Caddy git tag to compile (for example `v2.8.4`). yoink passes the value verbatim to `xcaddy build`. |
| `base_image` | string | `caddy:2` | Runtime image. An override is necessary only to pin a specific caddy patch version. |
| `builder_image` | string | `caddy:2-builder` | Build stage (contains xcaddy and the Go toolchain). A pin to `caddy:<v>-builder` also pins the xcaddy CLI. |
| `env` | map of string | `{}` | Env vars for the build stage, set before `xcaddy build` runs. For example `GOPRIVATE` or `GOPROXY` for private Go modules. |
| `replace` | list of string | `[]` | yoink forwards these as `xcaddy build --replace` entries. For example, an entry builds a fork of a plugin. |

### ProxyTls

When `proxy.tls:` is set, every routed service uses this cert by default, and yoink emits a `:80 → :443` redirect. The per-service fields `tls_cert_secret:` and `tls_key_secret:` override the cert for one service.

| Field | Type | Default | Notes |
|---|---|---|---|
| `cert_secret` | string | required | Sealed-secret name that holds the PEM cert (full chain). |
| `key_secret` | string | required | Sealed-secret name that holds the PEM private key. |
| `client_auth` | [ClientAuth](#clientauth) | unset | Optional mTLS (for example Cloudflare origin-pull). |

### ClientAuth

| Field | Type | Default | Notes |
|---|---|---|---|
| `mode` | enum | `require_and_verify` | `request` / `require` / `verify_if_given` / `require_and_verify`. The default is the strictest mode. |
| `trust_pool_secret` | string | required | Sealed-secret name that holds the PEM CA bundle that signs the accepted client certs. |

## Service

| Field | Type | Default | Notes |
|---|---|---|---|
| `name` | string | required | The DNS alias of the service on each of its networks, and the start of each container name. Unique in the config, also when you ignore case: DNS names are not case-sensitive. A name that contains a dot is not an alias, because it would hide the public hostname on the network. Config load shows a warning. Set `network_aliases` to give such a service an alias. The alias resolves to each running replica, also to a replica that has not passed its healthcheck yet and to a replica that drains. A peer must retry, or reach a routed service through its `domain`. The proxy routes only to healthy replicas, by container name. |
| `image` | string | required | Image reference, without the tag. |
| `tag` | string | unset | Literal tag. See [Tag overrides at deploy time](#tag-overrides-at-deploy-time). |
| `build` | [Build](#build) | unset | Local-build config. Required for the `--build` flow. |
| `hosts` | list of string | all hosts | Restricts the hosts that run this service. The strings match `hosts[].address`. With an empty list, yoink deploys nothing for the service and runs none of its hooks. |
| `depends_on` | list of string | `[]` | Names of other services. A topological sort of these names gives the wave order. Must be a DAG. |
| `networks` | list of string | every network in `deploy.networks` | Docker networks to attach. Each one must be declared in `deploy.networks`. Config load rejects an empty list. The default does not include the proxy networks: a service with `domain:` also joins `yoink-ingress`, and only the admin relay joins `yoink-proxy-admin`. Config load rejects `yoink-proxy-admin` in this list. |
| `secrets` | list of string | `[]` | Secret names. Each secret becomes an env var of the same name. |
| `env_from_secrets` | map of string | `{}` | `ENV_VAR_NAME: SECRET_NAME`. Exposes a secret under a different env name. |
| `env` | map of string | `{}` | Plain env vars. **Do not put secrets here.** |
| `labels` | map of string | `{}` | Extra docker labels. |
| `description` | string | unset | yoink writes it to the container as `org.opencontainers.image.description`. The TUI shows it. |
| `pre_deploy` | list of [Hook](#hook) | `[]` | One-shot hooks that run before yoink starts the new containers of this service. See [Hooks](#hooks). |
| `post_deploy` | list of [Hook](#hook) | `[]` | One-shot hooks that run after the swap of this service is complete on all of its hosts. A failure fails the run but does not roll back. See [Hooks](#hooks). |
| `domain` | string \| list of string | unset | One or more hostnames that the bundled proxy routes to this service. The field enables the proxy. Requires `run.port`. See the [proxy guide](/docs/explanation/proxy). |
| `path_prefix` | string | unset | Matches this path glob in addition to `domain:`, so that many services can share a hostname. yoink puts routes with a path constraint before the catch-all routes. |
| `tls` | enum | `auto` (when `domain:` set) | `auto` = ACME with Let's Encrypt. `off` = HTTP only. `cert` = inline cert from sealed secrets (with `tls_cert_secret:` and `tls_key_secret:`). |
| `tls_cert_secret` | string | unset | Sealed-secret name that holds the PEM cert. Required when `tls: cert` and `proxy.tls:` is unset. Without it, the service uses the cert of `proxy.tls:`. |
| `tls_key_secret` | string | unset | Sealed-secret name that holds the PEM private key. Set it together with `tls_cert_secret`. |
| `upstream_h2c` | bool | `false` | The proxy connects to the backend over HTTP/2 cleartext. Required for native gRPC backends (Tonic, grpc-go, grpc-java). |
| `compression` | bool | `false` | Emits `encode gzip zstd`. Has no effect behind a CDN. |
| `canonical_domain` | string | unset | One of the `domain:` entries. yoink sends a 308 redirect from every other entry to it (apex and www patterns). |
| `hsts` | bool | `true` for TLS sites | Emits `Strict-Transport-Security: max-age=31536000; includeSubDomains`. |
| `maintenance_page` | string | unset | Path of an HTML file that the proxy serves with status 503 while `yoink maintenance on` is in effect for the service. The path is relative to the directory of `yoink.yaml`, also in an `include:` fragment. Config load reads the file, and stops with an error if the file does not exist, is not UTF-8, or is larger than 256 KiB. Requires `domain:`. Caddy replaces placeholders such as `{http.request.host}` in the page. Unset: a built-in page. See [Put a site in maintenance](/docs/how-to/maintenance-mode). |
| `caddy_extra_json` | string (JSON) | unset | Raw Caddy handler JSON that yoink merges into the route. yoink wraps routes in `subroute`. See the [snippets cookbook](/docs/explanation/proxy#snippets-cookbook). |
| `caddy_extra_caddyfile` | string (Caddyfile) | unset | The same as `caddy_extra_json:`, but in Caddyfile syntax. yoink runs `caddy adapt` at render time, which needs docker on your computer. Mutually exclusive with `caddy_extra_json:`. |
| `run` | [Run](#run) | required | Runtime config (port, replicas, healthcheck, run options). |

## Build

| Field | Type | Default | Notes |
|---|---|---|---|
| `context` | string | `.` | Build context, relative to the config file. |
| `dockerfile` | string | `Dockerfile` | Dockerfile path, relative to the context. |
| `target` | string | unset | Multi-stage build target. |
| `args` | map of string | `{}` | `--build-arg KEY=VALUE` pairs. |
| `extra_args` | list of string | `[]` | Raw extra args that yoink passes to the build command. |

## Run

| Field | Type | Default | Notes |
|---|---|---|---|
| `port` | u16 | unset | Container port for the HTTP or TCP probe and for proxy routes. Required when `healthcheck_path:` or `domain:` is set. Without a port, and without `healthcheck_cmd` or `healthcheck`, yoink skips the probe. |
| `healthcheck_path` | string | unset | HTTP path for the probe. The proxy also uses this path for its active health check (default `/`). If `healthcheck_cmd` or `healthcheck` is set, the path sets only the proxy health check, and the command or Docker health is the deploy probe. If this field, `healthcheck_cmd`, and `healthcheck` are unset, yoink does a TCP-connect probe on `port`. `healthcheck_path: null` is the same as unset. |
| `healthcheck_cmd` | list of string | unset | Command that yoink runs in the new container with `docker exec`. Exit code 0 is healthy. The list is the exec form: yoink does not use a shell. For a shell, write `["sh", "-c", "..."]`. The command runs as the container user (`options.user`), and the image must contain the program. yoink runs the command again with a backoff until it exits 0 or `healthcheck_timeout` elapses. Exit code 127 (not found) fails the probe at once. Exit code 126 (not executable) fails the probe at once if the output contains "permission denied". Two results of 126 or 127 in a row also fail the probe, because a third run gets the same result. When this field is set, no HTTP or TCP probe runs, and `port` is not necessary. Config load rejects an empty list. |
| `healthcheck` | enum | unset | `docker`: yoink waits until the Docker health status of the new container is `healthy`. The status comes from the `HEALTHCHECK` of the image. If the container runs and the status is `unhealthy`, the probe fails at once. While the container restarts, yoink waits, because Docker can keep the status `unhealthy` from before the restart. A container without a `HEALTHCHECK` fails the probe. When this field is set, no HTTP, TCP, or command probe runs, and `port` is not necessary. |
| `healthcheck_timeout` | duration | `60s` | The time that yoink waits for the probe of the new container to pass. yoink stops one run of `healthcheck_cmd` after 10 seconds, or earlier at this limit. A stopped run is a failed attempt, and yoink runs the command again. |
| `replicas` | u32 | `1` | Number of containers on each host. A value ≥2 enables the rolling swap. |
| `drain_timeout` | duration | `15s` | Grace period before SIGKILL on the old container. |
| `entrypoint` | list of string | image default | Overrides `ENTRYPOINT`. |
| `cmd` | list of string | image default | Overrides `CMD`. |
| `publish` | list of string | `[]` | Host port mappings (`"80:80"`, `"443:443/udp"`). To bind to one host IP, put the IP first: `"127.0.0.1:8080:80"`. Put an IPv6 address in brackets, as Docker does: `"[::1]:8080:80"`. Config load rejects a host IP that is not an IP address, and an IPv6 address without brackets. |
| `binds` | list of string | `[]` | Host bind mounts (`"src:dst"` or `"src:dst:mode"`). With no third field, the mode is `:ro`. A third field must contain `ro` or `rw`. Config load rejects a third field that is empty (`src:dst:`) or that has only other options (for example `src:dst:Z`). To keep an option, put the mode in front of it: `ro,Z` or `rw,Z`. yoink hashes each bind as you write it. When you add `ro` or `rw` to an existing bind, the spec hash changes, so yoink redeploys that service one time on the next `yoink up`. Config load rejects a host path in the volume `yoink_caddy_config`, that is, a path that contains `/volumes/yoink_caddy_config`. Config load accepts a host directory that contains the Docker volumes, with a warning: the Docker volumes directory `/var/lib/docker/volumes` or a parent of it (for example `/var/lib/docker` or `/`), and a directory that ends in `/docker/volumes`. A process in such a container that runs as root can reach the admin socket of the proxy. yoink does not follow symbolic links. |
| `volumes` | list of string | `[]` | Named docker volumes. The volume `yoink_caddy_config` is reserved for the proxy admin socket. Config load rejects it here and in `binds`. |
| `files` | list of string | `[]` | Files that yoink uploads to the host and mounts read-only (`"local_path:container_path[:ro]"`). `:ro` is optional. Validation rejects `rw` in the last field (`:rw`, `:rw,Z`) and an empty last field (`local:dst:`). yoink hashes the content into `spec_hash`, so an edit triggers a redeploy. yoink mounts an entry with options and no mode (`./app.conf:/etc/app.conf:Z`) as `ro,Z`. The spec hash does not change for this, so a running container keeps its old mount until it redeploys. To apply the new mount now, run `yoink up --force`. The files go to `~/.local/state/yoink/files/` of the SSH user on the host, so no root access is necessary. For data that the container must write, use `binds` or `volumes`. |
| `options` | [RunOptions](#runoptions) | hardened defaults | Resource limits and security flags. |

Set `healthcheck_cmd` or `healthcheck`, not the two. Config load rejects the two together. You can set `healthcheck_path` with each of them. The deploy probe is then the command or the Docker health status. The proxy sends its active health check to `healthcheck_path`. If you remove `healthcheck_path`, the proxy health check goes to `/`. The probe fields are not in the spec hash. A change of a probe field thus does not recreate a running container. The new probe runs at the next deploy of the service.

When a command probe fails, the error shows the last exit code and the last 10 lines of the output. For `healthcheck: docker`, the error shows the last check that Docker ran. Docker runs the first check after the `--interval` of the `HEALTHCHECK` (default `30s`), so set `healthcheck_timeout` to a longer time than the interval.

```yaml
services:
  # A worker has no port. The command probe is its deploy gate.
  - name: worker
    image: ghcr.io/acme/worker
    run:
      healthcheck_cmd: ["sh", "-c", "test -f /tmp/worker-ready"]
      healthcheck_timeout: 90s

  # pg_isready exits 0 when the server accepts connections. Use -h 127.0.0.1:
  # during the first start, the image runs a temporary server on the Unix socket only.
  - name: postgres
    image: postgres
    tag: "18-alpine"
    run:
      port: 5432
      healthcheck_cmd: ["pg_isready", "-h", "127.0.0.1", "-U", "postgres"]

  # The image has a HEALTHCHECK. yoink waits for Docker to report it healthy.
  - name: search
    image: ghcr.io/acme/search
    run:
      healthcheck: docker
      healthcheck_timeout: 120s
```

## RunOptions

The defaults are a hardened profile. Each service can override them.

| Field | Type | Default | Notes |
|---|---|---|---|
| `memory` | string | unset | Memory limit (`"512Mi"`, `"1Gi"`). The minimum is 6 MiB (`"6m"`), because Docker rejects a smaller limit. `"0"` means no limit. Validation rejects a negative value. |
| `cpus` | string | unset | CPU limit in cores of CPU time (`"1.5"` = 1.5 cores). |
| `pids_limit` | integer | `1024` | Limit against fork bombs. |
| `cap_drop` | list of string | `["ALL"]` | Linux capabilities that the container loses. |
| `cap_add` | list of string | `[]` | Capabilities that the container gets back, for example `NET_BIND_SERVICE` for Caddy. |
| `security_opt` | list of string | `["no-new-privileges:true"]` | Docker security options. |
| `read_only` | bool | `true` | Read-only rootfs. `tmpfs:` adds writable scratch space. |
| `init` | bool | `true` | Runs tini as PID 1 (zombie reaping and correct SIGTERM). |
| `tmpfs` | map of string | `{}` | `mount_path: "size=N,mode=NNNN"`. yoink applies `noexec,nosuid,nodev` automatically. |
| `restart` | enum | `unless-stopped` | Docker restart policy: `no`, `always`, `unless-stopped`, or `on-failure`. Write `'no'` with quotes, because YAML reads a bare `no` as a boolean. |
| `user` | string | `"65534:65534"` (nobody) | UID/GID. The default is non-root. `"0:0"` is for images that need root. A specific value (`"1000:1000"`, `"redis"`) is for images with pre-baked file ownership. |
| `network_aliases` | list of string | `[]` | Extra DNS aliases on the attached networks, in addition to the service `name` and the container name. For example, a legacy hostname. Like the service `name`, an alias resolves to each running replica, also to a replica that is not healthy yet or that drains. Config load rejects `yoink-proxy-admin-relay` and the name of a different service in any case, also `yoink-proxy`. |
| `devices` | list of string | `[]` | Host devices to expose. Each entry is `<host-path>[:<container-path>[:<perms>]]` (the `--device` syntax of docker). `<perms>` is a combination of `r`, `w`, `m`, and the default is `rwm`. An entry bind-mounts the device file and adds it to the cgroup `devices.allow` list. Only the listed devices become accessible, which is narrower than `--privileged`. Examples: `/dev/nvidia*` (GPU), `/dev/dri` (Intel/AMD VAAPI), `/dev/ttyUSB*` (USB serial), `/dev/fuse` (with `cap_add: [SYS_ADMIN]`), `/dev/snd` (audio). |

[Security defaults](/docs/explanation/security) explains the reasons for these defaults.

## Hooks

Hooks are in four places. Each hook runs one time for each `up`, not one time for each host or replica.

| Place | When it runs |
|---|---|
| Top-level `hooks.pre_deploy:` | Before any service wave starts. It is for cluster-wide concerns that do not belong to one service. |
| Per-service `services[].pre_deploy:` | After yoink pulls the image and creates the new containers of that service, before yoink starts them. A database migration thus completes before the new api container starts. |
| Per-service `services[].post_deploy:` | After the swap of that service is complete on all of its hosts: the new replicas passed their healthcheck, Caddy routes to them (for a service with `domain:`), and the old replicas are stopped. For a service with `domain:`, yoink pushes the Caddy config again before the hooks, from the containers that run now. |
| Top-level `hooks.post_deploy:` | After every wave and the final Caddy push succeeded, before yoink releases the deploy locks and sends `RunFinished` and the run-end webhooks. |

```yaml
hooks:
  pre_deploy:
    - name: cluster-bootstrap
      image: my/bootstrap-tool
      tag: v1
  post_deploy:
    - name: announce
      cmd: ["./scripts/announce.sh"]   # gets YOINK_DEPLOYED, for example "api=a1b2c3d"

services:
  - name: api
    image: ghcr.io/acme/api
    domain: api.example.com
    run: { port: 8080, healthcheck_path: /health }
    post_deploy:
      - name: smoke
        image: ghcr.io/acme/api
        tag: { service: api }          # the tag that this run deploys
        cmd: ["bin/smoke", "https://api.example.com"]
```

The four places use the same [Hook](#hook) entry shape. The hooks of one list run in order, and the first failure stops the list.

- A pre-deploy failure stops the deploy before the swap, and the old container stays live.
- A post-deploy failure occurs after the swap. yoink does not roll back, and the new version stays live. The run fails: `yoink up` exits non-zero, `RunFinished` has `ok: false`, and the `run_failed` webhooks fire. The services in later waves do not deploy, and the top-level post-deploy hooks do not run. yoink still sends the final Caddy push of the run.

The hooks of a service run only when the run starts new replicas of the service. A service at spec, or a service that only has extra containers to stop, runs no hooks. `--force` makes each selected service deploy, so its hooks run. The top-level hooks run on each `up`, also when no service changed, and also with `--service`. `yoink up --dry-run` lists the hooks that the run starts.

A post-deploy hook gets these env vars. The `env:` and the secrets of the hook replace a var of the same name. A pre-deploy hook does not get them.

| Var | Set on | Value |
|---|---|---|
| `YOINK_SERVICE` | `services[].post_deploy` | The name of the service. |
| `YOINK_TAG` | `services[].post_deploy` | The tag that the run deployed for the service. |
| `YOINK_DEPLOYED` | `hooks.post_deploy` | `<service>=<tag>` for each service that got new replicas in the run, separated by spaces, in wave order. Empty when no service changed. |

Write these vars as `$YOINK_TAG`, without braces. yoink replaces each `${NAME}` in the config file with the env var of the same name when it loads the config, before the hook runs (see [Environment-variable substitution](#environment-variable-substitution)). `${YOINK_TAG}` thus stops the config load when the var is not set in your shell, and gets the value from your shell when it is set.

```yaml
services:
  - name: api
    post_deploy:
      - name: smoke
        cmd: ["sh", "-c", "curl -fsS https://api.example.com/version | grep -F \"$YOINK_TAG\""]
```

A pre-deploy and a post-deploy container hook with the same name in the same place use the same container name. They run one after the other, never at the same time.

## Hook

The presence of `image:` selects one of two flavors:

- **Container hook** (`image:` and `tag:` set): yoink pulls the image and runs `cmd:` in docker on the first host in `hosts:`. With `tag: { service: <name> }`, yoink uses the image when it is on the host already, and pulls it only when it is not. Thus the hook can use the image of a `build:` service or of `yoink up --no-registry`. With a literal tag, yoink pulls the image each time. A hook of a service runs on the first host in the top-level `hosts:` list that the service runs on. All container hooks join the first network in `deploy.networks`. A container hook has the Docker default capabilities. It is for pinned tool images, or for isolation from your filesystem.
- **Subprocess hook** (no `image:`, no `tag:`): yoink runs `cmd[0]` directly on your computer (or on the CI runner). The hook inherits the parent env. Its output goes to the terminal. In the TUI, yoink shows each line of the output in the job log instead, and the hook gets an empty stdin. It is for tools that are already on PATH, for example `terraform`, `dbmate`, `alembic`, `gcloud`. See [Run Terraform from a hook](/docs/how-to/terraform-from-hooks).

| Field | Type | Default | Notes |
|---|---|---|---|
| `name` | string | required | Hook identifier. It appears in logs, in the audit events, and in the name of the hook container. In a `post_deploy` list, config load rejects an empty name and a name that is in the list two times. In a `services[].pre_deploy` list, config load gives a warning for them. |
| `image` | string | unset | Container hook only. Usually the same image as the runtime service. |
| `tag` | string \| `{service: <name>}` | unset | Container hook only. A literal tag, or `{service: api}` to use the tag that yoink resolves for the service `api`. Required when `image:` is set. Rejected when `image:` is not set. |
| `entrypoint` | list of string | image default | Container hook only. Overrides `ENTRYPOINT`. |
| `cmd` | list of string | image default | Container: overrides `CMD`. Subprocess: required. `cmd[0]` is the binary and the other elements are args. |
| `working_dir` | string (path) | directory of `yoink.yaml` | Subprocess hook only. yoink resolves it relative to the directory of `yoink.yaml`. |
| `env` | map of string | `{}` | Plain env vars. |
| `secrets` | list of string | `[]` | Secret names. Each secret becomes an env var of the same name. |
| `env_from_secrets` | map of string | `{}` | `ENV_NAME: SECRET_NAME` mapping. |
| `secrets_profile` | string | unset | Name of a profile in `secrets.profiles`, for `hooks.pre_deploy` and `hooks.post_deploy` entries. Config load rejects it on a `services[].post_deploy` entry. On a `services[].pre_deploy` entry, yoink ignores it and config load gives a warning. The `include` of the profile joins `secrets`, and its `rename` joins `env_from_secrets`. `unset:` applies only on subprocess hooks. See [Secrets profiles](#secrets-profiles). |

Config load rejects a hook that cannot run as the config says: `image:` without `tag:`, `tag:` without `image:`, an empty `image:`, a `tag:` of an unknown service, or a subprocess hook without `cmd:`. This applies to all hook lists. A key that the flavor of the hook does not use (`working_dir:` on a container hook, `entrypoint:` on a subprocess hook) is an error in `hooks.pre_deploy`, `hooks.post_deploy` and `services[].post_deploy`. In `services[].pre_deploy`, it gives a warning, and yoink ignores the key.

## Webhooks

yoink sends webhooks on `RunStarted` and `RunFinished`, from the computer that runs `yoink up`, not from each host. Webhooks are best-effort: a failure never stops the deploy. Each call records a `WebhookFired` audit event, and its `ok` field holds the outcome. [Notify chat / paging / observability on deploy](/docs/how-to/notify-on-deploy) has receiver examples (ntfy, Slack, Grafana).

```yaml
webhooks:
  - name: slack-deploys
    url: "https://hooks.slack.com/${secret:SLACK_WEBHOOK_PATH}"
    on: [run_succeeded, run_failed]
    headers:
      Content-Type: application/json
    body: '{ "text": "{{ command }} {{ services | join(\", \") }}{% if error %} — {{ error }}{% endif %}" }'
```

| Field | Type | Default | Notes |
|---|---|---|---|
| `name` | string | required | Unique in the `webhooks:` list. Appears in `WebhookFired.name`. |
| `url` | string | required | Templated. Must resolve to `http(s)://…` after the `${secret:NAME}` substitution. |
| `on` | list of trigger | required | Subset of `run_started`, `run_succeeded`, `run_failed`. A minimum of one entry is required. |
| `method` | `GET` \| `POST` \| `PUT` | `POST` |  |
| `timeout` | duration | `10s` | `humantime` syntax. |
| `headers` | map of string | `{}` | Each value is templated. |
| `body` | string | unset | Templated. Not necessary for GET-style receivers. |

Templating runs in two passes for each field:

1. The literal `${secret:NAME}` substitution from the sealed bundle.
2. minijinja rendering with `UndefinedBehavior::Strict`.

The template variables are `event`, `ok`, `command`, `services`, `deploy_id`, `actor`, `host`, `git_sha`, `yoink_version`, `error`, `ts`. [Webhooks: Template context](/docs/reference/webhooks#template-context) describes each one.

## Tag overrides at deploy time

`yoink up` resolves the tag of each selected service in this order:

1. `--tag <name>=<value>`.
2. A bare `--tag <value>`, which applies to every selected service.
3. `tag:` in the service config.
4. With `--service` and no `--tag`: the git short SHA, for each selected service that has no `tag:`. This rule needs a clean working tree and does not apply with `--allow-dirty`.

`--here` applies the git short SHA to every selected service, also over a config `tag:`. `--here` does not look for uncommitted changes.

```sh
yoink up --tag api=$(git rev-parse HEAD) --tag web=$(git rev-parse HEAD)
```

On a hook, `tag: { service: api }` resolves to the tag that yoink deploys for the service `api`. A `pre_deploy` migration or a `post_deploy` smoke test thus uses the exact image that yoink deploys.

## Includes

yoink resolves `include:` globs relative to the directory of the config file and parses each matched file as a fragment. A fragment can contain only `services:`, `hosts:`, `hooks.pre_deploy:`, and `hooks.post_deploy:`. yoink appends these lists to the lists of the entry config. All other top-level fields (`deploy`, `secrets`, `registry`, `registries`, `proxy`, `slug`) belong only in the entry config.

```yaml
# yoink.prod.yaml
hosts: [...]
deploy: { networks: [...] }
include:
  - services/prod/*.yaml
```

```yaml
# services/prod/api.yaml
services:
  - name: api
    image: ghcr.io/you/api
    # ...
```

## Environment-variable substitution

At config-load time, before YAML parsing, yoink substitutes each `${VAR}` reference against the process environment. This applies to `yoink.yaml` and to each fragment that `include:` loads.

```yaml
hosts:
  - address: ${HOST_IP}
    user: root
services:
  - name: hello
    domain:
      - ${HOST_IP}.nip.io
```

The command for this config is `HOST_IP=1.2.3.4 yoink up …`. Substitution is for values that are not known before the run, for example the IP of a throwaway host or of a preview environment.

Rules:

- yoink recognizes only the `${NAME}` form. Bare `$NAME` and lone `$` characters pass through unchanged.
- `NAME` must match `[A-Za-z_][A-Za-z0-9_]*`. Any other reference (`${HOST-IP}`, `${1BAD}`, an unterminated `${`) gives an error with a snippet of the bad reference.
- A missing variable is an error, not an empty substitution.
- The POSIX `${NAME:-default}` form supplies a fallback when `NAME` is unset. It is for commands that parse the full config but do not use the value. An example is `yoink secrets seal` against a config that references `${HOST_IP}`.
- Substitution is for routing parameters (host IPs, hostnames, port numbers). Credentials belong in `secrets:`.

## See also

- [CLI reference](/docs/reference/cli): every subcommand and flag.
- [Examples](/docs/reference/examples): three complete annotated `yoink.yaml` files (hobby, polyglot, production).
- [Glossary](/docs/reference/glossary): definitions of the terms on this page.
- [Secrets resolution and bundle formats](/docs/reference/secrets): identity lookup order and the rules for `provider: command`.
