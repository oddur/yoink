//! Tests of the post-deploy hooks: `services[].post_deploy` and the
//! top-level `hooks.post_deploy`, and of the captured output of a
//! subprocess hook. They run on `FakeDockerOps` (and a
//! `FakeCaddy` admin API for the routed service), so no Docker daemon
//! and no host is necessary.

use std::collections::BTreeMap;

use super::*;
use crate::docker_ops::{FakeDockerOps, OneShotResult, RecordedCall};
use crate::proxy::admin::fake_caddy::FakeCaddy;

type Events = Vec<(Option<String>, DeployEvent)>;

const RELAY_HOST_PORT: u16 = 40000;
const OLD_API: &str = "api-9f8e7d6";

fn container(host: &str, service: Option<&str>, name: &str, hash: Option<&str>) -> ContainerInfo {
    ContainerInfo {
        host: host.into(),
        name: name.into(),
        image: String::new(),
        state: "running".into(),
        status_text: String::new(),
        created_unix: None,
        yoink_service: service.map(str::to_string),
        yoink_version: None,
        yoink_spec_hash: hash.map(str::to_string),
        yoink_deployed_by: None,
        yoink_deployed_at: None,
        networks: Vec::new(),
        other_labels: BTreeMap::new(),
    }
}

fn exit(code: i64) -> OneShotResult {
    OneShotResult {
        exit_code: code,
        stdout: String::new(),
        stderr: if code == 0 {
            String::new()
        } else {
            "smoke test failed".into()
        },
    }
}

/// Queue the calls of a container hook that runs: pull, reap, run.
fn queue_container_hook(ops: &FakeDockerOps, code: i64) {
    ops.push_pull_image(Ok(()));
    ops.push_remove_stopped(Ok(StoppedRemoval::Absent));
    ops.push_one_shot(Ok(exit(code)));
}

/// Queue the prepare and finalize calls of one new replica on a host
/// with `existing` containers of the service. `healthy: false` gives no
/// healthcheck answer, so the probe times out and the replica goes.
fn queue_replica(ops: &FakeDockerOps, existing: Vec<ContainerInfo>, healthy: bool) {
    let old = existing.len();
    ops.push_pull_image(Ok(()));
    ops.push_list_containers(Ok(existing));
    ops.push_force_remove(Ok(()));
    ops.push_create_container(Ok("id".into()));
    ops.push_start_container(Ok(()));
    if healthy {
        ops.push_healthcheck(Ok(200));
        for _ in 0..old {
            ops.push_stop_container(Ok(()));
        }
    } else {
        // The failed replica is stopped and removed.
        ops.push_stop_container(Ok(()));
        ops.push_force_remove(Ok(()));
    }
}

/// A fake primed for the start of a reconcile: the networks of every
/// host and the pre-flight snapshot of every host.
fn reconcile_ops(cfg: &Config, snapshot: &[Vec<ContainerInfo>]) -> FakeDockerOps {
    let ops = FakeDockerOps::new();
    for _ in cfg.fleet() {
        for _ in cfg.networks() {
            ops.push_ensure_network(Ok(false));
        }
    }
    for containers in snapshot {
        ops.push_list_containers(Ok(containers.clone()));
    }
    ops
}

async fn run_reconcile(
    ops: &FakeDockerOps,
    cfg: &Config,
) -> (Result<Vec<ServiceDeployReport>, DeployError>, Events) {
    let mut events: Events = Vec::new();
    let mut sink = |svc: Option<&str>, e: DeployEvent| events.push((svc.map(str::to_string), e));
    let result = reconcile(ops, cfg, &BTreeMap::new(), None, None, &mut sink).await;
    (result, events)
}

async fn run_deploy_service(
    ops: &FakeDockerOps,
    cfg: &Config,
    service: &str,
    tag: &str,
) -> (Result<ServiceDeployReport, DeployError>, Vec<DeployEvent>) {
    let mut events = Vec::new();
    let mut sink = |e: DeployEvent| events.push(e);
    let result = deploy_service(
        ops,
        cfg,
        cfg.service(service).unwrap(),
        tag,
        &BTreeMap::new(),
        None,
        false,
        &mut sink,
    )
    .await;
    (result, events)
}

fn position(calls: &[RecordedCall], what: impl Fn(&RecordedCall) -> bool) -> usize {
    calls
        .iter()
        .position(what)
        .unwrap_or_else(|| panic!("call not found in {calls:?}"))
}

