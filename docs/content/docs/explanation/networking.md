---
title: Networking
description: How yoink reaches hosts through SSH and Tailscale, how services spread across hosts, and how yoink pf debugs a service without a published port.
weight: 5
---

Networking in yoink has three layers:

1. **Operator → host**: SSH, together with Tailscale for hostnames, auth, and ACLs.
2. **Service → service**: docker networks on each host, and `services[].hosts` to pin a service to specific hosts.
3. **Operator → service (debugging)**: `yoink pf <service>` opens a tunnel to a container, and no host port is published.

## Connectivity layer (Tailscale + SSH)

The transport of yoink is `ssh://user@host`. yoink opens an SSH tunnel and speaks the Docker Engine API through the Unix socket of the remote daemon. You supply the SSH connectivity layer. yoink does not decide how you reach your hosts.

We recommend **Tailscale SSH** for this layer, and every example in these docs assumes it. There are four reasons:

- **Hostnames work everywhere.** MagicDNS gives every host a stable name (`my-server`) that each device on the tailnet can reach. There is no `ssh_config` to maintain, no jump host, and no bastion.
- **Auth without keys.** Tailscale SSH issues short-lived certs from tailnet membership and ACLs. A new operator needs a tailnet invitation and an ACL grant for the `tag:server` group. When you revoke the tailnet membership of an operator, the access stops on every host immediately.
- **CI authentication is the same flow.** A GH Actions runner with `tailscale/github-action` joins the tailnet as `tag:ci`. An ACL grants SSH from `tag:ci` to `tag:server`. yoink connects and never reads `~/.ssh/`.
- **No port forwarding.** The Docker daemon never listens on a TCP port. The only exposed surface is `:22`, and only the tailnet can reach it.

The deploy user on each host is in the `docker` group. That group is functionally root, so the tailnet ACLs must have a scope that fits.

## What yoink owns vs leaves to the connectivity layer

| concern | tool |
|---|---|
| **container lifecycle** (pull, start, healthcheck, drain, replace) | yoink |
| **deploys in dependency order** (redis before api before caddy) | yoink |
| **network isolation for each tier** | yoink |
| **HTTPS, hostname routing, cert issuance** | yoink (bundled Caddy, see the [proxy guide](/docs/explanation/proxy)) |
| **operator → host connectivity** | Tailscale (or your SSH config) |
| **CI → host connectivity** | Tailscale (or your SSH config) |
| **stateful services** (postgres and others) | yoink (with a named volume) or docker compose on the host |
| **secrets** | yoink (age-sealed) or an external CLI through `provider: command`, see the [secrets guide](/docs/explanation/secrets) |

## Multi-host distribution

Two config keys control how services spread across hosts. `replicas` sets the number of containers on each host. `services[].hosts` sets which hosts run a service.

### Default: every service on every host

By default a service runs on **every** host in `hosts:`, with `replicas` containers on each host.

```yaml
hosts:
  - { address: prod-eu-1, user: deploy }
  - { address: prod-eu-2, user: deploy }

services:
  - name: api
    image: ghcr.io/you/api
    run:
      port: 8080
      replicas: 2
```

This config gives **4 api containers in total**: 2 on `prod-eu-1` and 2 on `prod-eu-2`. The rolling swap runs on each host independently. On each host, the old replicas run until every new replica passes its healthcheck.

### Pinning a service to specific hosts

`services[].hosts:` is a whitelist of the hosts that run that service. The strings match `hosts[].address`.

```yaml
hosts:
  - { address: prod-eu-1, user: deploy }
  - { address: prod-eu-2, user: deploy }
  - { address: prod-db-1, user: deploy }      # beefier box, dedicated to stateful

services:
  - name: api
    image: ghcr.io/you/api
    domain: api.example.com                    # bundled Caddy auto-injects on every host that runs api
    hosts: [prod-eu-1, prod-eu-2]              # public-facing tier; redis stays internal
    run: { port: 8080, replicas: 2 }

  - name: redis
    image: redis
    tag: 7-alpine
    hosts: [prod-db-1]                         # pin to the db host only
    run: { port: 6379 }
```

