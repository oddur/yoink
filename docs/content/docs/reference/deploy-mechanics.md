---
title: Deploy mechanics
description: The inputs of spec_hash, the deploy lock parameters, the secrets lookup order, the prune rules, and the container host config that yoink builds.
---

## `spec_hash` inputs

The label `yoink.spec_hash` holds the first 16 hex characters of the `sha256` of these values. The container name uses the first 8.

| Input | Detail |
|---|---|
| `image` and `tag` | Resolved, with your `--tag` overrides applied. |
| env map | Literals, and every `secrets:` value as resolved at deploy time. |
| networks | The network aliases and the set of attached networks. |
| labels | Your `labels:`, the `description`, and the proxy fields of the service (`domain`, `tls`, the TLS secret names, a hash of `caddy_extra_json`). |
| `binds` | As declared, before the automatic `:ro` rewrite. |
| `volumes` | As declared. |
| `tmpfs` | As declared, before the automatic `noexec,nosuid,nodev` rewrite. |
| run options | `memory`, `cpus`, `pids_limit`, `cap_drop`, `cap_add`, `security_opt`, `devices`, `read_only`, `init`, `user`, `restart`. |
| ports | The `publish` strings. |
| `entrypoint` and `cmd` | As declared. |
| `files:` mounts | The **content hash** of every mount. |

## Values not in `spec_hash`

| Value | Reason |
|---|---|
| Container name | It contains the short hash, so it changes on each deploy. |
| `yoink.deployed-by` and `yoink.deployed-at` labels | They are audit labels. |
| Host address | The same spec runs on every applicable host. |

## Deploy lock

| Property | Value |
|---|---|
| Scope | One lock for each host. |
| Container name | `yoink-deploy-lock` |
| Image | `alpine:3.20` |
| Heartbeat | Every 5 seconds, the operator side runs `docker exec` in the sentinel to touch `/tmp/heartbeat`. |
| Expiry | The sentinel exits after approximately 30 seconds without a heartbeat. |
| Sentinel runs on the host | `up` stops with the error "another deploy in progress." |
| Sentinel exists but is stopped | yoink removes it and starts a new one. |
| End of `up` (success or error) | yoink stops the heartbeat and force-removes the sentinel. |
| Manual release | `yoink lock release --yes` |

### Log lines

| Log line | Meaning |
|---|---|
| `lock heartbeat exec failed host=… error=…container is not running` | The heartbeat of your local yoink tried to touch a sentinel that a different operator removed. Your lock is gone. Close the session and open it again. |

## `age` identity lookup order

The `age` provider decrypts the sealed `secrets.age` file with one X25519 identity. yoink uses the first identity that it finds.

| Priority | Source | Use |
|---|---|---|
| 1 | `YOINK_AGE_KEY` env | CI |
| 2 | `YOINK_AGE_KEY_FILE` env | Explicit override |
| 3 | macOS login keychain | macOS only, opt-in. yoink asks the keychain for one item for each recipient in `secrets.recipients:`. |
| 4 | `~/.config/yoink/keys/<recipient>.key` | Laptop default. yoink scans the directory and selects the key whose public key is in `secrets.recipients:`. |
| 5 | `~/.config/yoink/age.key` | Legacy fallback |