fn one_shot_hosts(ops: &FakeDockerOps) -> Vec<String> {
    ops.calls()
        .into_iter()
        .filter_map(|c| match c {
            RecordedCall::RunOneShot(h, _) => Some(h.address),
            _ => None,
        })
        .collect()
}

/// `(service, hook, phase)` of each `HookStarted` event.
fn started_hooks(events: &Events) -> Vec<(Option<String>, String, HookPhase)> {
    events
        .iter()
        .filter_map(|(svc, e)| match e {
            DeployEvent::HookStarted { name, phase } => Some((svc.clone(), name.clone(), *phase)),
            _ => None,
        })
        .collect()
}

/// A subprocess hook entry that writes the shell expression `value` to
/// `out`. `indent` is the indent of the `- name:` line.
fn write_env_hook(indent: &str, name: &str, value: &str, out: &std::path::Path) -> String {
    format!(
        "\n{indent}- name: {name}\n\
         {indent}  cmd: [\"sh\", \"-c\", \"printf '%s' \\\"{value}\\\" > \\\"$OUT\\\"\"]\n\
         {indent}  env: {{ OUT: \"{}\" }}",
        out.display()
    )
}

// ── Per-service post_deploy ──────────────────────────────────────────

fn routed_config() -> Config {
    Config::parse_str(
        r#"
hosts:
  - { address: host-a, user: deploy }
services:
  - name: api
    image: registry.example.com/api
    tag: latest
    domain: api.example.test
    tls: off
    run:
      port: 8080
      healthcheck_path: /health
      healthcheck_timeout: 60s
      drain_timeout: 10s
    post_deploy:
      - name: smoke
        image: registry.example.com/api
        tag: { service: api }
        cmd: ["bin/smoke"]
"#,
    )
    .unwrap()
}

/// A deploy of the routed `api` next to `OLD_API`, with the proxy and
/// the relay running. The relay answers on `relay`.
fn routed_ops(relay: &FakeCaddy) -> FakeDockerOps {
    let ops = FakeDockerOps::new();
    ops.set_inspect(crate::docker_ops::ContainerDetail {
        name: crate::proxy::relay::RELAY_NAME.into(),
        ports: vec![format!("{RELAY_HOST_PORT}:2020/tcp")],
        ..Default::default()
    });
    ops.forward_loopback_to(RELAY_HOST_PORT, relay.port);
    ops.push_pull_image(Ok(()));
    ops.push_list_containers(Ok(vec![container("host-a", Some("api"), OLD_API, None)]));
    ops.push_force_remove(Ok(()));
    ops.push_create_container(Ok("id".into()));
    ops.push_start_container(Ok(()));
    ops.push_healthcheck(Ok(200));
    queue_push(&ops);
    ops
}

/// Queue the lookups of one Caddy push: the proxy, then the relay.
fn queue_push(ops: &FakeDockerOps) {
    ops.push_list_containers(Ok(vec![container(
        "host-a",
        Some(crate::config::PROXY_SERVICE_NAME),
        "yoink-proxy-x",
        None,
    )]));
    ops.push_list_containers(Ok(vec![container(
        "host-a",
        None,
        crate::proxy::relay::RELAY_NAME,
        None,
    )]));
}

/// The name of the new `api` replica that [`routed_ops`] deploys at
/// `tag`.
fn new_api_name(cfg: &Config, tag: &str) -> String {
    let api = cfg.service("api").unwrap();
    let hash = docker::compute_spec_hash(&build_desired_spec(cfg, api, tag, None).unwrap());
    container_name("api", &hash, 0, 1)
}

/// Queue the push before the post-deploy hooks of `api`: the listing of
/// the containers of `api` (`running`), then the proxy and the relay.
fn queue_push_before_hooks(ops: &FakeDockerOps, running: Vec<ContainerInfo>) {
    ops.push_list_containers(Ok(running));
    queue_push(ops);
}