[Distribute services across hosts](/docs/how-to/multi-host-distribution) has the config for the common shapes: horizontal scale, a singleton, a pinned stateful service, and one service for each region.

### How services find each other

Each service container has three DNS aliases on each of its networks: the service `name`, the container name, and each entry of `run.options.network_aliases`. A container on the same docker network reaches the service by its name, for example `redis:6379`. A service `name` that contains a dot, for example `auth.example.com`, is not an alias. As an alias, it would hide the public hostname from each container on the network. Config load shows a warning for such a service. To give the service an alias, set `run.options.network_aliases`, for example `[auth]`. A container reaches only the services that share one of its networks. The proxy is on `yoink-ingress` only. For the proxy to reach a service without `domain:`, put `yoink-ingress` in the `networks:` of the service.

With more than one replica, docker DNS returns the address of each replica for the service name, in round-robin order. The container name selects one replica. The service name resolves to each running replica. This includes a new replica that has not passed its healthcheck yet, and an old replica that drains during a start-first deploy. Docker DNS does not check the health of a replica. Thus a peer that dials the service name must retry a failed connection. Alternatively, a peer can reach a routed service through its `domain`: the proxy routes only to healthy replicas, by container name. Earlier versions of yoink did not add the service name as an alias, and only the container name resolved. After the upgrade, the first `yoink up` recreates each service container one time to add the alias. `yoink diff` and `yoink up --dry-run` show this as an update.

The containers that yoink starts for its own work get no service alias: hooks, healthcheck probes, `yoink pf` sidecars, and the admin relay. A hook with the name of a service does not answer to the name of the service.

### Cross-host traffic between services

**yoink does not yet route traffic between services on different hosts.** The default network of yoink is a docker bridge network, and a bridge network exists on one host only. Thus an api on `prod-eu-1` cannot dial `redis:6379` on `prod-db-1` through the docker network alone.

Two patterns work today:

- The service that dials runs on the same host as its dependency.
- The stateful service has a `publish:` entry on a tailnet IP, and the consumer dials that tailnet hostname.

Docker overlay networks are a generic solution, and support for them is on the roadmap.

### How `yoink up` schedules across hosts

For each service, yoink computes the host set: `services[].hosts` ∩ `hosts[]`, or all hosts when `services[].hosts` is unset. yoink prepares the new containers on each host in the set, in sequence. Then it swaps one host at a time. On one host, yoink starts and probes the new replicas in sequence, then stops the old containers.

The wave order (`depends_on`) is global. `redis` completes on all its hosts before `api` starts, and the hosts of each service do not change this order.

### Pre- and post-deploy hooks

A `pre_deploy` or `post_deploy` hook runs **one time**. The number of replicas and the number of hosts do not multiply the hooks, so a migration runs one time. A top-level container hook runs on the first host in `hosts:`. A container hook of a service runs on the first host in the top-level `hosts:` list that the service runs on. Both join the first network in `deploy.networks`.

### Pruning

`yoink prune` examines every host independently. It removes the containers of services that the config no longer declares, and the exited, dead, and created containers of the other services. A created container never started: a run stopped between the create and the start. `yoink prune` holds the deploy lock on the host, so no deploy can start that container. It keeps all other containers of a declared service, also on a host that `services[].hosts` no longer lists. Thus a running, paused, or restarting container of a declared service stays. On each host of a service, `yoink prune` also keeps the newest stopped generations for `yoink rollback` (`deploy.keep_generations`). On a host that `services[].hosts` no longer lists, it keeps no stopped generation.

## Reserved network names

When the proxy is on, yoink manages two docker networks. A service with `domain:` joins `yoink-ingress`. You can also list `yoink-ingress` in `deploy.networks` or in the `networks:` of a service.