| Command | Effect |
|---|---|
| `yoink secrets key generate` | Writes a key to the keys directory (source 4). |
| `yoink secrets key generate --keychain` | Writes a key to the macOS login keychain (source 3). See [Keychain items](/docs/reference/secrets#keychain-items). |
| `yoink secrets key generate --print \| gh secret set YOINK_AGE_KEY` | Sends the key to the secret store of your CI. The workflow supplies it as `YOINK_AGE_KEY` at deploy time. |

## `command` provider output

| Property | Value |
|---|---|
| Input | The stdout of the command from the config. |
| JSON | stdout that starts with `{`. |
| dotenv | All other stdout (`KEY=value\n`). |
| Number of runs | One for each `yoink up`, and one at TUI startup. |
| Stderr | Captured. yoink shows it when the command exits non-zero. |

## `yoink prune` rules

`yoink prune` removes a container that has the `yoink.managed=true` label when one of these conditions is true:

| Condition | Reason in the output |
|---|---|
| Its service is not in the current config (renamed or removed). The container can be running or stopped. | `service not in config` |
| Its service is in the current config, the container is exited or dead, and it is not in a kept generation (see below). | `stale exited` |
| Its service is in the current config and the container is created (never started). | `stale created` |

`yoink prune` does **not** remove:

- Containers without the `yoink.managed=true` label: legacy containers, containers that you started by hand, and the deploy lock sentinel.
- Running, paused, and restarting containers of a service that is in the current config. `yoink down` removes them, and it can remove the whole project, see [Take a project off a host](/docs/how-to/take-a-project-off-a-host).
- The containers of the kept generations of each service on each host. A generation is the set of containers with the same `yoink.spec_hash`. yoink keeps the newest generation of each of the newest rollback tags. `deploy.keep_generations` sets the number of tags (default `1`), and `yoink prune --keep <N>` overrides it. yoink keeps all containers of a kept generation, also a dead one.
- Images, volumes, or networks. `docker volume prune` and `docker network prune` remove volumes and networks.

Only a generation that `yoink rollback` can deploy is a kept generation. These containers are never part of one:

- A container of the current generation. The current generation has the `spec_hash` of a running, paused, or restarting container. When no container of the service runs on the host (after a manual stop, or a crash with restart policy `no`), the current generation is the generation of the newest started container. A prune keeps this stopped current generation, except with `keep_generations: 0`.
- A created container. It never started.
- A stopped container that is newer than the running generation. A failed deploy left it, and it never served.
- A container with the tag of the running generation. A config-only redeploy (for example, a change to `env:` or a new secret value) makes a generation with the same tag. A rollback to it deploys the running tag again, and thus changes nothing.
- A container of an older generation with the same tag as a newer stopped generation. `yoink rollback --to <TAG>` uses the newest one.
- A container on a host that is not in the `hosts:` of its service, for example after you moved the service to a different host.
- A container without the `yoink.spec_hash` label.
- A container without a tag. This container has no `yoink.version` label, and its image reference has no tag. For example, Docker shows the image ID (`sha256:…`) when the tag moved to a different image.

With the default, the previous generation that `yoink rollback` reads stays after a prune. With `keep_generations: 0` or `--keep 0`, the second rule also removes it, and a rollback of that service is then not possible.

`yoink prune` shows each kept generation on stderr.

`yoink prune --dry-run` prints the containers that match and removes nothing.

## Container host config

yoink builds the docker host config from `service.run.options` and these fixed parts.

| Part | Behavior |
|---|---|
| `tmpfs` mount options | yoink adds `noexec,nosuid,nodev`, unless you set `exec`, `suid`, or `dev` explicitly. |
| `binds` | yoink adds the `:ro` suffix when no mode is set. `:rw` must be explicit. |
| `init` | `true` by default. tini as PID 1 reaps zombies and forwards SIGTERM. |
| Network mode | The first network in the `networks:` list of the service. Without that list, the first network in `deploy.networks`. yoink attaches the other networks before it starts the container. |
| Port bindings | Parsed from the `publish:` entries. |
| Restart policy | The `restart:` value (`no`, `always`, `unless-stopped`, `on-failure`). The default is `unless-stopped`. |

## Container names

| Case | Name |
|---|---|
| One replica | `<service>-<short_hash>` |
| Replicas | `<service>-<short_hash>-<idx>` |

## Healthcheck probe

| Config | Probe |
|---|---|
| `healthcheck_cmd` is set | `docker exec` of the command in the new container. Exit code 0 passes. `port` is not necessary. |
| `healthcheck: docker` is set | The Docker health status of the new container must become `healthy`. `unhealthy` of a running container fails at once. While the container restarts, yoink waits. `port` is not necessary. |
| `healthcheck_path` is set, and no command and no Docker health | HTTP GET on the path. With a command or Docker health, the path sets only the URI of the proxy health check. |
| No path is set | TCP connect on `port`. |
| No `port`, no `healthcheck_cmd`, and no `healthcheck` is set | No probe. |
| `healthcheck_timeout` | yoink tries again with a backoff until the probe passes or this time elapses. yoink stops one run of a command after 10 seconds, or earlier at this limit, and runs the command again. |
| Log line | `healthy (<kind> probe, <N> attempt(s))`. The kind is `HTTP`, `TCP`, `command`, or `Docker health`. |
| Failure of a command or Docker probe | The error shows the last exit code and the last 10 lines of the output. |
| `drain_timeout` | The time that docker gives the old container to stop before it kills the container. yoink keeps the stopped container for `yoink rollback`. |

## See also

- [How it works](/docs/explanation/architecture): why yoink uses a hash, a sentinel lock, and a gated swap.
- [Configuration reference](/docs/reference/config): the fields that these mechanisms read.
- [Security defaults](/docs/reference/security-defaults): the default value of each run option.
- [Troubleshooting](/docs/how-to/troubleshooting): what to do when a lock or a healthcheck fails.