/// The hook of a routed service runs after its new replica passed the
/// healthcheck, Caddy took the push, and the old replica stopped.
#[tokio::test]
async fn service_post_deploy_runs_after_healthcheck_push_and_swap() {
    let cfg = routed_config();
    let relay = FakeCaddy::start();
    let ops = routed_ops(&relay);
    ops.push_stop_container(Ok(()));
    let new = new_api_name(&cfg, "a1b2c3d");
    queue_push_before_hooks(&ops, vec![container("host-a", Some("api"), &new, None)]);
    queue_container_hook(&ops, 0);

    let (result, events) = run_deploy_service(&ops, &cfg, "api", "a1b2c3d").await;
    result.expect("deploy");

    assert_eq!(relay.loads().len(), 2, "two pushes before the hook");
    let calls = ops.calls();
    let health = position(&calls, |c| matches!(c, RecordedCall::Healthcheck(..)));
    let stop = position(
        &calls,
        |c| matches!(c, RecordedCall::StopContainer(_, n, _) if n == OLD_API),
    );
    let hook = position(
        &calls,
        |c| matches!(c, RecordedCall::RunOneShot(_, n) if n == "yoink-hook-api-smoke-a1b2c3d"),
    );
    assert!(health < stop && stop < hook, "got: {calls:?}");

    let done = events
        .iter()
        .position(|e| matches!(e, DeployEvent::Done { .. }))
        .expect("Done");
    let started = events
        .iter()
        .position(|e| {
            *e == DeployEvent::HookStarted {
                name: "smoke".into(),
                phase: HookPhase::PostDeploy,
            }
        })
        .expect("HookStarted");
    assert!(done < started, "got: {events:?}");
    assert_eq!(
        events.last(),
        Some(&DeployEvent::HookFinished {
            name: "smoke".into(),
            phase: HookPhase::PostDeploy,
        })
    );
}

/// Regression: the push of another service in the same wave can list
/// the old replica of `api` while it drains, and route Caddy to it
/// again after its stop. A smoke test in the hook then gets a 502.
/// Before the hooks, yoink pushes again, from the containers that run
/// now: the stopped old replica is not in it.
#[tokio::test]
async fn service_post_deploy_pushes_caddy_from_the_running_containers_first() {
    let cfg = routed_config();
    let relay = FakeCaddy::start();
    let ops = routed_ops(&relay);
    ops.push_stop_container(Ok(()));
    let new = new_api_name(&cfg, "a1b2c3d");
    let mut stopped_old = container("host-a", Some("api"), OLD_API, None);
    stopped_old.state = "exited".into();
    queue_push_before_hooks(
        &ops,
        vec![container("host-a", Some("api"), &new, None), stopped_old],
    );
    queue_container_hook(&ops, 0);

    let (result, _) = run_deploy_service(&ops, &cfg, "api", "a1b2c3d").await;
    result.expect("deploy");

    let loads = relay.loads();
    let last = loads.last().expect("a push").to_string();
    assert!(last.contains(&new), "got: {last}");
    assert!(!last.contains(OLD_API), "got: {last}");
    let calls = ops.calls();
    let stop = position(
        &calls,
        |c| matches!(c, RecordedCall::StopContainer(_, n, _) if n == OLD_API),
    );
    let listing = calls
        .iter()
        .rposition(
            |c| matches!(c, RecordedCall::ListContainersByLabel(_, l) if l == "yoink.service=api"),
        )
        .expect("listing of api");
    let hook = position(&calls, |c| matches!(c, RecordedCall::RunOneShot(..)));
    assert!(stop < listing && listing < hook, "got: {calls:?}");
}

/// When Caddy does not take the push, yoink removes the new replica
/// and the service stays on the old version. The hook does not run.
#[tokio::test]
async fn service_post_deploy_does_not_run_when_the_push_fails() {
    let cfg = routed_config();
    let relay = FakeCaddy::start();
    relay.report_routes_once(0);
    let ops = routed_ops(&relay);
    // The new replica goes, then the push routes back to the old one.
    ops.push_force_remove(Ok(()));
    ops.push_list_containers(Ok(vec![container("host-a", Some("api"), OLD_API, None)]));
    queue_push(&ops);

    let (result, events) = run_deploy_service(&ops, &cfg, "api", "a1b2c3d").await;
    assert!(result.is_err());
    assert!(one_shot_hosts(&ops).is_empty(), "got: {:?}", ops.calls());
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, DeployEvent::HookStarted { .. })),
        "got: {events:?}"
    );
}