Only the admin relay of the proxy joins `yoink-proxy-admin`. The relay sends each request to the admin API of the proxy, which has no authentication. Config load rejects `yoink-proxy-admin` in `deploy.networks` and in the `networks:` of a service. Use a different name for your own networks. yoink creates `yoink-proxy-admin` with the label `yoink.role=proxy-admin-network`. Earlier versions of yoink created the network without the label. Before v0.21, services also joined it by default. When a network with this name exists without the label, yoink uses it only if each container on it is a yoink container. yoink disconnects its app containers from that network, and `yoink up` shows a warning with their names. Only the admin relay and the proxy of the earlier version stay on it. A deploy of the proxy replaces that proxy with one that is not on the network. yoink does not use an internal network with this name. In these cases, `yoink up` stops with an error. The error lists the commands that remove the network, so that the next `yoink up` can create it again. The [proxy guide](/docs/explanation/proxy) has more about the two networks.

## Port-forward

`yoink pf <service>` opens a tunnel from your laptop to a container port, as `kubectl port-forward` does. It uses the SSH connection that yoink already has to the host. The tunnel works for a service with a published host port and for a service without one. **You do not publish a port to debug a service.**

### Why this matters

yoink does not add `publish:` entries by default:

- Backend services stay on the docker network, reachable only through Caddy on `:443`. They are never bound to a host port.
- Operator UIs that need direct access (pgadmin, monitoring) bind `127.0.0.1` through SSH or the tailnet, not `0.0.0.0`.
- The proxy is the only listener on `:443`. With origin-pull mTLS, the origin is reachable only through the edge of Cloudflare.

Debugging is the usual pressure against that default. Without `pf`, there are three workarounds, and each one makes the exposure or the effort worse:

1. A "temporary" `publish:` entry. The line stays in the yaml permanently because its removal is a chore.
2. `docker exec` and curl in the container. This works only for images that contain `curl`, and it gives no browser access.
3. A one-off `docker run --network=container:<target>` shell with socat or nc. This is fiddly and needs a manual cleanup on each host.

`yoink pf` is workaround 3 in automatic form. It uses the same SSH path as the deploy, and it cleans up on Ctrl-C. The TUI opens a tunnel with one key and shows a footer band while tunnels are open. Debugging never changes what production exposes.

### What it works on

`yoink pf` works on every service that yoink runs:

- Services that **publish** a host port (pgadmin and other admin UIs).
- Services with **no `publish:`**: the api and web shape that is secure by default.
- Services on one network or on more than one network.
- Services with replicas. See [Replicas](#replicas) for the routing limits.

`pf` has two paths. If the service has a matching `publish:` entry, `pf` uses the published port. If not, `pf` starts a sidecar container that joins the docker network of the service. The sidecar dials the service by its name.

### Replicas

For a service with more than one replica, each connection through the tunnel can go to any healthy replica. The `--host` flag limits the tunnel to the replicas on one host. Sticky routing to one replica index is on the roadmap. Until then, the `↦` marker in the TUI means "this is the tunnel that I opened". It is not a routing guarantee.

### What is guaranteed

- **The same auth path as all other commands.** If `yoink up` works against the host, `yoink pf` works.
- **No image dependencies on the target.** `pf` reaches a `FROM scratch` image, a distroless image, and a full Debian image.
- **Nothing crosses the public internet.** The tunnel is a loopback port on the host, bridged through SSH.
- **Automatic cleanup on exit.** Ctrl-C, `Shift-F`, a TUI exit, and a crash all force-remove the sidecars and free the local port.

## See also

- [Distribute services across hosts](/docs/how-to/multi-host-distribution): config for each common distribution shape.
- [Debug a service with a port-forward](/docs/how-to/port-forward): open, use, and close a tunnel.
- [Port-forward reference](/docs/reference/port-forward): arguments, modes, errors, and TUI keys of `yoink pf`.
- [Security](/docs/explanation/security): why `publish:` is the exception.
- [Reverse proxy](/docs/explanation/proxy): HTTPS and hostname routing for services with `domain:`.
- [Multi-host Let's Encrypt with Redis](/docs/how-to/multi-host-redis-storage): proxy coordination when more than one host serves the same domain.
