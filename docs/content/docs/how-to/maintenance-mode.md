---
title: Put a site in maintenance during a migration
description: Show a 503 maintenance page with yoink maintenance on, deploy a migration, and route requests to the new containers again.
---

A database migration that changes the schema can break requests to the old version of the app. `yoink maintenance on` makes the proxy answer each request of a routed service with status 503 and a maintenance page, while you deploy.

## Prerequisites

- A service with `domain:`. Only routed services have a maintenance page.
- The proxy runs on the host. Run `yoink up` one time before.
- No `yoink up` in progress. `on` and `off` take the deploy lock on each proxy host.
- No other config shares the proxy on the host. The Caddy push of `on` and `off` has the routes of this config only, so yoink refuses on a host with containers of services that this config does not declare. If they are leftovers, run `yoink prune` first.

## Show the maintenance page

### Optional: write your own page [step]

Put an HTML file next to `yoink.yaml` and set `maintenance_page:` on the service:

```yaml
services:
  - name: web
    image: ghcr.io/acme/web
    domain: example.com
    # Served with status 503 while maintenance is on.
    maintenance_page: maintenance.html
    run: { port: 3000 }
```

Config load reads the file. If the file does not exist, the load stops with an error. Without `maintenance_page:`, yoink uses a built-in page.

### Turn maintenance on [step]

```sh
yoink maintenance on --service web --message "Back at 14:00 UTC."
```

yoink prints one line for each proxy host:

```text
[203.0.113.10] maintenance on: web
```

Without `--service`, maintenance is on for each service with `domain:`. `--message` shows on the built-in page only. yoink escapes it as HTML.

### Make sure that the page shows [step]

```sh
curl -s -o /dev/null -w '%{http_code} %header{retry-after}\n' https://example.com
```

```text
503 300
```

The response has the header `Retry-After: 300`, so that clients and crawlers try again in 5 minutes.

## Deploy the migration

```sh
yoink up --service web
```

yoink prints a warning, and the deploy keeps the maintenance page:

```text
warning: [203.0.113.10] maintenance is on for web: this deploy keeps the 503 page. Run `yoink maintenance off` to route requests to the services again
```

The healthcheck of the new containers does not go through the proxy. Thus the page does not stop it. A restart of the proxy also keeps the page.

## Route requests to the site again

### Turn maintenance off [step]

```sh
yoink maintenance off --service web
```

```text
[203.0.113.10] maintenance off: web
```

Without `--service`, `off` ends maintenance for every service.

### Make sure that maintenance is off [step]

```sh
yoink maintenance status
```

```text
HOST          SERVICE  STATE  SINCE  BY  MESSAGE
203.0.113.10  web      off
```

While maintenance is on, the row shows `on`, the time, the operator (`$USER@$HOSTNAME`), and the message.

## If yoink cannot read the state

yoink stops each Caddy push of a host when it cannot read the state file of that host, for example when the file is not valid JSON. A push without the state can end maintenance. `yoink up` stops before it changes a container. The error names the command that replaces the file:

```sh
yoink maintenance off --reset --host 203.0.113.10
```

yoink asks for confirmation, then writes the empty state and pushes the Caddy config. Maintenance ends for every service on that host. To put a service in maintenance again, run `yoink maintenance on`.

## See also

- [CLI reference](/docs/reference/cli#proxy-and-lock): the flags of `yoink maintenance`.
- [Configuration reference](/docs/reference/config#service): the `maintenance_page` field.
- [Audit log](/docs/how-to/audit-log): find the `MaintenanceOn` and `MaintenanceOff` events.
- [Reverse proxy](/docs/explanation/proxy): how yoink renders and pushes the Caddy config.