/// A service on two hosts: the hook runs once, on the first host of
/// the service, after the swap on both hosts.
#[tokio::test(start_paused = true)]
async fn service_post_deploy_runs_once_on_the_first_host_after_all_hosts() {
    let cfg = Config::parse_str(
        r#"
hosts:
  - { address: web-1, user: deploy }
  - { address: web-2, user: deploy }
  - { address: web-3, user: deploy }
services:
  - name: api
    image: registry.example.com/api
    tag: v1
    hosts: [web-2, web-3]
    run: { port: 3000, healthcheck_path: /health }
    post_deploy:
      - name: smoke
        image: registry.example.com/api
        tag: { service: api }
        cmd: ["bin/smoke"]
"#,
    )
    .unwrap();
    let ops = FakeDockerOps::new();
    // Prepare on both hosts, then start on both hosts.
    for _ in 0..2 {
        ops.push_pull_image(Ok(()));
        ops.push_list_containers(Ok(Vec::new()));
        ops.push_force_remove(Ok(()));
        ops.push_create_container(Ok("id".into()));
    }
    for _ in 0..2 {
        ops.push_start_container(Ok(()));
        ops.push_healthcheck(Ok(200));
    }
    queue_container_hook(&ops, 0);

    let (result, _) = run_deploy_service(&ops, &cfg, "api", "v1").await;
    result.expect("deploy");

    assert_eq!(one_shot_hosts(&ops), vec!["web-2".to_string()]);
    let calls = ops.calls();
    let last_health = calls
        .iter()
        .rposition(|c| matches!(c, RecordedCall::Healthcheck(h, ..) if h.address == "web-3"))
        .expect("healthcheck on web-3");
    let hook = position(&calls, |c| matches!(c, RecordedCall::RunOneShot(..)));
    assert!(last_health < hook, "got: {calls:?}");
}

/// A new replica that fails its healthcheck: the deploy fails and the
/// hook does not run.
#[tokio::test(start_paused = true)]
async fn service_post_deploy_does_not_run_when_the_healthcheck_fails() {
    let cfg = Config::parse_str(
        r#"
hosts:
  - { address: host-a, user: deploy }
services:
  - name: app-a
    image: registry.example.com/app-a
    tag: latest
    run: { port: 3000, healthcheck_path: /health, healthcheck_timeout: 5s }
    post_deploy:
      - name: smoke
        image: registry.example.com/app-a
        tag: { service: app-a }
        cmd: ["bin/smoke"]
"#,
    )
    .unwrap();
    let ops = FakeDockerOps::new();
    queue_replica(&ops, Vec::new(), false);

    let (result, events) = run_deploy_service(&ops, &cfg, "app-a", "v2").await;
    assert!(
        matches!(result, Err(DeployError::Healthcheck { .. })),
        "{result:?}"
    );
    assert!(one_shot_hosts(&ops).is_empty(), "got: {:?}", ops.calls());
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, DeployEvent::HookStarted { .. })),
        "got: {events:?}"
    );
}

/// A service hook gets `YOINK_SERVICE` and `YOINK_TAG`.
#[tokio::test(start_paused = true)]
async fn service_post_deploy_gets_the_service_and_the_tag() {
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("env");
    let cfg = Config::parse_str(&format!(
        r#"
hosts:
  - {{ address: host-a, user: deploy }}
services:
  - name: app-a
    image: registry.example.com/app-a
    tag: latest
    run: {{ port: 3000, healthcheck_path: /health }}
    post_deploy:{}
"#,
        write_env_hook("      ", "record", "$YOINK_SERVICE:$YOINK_TAG", &out)
    ))
    .unwrap();
    let ops = FakeDockerOps::new();
    queue_replica(&ops, Vec::new(), true);

    let (result, _) = run_deploy_service(&ops, &cfg, "app-a", "v7").await;
    result.expect("deploy");
    assert_eq!(std::fs::read_to_string(&out).unwrap(), "app-a:v7");
}

// ── Reconcile: no-op runs, top-level hooks, failures ────────────────

/// Two services in two waves (`web` depends on `api`), each with a
/// post-deploy container hook, and a top-level post-deploy subprocess
/// hook that records `YOINK_DEPLOYED` in `out`.
fn two_wave_config(out: &std::path::Path) -> Config {
    Config::parse_str(&format!(
        r#"
hosts:
  - {{ address: host-a, user: deploy }}
services:
  - name: api
    image: registry.example.com/api
    tag: v1
    run: {{ port: 3000, healthcheck_path: /health, healthcheck_timeout: 5s }}
    post_deploy:
      - name: api-smoke
        image: registry.example.com/api
        tag: {{ service: api }}
        cmd: ["bin/smoke"]
  - name: web
    image: registry.example.com/web
    tag: v2
    depends_on: [api]
    run: {{ port: 3000, healthcheck_path: /health, healthcheck_timeout: 5s }}
hooks:
  post_deploy:{}
"#,
        write_env_hook("    ", "announce", "$YOINK_DEPLOYED", out)
    ))
    .unwrap()
}

