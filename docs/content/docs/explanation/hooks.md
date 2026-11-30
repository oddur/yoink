---
title: Pre- and post-deploy hooks
description: Why yoink runs infra glue as a pre-deploy hook, when a post-deploy hook runs and why its failure does not roll back, how the two hook flavors differ, and how hooks relate to drift detection.
---

Some services cannot deploy until something outside the container is in place: DNS records, an origin cert, a managed database, an IAM role. A manual step before every deploy is easy to forget. The same step inside CI doubles the surface of the deploy job.

A pre-deploy hook runs a command or a container before the service swap, with access to the same sealed bundle. On a top-level hook (`hooks.pre_deploy` or `hooks.post_deploy`), a [`secrets_profile`](/docs/reference/config#secrets-profiles) names the env shape that the tool needs, in one block.

Other steps need the new version to be live first: a smoke test against the public route, a CDN cache purge, a release marker in an error tracker, a chat message. A post-deploy hook runs after the swap. It has the same two flavors and the same keys as a pre-deploy hook.

## Two hook flavors

| flavor | when | shape | use for |
|---|---|---|---|
| **subprocess** | yoink runs the binary directly on your computer (or on the CI runner). | `cmd: [...]`, no `image:`, no `tag:` | Tools that are already on your PATH: `terraform`, `dbmate`, `alembic`, `gcloud`, `stripe`. |
| **container** | yoink pulls an image and runs the command inside Docker on the first host in `hosts:`. A hook of a service runs on the first host in the top-level `hosts:` list that the service runs on. All container hooks join the first network in `deploy.networks`. | `image:` + `tag:` + `cmd:` | Isolation, portable runtimes, and a pinned tool version that is not on the computer of every operator. |

The two flavors share `secrets:`, `env_from_secrets:`, and `secrets_profile:`. `secrets_profile:` is valid only on the top-level `hooks.pre_deploy` and `hooks.post_deploy` entries. A hook of a service lists its keys in `secrets:` and `env_from_secrets:`. A subprocess hook needs no Dockerfile and no registry round trip.

## When to use a container hook instead

The subprocess flavor is the correct default. The container flavor fits these cases:

- The binary is not on the computer of every operator, and you do not want to pin it with devbox or homebrew.
- You need isolation from your filesystem (a write-only sandbox, a scratch filesystem).
- The hook runs an LLM agent, a migration tool, or an audit script that you want to pin to a specific image hash for reproducibility.

## When a post-deploy hook runs

A post-deploy hook of a service (`services[].post_deploy:`) runs one time, after the swap of that service is complete on all of its hosts. At that point, each new replica passed its healthcheck, Caddy routes to the new replicas (for a service with `domain:`), and the old replicas are stopped. A container hook runs on the first host of the service, the same host as a pre-deploy hook of that service.

Before the hooks of a service with `domain:`, yoink pushes the Caddy config again, from the containers that run now. Another service in the same wave can push while an old replica of this service drains. That push routes to the old replica again, and the replica is stopped after it. Without the second push, a smoke test can get a 502.

yoink does not run the hook between the Caddy push and the stop of the old replicas. At that point, the old and the new version both serve traffic, and on a service with many hosts some hosts still run only the old version. A smoke test or a cache purge then gets results from a mix of versions. After the swap on all hosts, the hook sees one version.

A top-level post-deploy hook (`hooks.post_deploy:`) runs one time, after every wave succeeded and after the final Caddy push of the run. It runs before yoink releases the deploy locks and before yoink sends the run-end audit event and the `RunFinished` webhooks. Thus the webhooks report the result of the hook too.

The hooks of a service run only when the run starts new replicas of the service. This is the same rule as for the pre-deploy hooks of a service. A service that is already at spec, or a run that only stops extra containers, runs no hooks of that service. `--force` deploys each selected service again, so its hooks run again. The top-level hooks run on each `yoink up`, also when no service changed, as the top-level pre-deploy hooks do.

## A post-deploy failure does not roll back

When a post-deploy hook fails, the swap is already complete, and the old replicas are stopped. yoink does not roll back. The new version stays live. An automatic rollback because of a failed notification or a failed cache purge replaces a version that works with an old version.

The failure fails the run. `yoink up` exits non-zero, `RunFinished` has `ok: false`, and the `run_failed` webhooks fire. The remaining post-deploy hooks of that service do not run. The other services in the same wave complete their deploy, but the services in later waves do not deploy. yoink still sends the final Caddy push of the run, so that Caddy routes to the containers that run. The top-level post-deploy hooks do not run.

To roll back after a failed smoke test, run [`yoink rollback`](/docs/reference/cli). yoink does not do it for you, because only you know if the failure is in the new version or in the test. A rollback is a deploy of the service, so it runs the pre- and post-deploy hooks of the service again.

A pre-deploy failure is different. It occurs before the swap, so the old version stays live and nothing changes.

## Drift and rotation

A hook is not an input of [`spec_hash`](/docs/explanation/architecture#drift-detection). A new key in the profile, or a rotated value behind a key, does not schedule a redeploy by itself.

yoink resolves the env of a hook from the sealed bundle each time the hook runs. A top-level hook runs on every `yoink up`. A hook of a service runs only when that service deploys. Thus the profile is the single source of truth for the credentials that the hook reads.

If the service reads the same secret, the rotated value changes the `spec_hash` of the service. Then one deploy runs the hook and swaps the container, and the two use the same value.

## Beyond Terraform

Hooks are not specific to Terraform. Any deploy-time glue fits the same pattern: an alembic migration runner, a Stripe-pricing reconciler, a `gcloud` IAM apply, a `dbmate` schema migration. The one condition is that the tool reads its credentials from env vars. Then a profile and a subprocess hook connect the sealed bundle to the tool with one declarative block per consumer.

## See also

- [Run Terraform (or any infra glue) from a hook](/docs/how-to/terraform-from-hooks): the steps for a subprocess hook with a secrets profile.
- [Config reference: Hooks](/docs/reference/config#hooks): where each hook runs, and the `YOINK_*` env of a post-deploy hook.
- [Config reference: Hook](/docs/reference/config#hook): the keys of a hook entry.
- [Secrets profiles](/docs/reference/config#secrets-profiles): the schema for `include`, `rename` and `unset`.
- [Architecture: drift detection](/docs/explanation/architecture#drift-detection): how `spec_hash` finds a change.
