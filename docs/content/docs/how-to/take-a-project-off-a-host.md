---
title: Take a project off a host
description: Stop and remove the containers, networks, and optionally the volumes of a project with yoink down.
---

`yoink prune` removes only the containers that the config no longer describes. To remove the project itself from its hosts, use `yoink down`.

## Prerequisites

- The config of the project. `yoink down` removes only what this config declares.
- No `yoink up` in progress. `yoink down` takes the deploy lock on each host.

## Remove the whole project

### Look at the plan [step]

```sh
yoink down --dry-run
```

The plan has one line for each action on each host. A dry run takes no lock and changes nothing. If yoink cannot read a host, or a host refuses the down, the exit status is not 0.

```text
[h1] stop (drain 30s) and remove yoink-proxy-abc1234 (service yoink-proxy)
[h1] remove yoink-proxy-admin-relay (admin relay)
[h1] stop (drain 30s) and remove api-2222222 (service api)
[h1] stop (drain 20s) and remove db-1111111 (service db)
[h1] remove yoink-probe-api-1 (helper)
[h1] remove network yoink
[h1] remove network yoink-ingress
[h1] remove network yoink-proxy-admin
```

### Run the down [step]

```sh
yoink down
```

Type `yes` to confirm. When stdin is not a TTY, for example in CI, add `--yes`.

yoink stops the proxy first. Then it stops the services, the dependents before their dependencies. Each running container stops with its `drain_timeout`. Then yoink removes it.

### Read the result [step]

yoink prints one line for each host:

```text
[h1] done: 5 container(s), 3 network(s), 0 volume(s) removed
```

If a host fails, yoink continues with the other hosts. The exit status is not 0. Correct the cause and run `yoink down` again. It removes what is left.

## Remove one service

```sh
yoink down --service api
```

If the service has `domain:`, yoink first pushes a Caddy config without its routes. Thus the domain does not route to a container that goes away. If the push fails, yoink removes nothing on that host.

The proxy, the other services, and the networks stay. `--service yoink-proxy` removes the proxy and the admin relay.

If the host also runs services that the config does not declare, another config can use the same proxy. Then yoink refuses the down of a service with `domain:` on that host, because the push removes the routes of the other config. The plan shows the steps to remove the route first. See [Staging alongside prod](/docs/how-to/staging-alongside-prod).

To remove the service on one host only, add `--host <ADDRESS>`.

## Remove the volumes too

<Callout type="warn">
Do not use `--volumes` without a backup. yoink removes the volume and its data. You cannot get the data back.
</Callout>

```sh
yoink down --volumes
```

yoink removes the named volumes in `run.volumes` of the removed services that are on the host. It asks one more confirmation for this. It keeps a volume that a service which stays on the host declares. It keeps a volume that a container still uses. It never touches a bind mount from `run.binds`.

The proxy volumes hold the TLS certificates. yoink removes them only without `--service`.

## What stays

- A network with a container that `yoink down` does not remove.
- Containers of services that the config does not declare. `yoink prune` removes them.
- Containers of a service on a host that its `hosts:` does not list.
- Images. The Resources pane of the TUI removes them.
- Running sidecars of yoink: the unregistry sidecar of a `yoink up`, and the sidecars of `yoink pf`, `yoink vscode`, and the debug shell. A command uses them now. The plan says `in use`. yoink removes the probes and the stopped sidecars.

If the host runs yoink services that the config does not declare, the host can be shared with another config. Then `yoink down` without `--service` also keeps the proxy, the admin relay, the helper containers, and the proxy volumes. The plan says so. The routes of the removed services stay in the Caddy config until the other config pushes its config with `yoink up`. If these services are leftovers, run `yoink prune` first.

## See also

- [CLI reference](/docs/reference/cli): every flag of `yoink down`.
- [Staging alongside prod](/docs/how-to/staging-alongside-prod): two configs on one host.
- [Volume backups with restic](/docs/how-to/volume-backups): make a backup before `--volumes`.
- [Audit event schema](/docs/reference/audit-event-schema): the events that `yoink down` writes.