/// The top-level hook runs once, after every wave, with the services
/// that got new replicas in `YOINK_DEPLOYED`.
#[tokio::test(start_paused = true)]
async fn top_level_post_deploy_runs_after_every_wave() {
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("deployed");
    let cfg = two_wave_config(&out);
    let ops = reconcile_ops(&cfg, &[Vec::new()]);
    queue_replica(&ops, Vec::new(), true);
    queue_container_hook(&ops, 0);
    queue_replica(&ops, Vec::new(), true);

    let (result, events) = run_reconcile(&ops, &cfg).await;
    result.expect("reconcile");

    assert_eq!(std::fs::read_to_string(&out).unwrap(), "api=v1 web=v2");
    assert_eq!(
        started_hooks(&events),
        vec![
            (
                Some("api".into()),
                "api-smoke".into(),
                HookPhase::PostDeploy
            ),
            (None, "announce".into(), HookPhase::PostDeploy),
        ]
    );
    let last_done = events
        .iter()
        .rposition(|(_, e)| matches!(e, DeployEvent::Done { .. }))
        .expect("Done");
    let announce = events
        .iter()
        .position(|(svc, e)| svc.is_none() && matches!(e, DeployEvent::HookStarted { .. }))
        .expect("top-level hook");
    assert!(last_done < announce, "got: {events:?}");
}

/// A failed service fails the run: the top-level hook does not run,
/// and the hooks of the services in later waves do not run.
#[tokio::test(start_paused = true)]
async fn top_level_post_deploy_does_not_run_when_the_deploy_fails() {
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("deployed");
    let cfg = two_wave_config(&out);
    let ops = reconcile_ops(&cfg, &[Vec::new()]);
    queue_replica(&ops, Vec::new(), false);

    let (result, events) = run_reconcile(&ops, &cfg).await;
    assert!(result.is_err());
    assert!(!out.exists(), "the top-level hook ran");
    assert!(started_hooks(&events).is_empty(), "got: {events:?}");
    assert!(one_shot_hosts(&ops).is_empty());
}

/// A run where every service is at spec starts no replica, so no
/// service hook runs. The top-level hook runs, as the top-level
/// pre-deploy hooks do, with an empty `YOINK_DEPLOYED`.
#[tokio::test(start_paused = true)]
async fn no_op_run_skips_service_post_deploy() {
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("deployed");
    let cfg = two_wave_config(&out);
    let at_spec: Vec<ContainerInfo> = ["api", "web"]
        .iter()
        .map(|name| {
            let svc = cfg.service(name).unwrap();
            let tag = svc.tag.clone().unwrap();
            let hash =
                docker::compute_spec_hash(&build_desired_spec(&cfg, svc, &tag, None).unwrap());
            let container_name = container_name(name, &hash, 0, 1);
            container("host-a", Some(name), &container_name, Some(&hash))
        })
        .collect();
    let ops = reconcile_ops(&cfg, &[at_spec]);

    let (result, events) = run_reconcile(&ops, &cfg).await;
    result.expect("reconcile");

    assert!(one_shot_hosts(&ops).is_empty(), "got: {:?}", ops.calls());
    assert_eq!(
        started_hooks(&events),
        vec![(None, "announce".into(), HookPhase::PostDeploy)]
    );
    assert_eq!(std::fs::read_to_string(&out).unwrap(), "");
}

/// A failed post-deploy hook fails the run, but yoink does not roll
/// back: the new replica keeps running and the old one stays stopped.
/// The top-level hook does not run.
#[tokio::test(start_paused = true)]
async fn post_deploy_failure_fails_the_run_without_rollback() {
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("deployed");
    let cfg = two_wave_config(&out);
    let ops = reconcile_ops(&cfg, &[Vec::new()]);
    let old = container("host-a", Some("api"), "api-0ld0ld0", None);
    queue_replica(&ops, vec![old], true);
    queue_container_hook(&ops, 1);

    let (result, _) = run_reconcile(&ops, &cfg).await;
    let text = result.as_ref().map(|_| ()).unwrap_err().to_string();
    assert!(
        text.starts_with("post-deploy hook \"api-smoke\" of service \"api\" failed: "),
        "{text}"
    );
    let Err(DeployError::Hook {
        name,
        message,
        phase,
        service,
    }) = result
    else {
        panic!("expected a Hook error, got {result:?}");
    };
    assert_eq!(name, "api-smoke");
    assert_eq!(phase, HookPhase::PostDeploy);
    assert_eq!(service.as_deref(), Some("api"));
    assert!(message.contains("smoke test failed"), "{message}");
    assert!(!out.exists(), "the top-level hook ran");

    let calls = ops.calls();
    let hook = position(&calls, |c| matches!(c, RecordedCall::RunOneShot(..)));
    assert!(
        !calls[hook..].iter().any(|c| matches!(
            c,
            RecordedCall::StopContainer(..)
                | RecordedCall::ForceRemoveContainer(..)
                | RecordedCall::StartContainer(..)
                | RecordedCall::CreateContainer(..)
        )),
        "the failed hook changed containers: {calls:?}"
    );
    let stop_old = position(
        &calls,
        |c| matches!(c, RecordedCall::StopContainer(_, n, _) if n == "api-0ld0ld0"),
    );
    assert!(stop_old < hook, "got: {calls:?}");
}

/// A failed top-level post-deploy hook fails the run after every
/// service is live. Nothing is undone.
#[tokio::test(start_paused = true)]
async fn top_level_post_deploy_failure_fails_the_run() {
    let cfg = Config::parse_str(
        r#"
hosts:
  - { address: host-a, user: deploy }
services:
  - name: app-a
    image: registry.example.com/app-a
    tag: v1
    run: { port: 3000, healthcheck_path: /health }
hooks:
  post_deploy:
    - name: notify
      image: registry.example.com/notify
      tag: "1"
      cmd: ["notify"]
"#,
    )
    .unwrap();
    let ops = reconcile_ops(&cfg, &[Vec::new()]);
    queue_replica(&ops, Vec::new(), true);
    queue_container_hook(&ops, 1);

    let (result, events) = run_reconcile(&ops, &cfg).await;
    let text = result.as_ref().map(|_| ()).unwrap_err().to_string();
    assert!(
        text.starts_with("post-deploy hook \"notify\" failed: "),
        "{text}"
    );
    let Err(DeployError::Hook { name, .. }) = result else {
        panic!("expected a Hook error, got {result:?}");
    };
    assert_eq!(name, "notify");
    assert_eq!(one_shot_hosts(&ops), vec!["host-a".to_string()]);
    assert!(
        !events.iter().any(|(_, e)| matches!(
            e,
            DeployEvent::HookFinished {
                phase: HookPhase::PostDeploy,
                ..
            }
        )),
        "got: {events:?}"
    );
    let calls = ops.calls();
    let hook = position(&calls, |c| matches!(c, RecordedCall::RunOneShot(..)));
    assert!(
        !calls[hook..]
            .iter()
            .any(|c| matches!(c, RecordedCall::ForceRemoveContainer(..))),
        "got: {calls:?}"
    );
}

/// Regression: `yoink up` with the default `-c yoink.yaml` gives a config
/// dir of `""`, and every subprocess hook failed with "spawn `sh`: No
/// such file or directory".
#[test]
fn subprocess_hook_cwd_treats_an_empty_config_dir_as_the_current_dir() {
    use std::path::{Path, PathBuf};
    let empty = Path::new("yoink.yaml").parent();
    assert_eq!(super::subprocess_hook_cwd(empty, None), PathBuf::from("."));
    assert_eq!(
        super::subprocess_hook_cwd(empty, Some(Path::new("infra"))),
        PathBuf::from("./infra")
    );
    assert_eq!(super::subprocess_hook_cwd(None, None), PathBuf::from("."));
    assert_eq!(
        super::subprocess_hook_cwd(Some(Path::new("/srv/app")), Some(Path::new("tf"))),
        PathBuf::from("/srv/app/tf")
    );
    assert_eq!(
        super::subprocess_hook_cwd(Some(Path::new("/srv/app")), Some(Path::new("/opt/x"))),
        PathBuf::from("/opt/x")
    );
}

/// A reconcile of `routed_config`, scoped to `api`, on a host in the
/// stateful mode of the fake: the proxy, the relay and `OLD_API` run.
/// The relay answers on `relay`.
fn routed_reconcile_ops(cfg: &Config, relay: &FakeCaddy) -> FakeDockerOps {
    let ops = FakeDockerOps::new();
    for _ in cfg.networks() {
        ops.push_ensure_network(Ok(false));
    }
    ops.set_inspect(crate::docker_ops::ContainerDetail {
        name: crate::proxy::relay::RELAY_NAME.into(),
        ports: vec![format!("{RELAY_HOST_PORT}:2020/tcp")],
        ..Default::default()
    });
    ops.forward_loopback_to(RELAY_HOST_PORT, relay.port);
    ops.set_host_containers(
        "host-a",
        vec![
            container(
                "host-a",
                Some(crate::config::PROXY_SERVICE_NAME),
                "yoink-proxy-x",
                None,
            ),
            container("host-a", None, crate::proxy::relay::RELAY_NAME, None),
            container("host-a", Some("api"), OLD_API, None),
        ],
    );
    ops.mark_image_present("registry.example.com/api", "latest");
    ops.push_healthcheck(Ok(200));
    ops
}

/// A failed post-deploy hook does not skip the final Caddy push of the
/// run: the push of another service in the wave can route to a stopped
/// replica, and the final push repairs it. Then the run fails with the
/// error of the hook.
#[tokio::test]
async fn failed_post_deploy_hook_still_sends_the_final_caddy_push() {
    let cfg = routed_config();
    let relay = FakeCaddy::start();
    let ops = routed_reconcile_ops(&cfg, &relay);
    ops.push_pull_image(Ok(()));
    ops.push_remove_stopped(Ok(StoppedRemoval::Absent));
    ops.push_one_shot(Ok(exit(1)));

    let mut sink = |_: Option<&str>, _: DeployEvent| {};
    let result = reconcile(
        &ops,
        &cfg,
        &BTreeMap::new(),
        Some(&["api".to_string()]),
        None,
        &mut sink,
    )
    .await;

    let Err(DeployError::Hook { name, .. }) = result else {
        panic!("expected a Hook error, got {result:?}");
    };
    assert_eq!(name, "smoke");
    // The push of the swap, the push before the hook, the final push.
    assert_eq!(relay.loads().len(), 3, "calls: {:?}", ops.calls());
    let calls = ops.calls();
    let hook = position(&calls, |c| matches!(c, RecordedCall::RunOneShot(..)));
    assert!(
        calls[hook..].iter().any(
            |c| matches!(c, RecordedCall::ListContainersByLabel(_, l) if l == "yoink.service=api")
        ),
        "no push after the hook: {calls:?}"
    );
}

/// Regression: a container hook with `tag: { service: X }` pulled from
/// the registry each time. With an image that is on the host only (a
/// `build:` service, `--no-registry`), the pull failed. Now the hook
/// uses the image when it is present, as the deploy of the service does.
#[tokio::test(start_paused = true)]
async fn service_tag_hook_uses_a_present_image_without_a_pull() {
    let cfg = Config::parse_str(
        r#"
hosts:
  - { address: host-a, user: deploy }
services:
  - name: app-a
    image: registry.example.com/app-a
    tag: latest
    run: { port: 3000, healthcheck_path: /health }
    post_deploy:
      - name: smoke
        image: registry.example.com/app-a
        tag: { service: app-a }
        cmd: ["bin/smoke"]
"#,
    )
    .unwrap();
    let ops = FakeDockerOps::new();
    ops.mark_image_present("registry.example.com/app-a", "v2");
    // No pull is queued: a pull fails the test.
    ops.push_list_containers(Ok(Vec::new()));
    ops.push_force_remove(Ok(()));
    ops.push_create_container(Ok("id".into()));
    ops.push_start_container(Ok(()));
    ops.push_healthcheck(Ok(200));
    ops.push_remove_stopped(Ok(StoppedRemoval::Absent));
    ops.push_one_shot(Ok(exit(0)));

    let (result, _) = run_deploy_service(&ops, &cfg, "app-a", "v2").await;
    result.expect("deploy");
    assert!(
        !ops.calls()
            .iter()
            .any(|c| matches!(c, RecordedCall::PullImage(..))),
        "got: {:?}",
        ops.calls()
    );
    assert_eq!(one_shot_hosts(&ops), vec!["host-a".to_string()]);
}

/// A hook with a literal tag still pulls each time: the tag can move.
#[tokio::test(start_paused = true)]
async fn literal_tag_hook_pulls_also_when_the_image_is_present() {
    let cfg = Config::parse_str(
        r#"
hosts:
  - { address: host-a, user: deploy }
services:
  - name: app-a
    image: registry.example.com/app-a
    tag: latest
    run: { port: 3000, healthcheck_path: /health }
    post_deploy:
      - name: purge
        image: registry.example.com/purge
        tag: latest
        cmd: ["purge"]
"#,
    )
    .unwrap();
    let ops = FakeDockerOps::new();
    ops.mark_image_present("registry.example.com/purge", "latest");
    queue_replica(&ops, Vec::new(), true);
    queue_container_hook(&ops, 0);

    let (result, _) = run_deploy_service(&ops, &cfg, "app-a", "v2").await;
    result.expect("deploy");
    assert!(
        ops.calls().iter().any(
            |c| matches!(c, RecordedCall::PullImage(_, image, _) if image == "registry.example.com/purge")
        ),
        "got: {:?}",
        ops.calls()
    );
}

// ── Output of a subprocess hook ──────────────────────────────────────

/// Run the subprocess hook `cmd` with the capture of the TUI, and
/// return its result and the lines of its `HookOutput` events.
async fn run_captured(cmd: &str) -> (Result<(), DeployError>, Vec<String>) {
    let cfg = Config::parse_str(&format!(
        r#"
hosts:
  - {{ address: host-a, user: deploy }}
services: []
hooks:
  post_deploy:
    - name: talk
      cmd: ["sh", "-c", {cmd:?}]
"#
    ))
    .unwrap();
    let ops = FakeDockerOps::new();
    let ctx = HookContext {
        ops: &ops,
        config: &cfg,
        secrets: None,
        capture_output: true,
    };
    let mut lines = Vec::new();
    let mut sink = |e: DeployEvent| {
        if let DeployEvent::HookOutput { name, line } = e {
            assert_eq!(name, "talk");
            lines.push(line);
        }
    };
    let hook = &cfg.hooks.post_deploy[0];
    let no_env = BTreeMap::new();
    let run = run_hook(
        ctx,
        HookPhase::PostDeploy,
        None,
        hook,
        "",
        &no_env,
        &mut sink,
    );
    let result = tokio::time::timeout(std::time::Duration::from_secs(20), run)
        .await
        .expect("the hook did not end");
    (result, lines)
}

/// For the TUI, the output of a subprocess hook comes as one event per
/// line, from stdout and stderr, and not on the terminal. A last line
/// without a line end and bytes that are not UTF-8 come through too.
#[tokio::test]
async fn captured_subprocess_output_comes_as_events() {
    let (result, mut lines) =
        run_captured(r"echo out; echo err >&2; printf '\377\n'; printf 'last'").await;
    result.expect("hook");
    lines.sort();
    assert_eq!(lines, vec!["err", "last", "out", "\u{fffd}"]);
}

/// A captured hook gets no stdin: a hook that reads it (here `cat`)
/// must not take the keys of the TUI or wait for them.
#[tokio::test]
async fn captured_subprocess_hook_reads_an_empty_stdin() {
    let (result, lines) = run_captured("cat; echo done").await;
    result.expect("hook");
    assert_eq!(lines, vec!["done"]);
}

/// A failed captured hook still fails, after its output came through.
#[tokio::test]
async fn captured_subprocess_failure_keeps_its_output() {
    let (result, lines) = run_captured("echo why >&2; exit 3").await;
    let Err(DeployError::Hook { message, .. }) = result else {
        panic!("expected a Hook error, got {result:?}");
    };
    assert!(message.contains("with code 3"), "{message}");
    assert_eq!(lines, vec!["why"]);
}

/// A background process of the hook keeps its streams open. The hook
/// still ends when its shell ends, and its own output comes through.
#[tokio::test]
async fn captured_subprocess_hook_ends_without_its_background_process() {
    let started = std::time::Instant::now();
    let (result, lines) = run_captured("sleep 30 & echo started").await;
    result.expect("hook");
    assert_eq!(lines, vec!["started"]);
    assert!(started.elapsed() < std::time::Duration::from_secs(10));
}
