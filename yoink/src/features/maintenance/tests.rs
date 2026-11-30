use super::*;
use crate::config::{ADMIN_RELAY_NAME, INGRESS_NETWORK};
use crate::docker_ops::{ContainerInfo, FakeDockerOps, RecordedCall};
use crate::features::audit::MemorySink;
use crate::proxy::admin::fake_caddy::FakeCaddy;
use crate::proxy::maintenance::{STATE_DIR, STATE_FILE};
use serde_json::Value;

const CONFIG: &str = r#"
hosts:
  - { address: h1, user: root }
  - { address: h2, user: root }
proxy: { email: ops@example.com }
services:
  - name: db
    image: postgres
    tag: "16"
    run: {}
  - name: api
    image: example/api
    tag: v1
    domain: api.example.com
    run: { port: 8080 }
  - name: web
    image: example/web
    tag: v1
    domain: web.example.com
    run: { port: 3000 }
"#;

fn config() -> Config {
    Config::parse_str(CONFIG).expect("config parses")
}

fn container(name: &str, service: Option<&str>) -> ContainerInfo {
    ContainerInfo {
        host: String::new(),
        name: name.into(),
        image: String::new(),
        state: "running".into(),
        status_text: String::new(),
        created_unix: None,
        yoink_service: service.map(Into::into),
        yoink_version: None,
        yoink_spec_hash: None,
        yoink_deployed_by: None,
        yoink_deployed_at: None,
        networks: vec![INGRESS_NETWORK.into()],
        other_labels: std::collections::BTreeMap::new(),
    }
}

fn project(proxy: &str) -> Vec<ContainerInfo> {
    vec![
        container(proxy, Some(PROXY_SERVICE_NAME)),
        container(ADMIN_RELAY_NAME, None),
        container("db-1", Some("db")),
        container("api-1", Some("api")),
        container("web-1", Some("web")),
    ]
}

/// Two hosts with the whole project and a free deploy lock. The relay
/// of h1 reaches a fake Caddy admin API. The tests select h1.
struct World {
    ops: Arc<FakeDockerOps>,
    caddy: FakeCaddy,
}

fn world() -> World {
    let ops = Arc::new(FakeDockerOps::new());
    ops.mark_image_present("alpine", "3.20");
    ops.set_host_containers("h1", project("yoink-proxy-1"));
    ops.set_host_containers("h2", project("yoink-proxy-2"));
    ops.set_inspect(crate::docker_ops::ContainerDetail {
        name: ADMIN_RELAY_NAME.into(),
        ports: vec!["40000:2020/tcp".into()],
        ..Default::default()
    });
    let caddy = FakeCaddy::start();
    ops.forward_loopback_to(40000, caddy.port);
    World { ops, caddy }
}

fn h(address: &str) -> Host {
    Host {
        address: address.into(),
        user: "root".into(),
        port: None,
    }
}

fn state_path() -> String {
    format!("{STATE_DIR}/{STATE_FILE}")
}

/// The services in the state file on `host`.
fn state_on(ops: &FakeDockerOps, host: &str) -> Vec<String> {
    ops.container_file(host, &state_path())
        .map(|bytes| {
            let v: Value = serde_json::from_slice(&bytes).unwrap();
            v["services"]
                .as_object()
                .map(|m| m.keys().cloned().collect())
                .unwrap_or_default()
        })
        .unwrap_or_default()
}

struct Audit {
    host: Arc<MemorySink>,
    operator: Arc<MemorySink>,
    run: MaintenanceAudit,
}

fn audit() -> Audit {
    let host = Arc::new(MemorySink::new());
    let operator = Arc::new(MemorySink::new());
    let run = MaintenanceAudit::new(
        RunContext::new("maintenance"),
        host.clone(),
        operator.clone(),
    );
    Audit {
        host,
        operator,
        run,
    }
}

async fn change(
    ops: &Arc<FakeDockerOps>,
    req: &MaintenanceRequest,
    what: &Change,
) -> (Vec<HostReport>, Audit) {
    let audit = audit();
    let dyn_ops: Arc<dyn DockerOps> = ops.clone();
    let reports = run(&dyn_ops, &config(), req, what, None, &audit.run, &|_| {})
        .await
        .expect("maintenance runs");
    (reports, audit)
}

fn only_h1() -> MaintenanceRequest {
    MaintenanceRequest {
        host: Some("h1".into()),
        ..MaintenanceRequest::default()
    }
}

fn web_on_h1() -> MaintenanceRequest {
    MaintenanceRequest {
        services: vec!["web".into()],
        host: Some("h1".into()),
    }
}

fn on(message: Option<&str>) -> Change {
    Change::On {
        message: message.map(str::to_string),
    }
}

/// The last handler of the route for `domain` in `config`.
fn handler_for<'a>(config: &'a Value, domain: &str) -> &'a Value {
    config
        .pointer("/apps/http/servers/main/routes")
        .and_then(Value::as_array)
        .and_then(|routes| {
            routes
                .iter()
                .find(|r| r["match"][0]["host"] == serde_json::json!([domain]))
        })
        .and_then(|r| r["handle"].as_array())
        .and_then(|h| h.last())
        .unwrap_or_else(|| panic!("no route for {domain} in {config:#}"))
}

fn position(calls: &[RecordedCall], wanted: impl Fn(&RecordedCall) -> bool) -> usize {
    calls
        .iter()
        .position(wanted)
        .unwrap_or_else(|| panic!("no such call in {calls:?}"))
}

fn on_host(c: &RecordedCall, address: &str) -> bool {
    match c {
        RecordedCall::CreateContainer(h, _) | RecordedCall::WriteContainerFile(h, ..) => {
            h.address == address
        }
        _ => false,
    }
}

/// `on` writes the state, then pushes the 503 routes, both under the
/// deploy lock, and records the event.
#[tokio::test]
async fn on_writes_the_state_and_pushes_the_page_under_the_lock() {
    let w = world();
    let (reports, audit) = change(&w.ops, &only_h1(), &on(Some("back at 14:00"))).await;
    assert_eq!(
        reports,
        [HostReport {
            host: "h1".into(),
            services: vec!["api".into(), "web".into()],
            error: None,
        }]
    );
    assert_eq!(state_on(&w.ops, "h1"), ["api", "web"]);

    let loads = w.caddy.loads();
    assert_eq!(loads.len(), 1);
    for domain in ["api.example.com", "web.example.com"] {
        let page = handler_for(&loads[0], domain);
        assert_eq!(page["handler"], "static_response");
        assert_eq!(page["status_code"], serde_json::json!(503));
        assert!(page["body"].as_str().unwrap().contains("back at 14:00"));
    }

    let calls = w.ops.calls();
    let lock = position(
        &calls,
        |c| matches!(c, RecordedCall::CreateContainer(h, n) if h.address == "h1" && n == lock::LOCK_NAME),
    );
    let write = position(&calls, |c| {
        matches!(c, RecordedCall::WriteContainerFile(..))
    });
    let push = position(&calls, |c| matches!(c, RecordedCall::ForwardLoopback(..)));
    let release = position(&calls, |c| {
        matches!(c, RecordedCall::ForceRemoveContainer(h, n)
            if h.address == "h1" && n == "yoink-deploy-lock-id")
    });
    assert!(lock < write && write < push && push < release, "{calls:?}");
    // h2 is not selected: no lock, no write.
    assert!(!calls.iter().any(|c| on_host(c, "h2")), "{calls:?}");

    let kinds: Vec<AuditEventKind> = audit
        .host
        .events()
        .await
        .into_iter()
        .map(|e| e.kind)
        .collect();
    assert_eq!(
        kinds,
        [
            AuditEventKind::LockAcquired,
            AuditEventKind::MaintenanceOn {
                services: vec!["api".into(), "web".into()],
                message: Some("back at 14:00".into()),
            },
            AuditEventKind::LockReleased,
        ]
    );
    let operator: Vec<AuditEventKind> = audit
        .operator
        .events()
        .await
        .into_iter()
        .map(|e| e.kind)
        .collect();
    assert!(
        matches!(
            &operator[..],
            [
                AuditEventKind::RunStarted { command, .. },
                AuditEventKind::RunFinished { ok: true, .. },
            ] if command == "maintenance on"
        ),
        "{operator:?}"
    );
}

/// `on --service web`: only `web` answers 503, `api` still proxies.
/// Then `off` routes `web` to its container again.
#[tokio::test]
async fn on_and_off_for_one_service() {
    let w = world();
    let (reports, _) = change(&w.ops, &web_on_h1(), &on(None)).await;
    assert_eq!(reports[0].error, None);
    let loaded = w.caddy.loads().pop().unwrap();
    assert_eq!(handler_for(&loaded, "web.example.com")["status_code"], 503);
    assert_eq!(
        handler_for(&loaded, "api.example.com")["handler"],
        "reverse_proxy"
    );

    let (reports, audit) = change(&w.ops, &web_on_h1(), &Change::Off).await;
    assert_eq!(reports[0].services, ["web"]);
    assert!(state_on(&w.ops, "h1").is_empty());
    let loaded = w.caddy.loads().pop().unwrap();
    let web = handler_for(&loaded, "web.example.com");
    assert_eq!(web["handler"], "reverse_proxy");
    assert_eq!(
        web["upstreams"],
        serde_json::json!([{"dial": "web-1:3000"}])
    );
    let off = AuditEventKind::MaintenanceOff {
        services: vec!["web".into()],
    };
    assert!(audit.host.events().await.iter().any(|e| e.kind == off));
}

/// The Caddy push of a `yoink up` (here after a deploy of a new proxy
/// container) reads the state, so it keeps the 503 route.
#[tokio::test]
async fn the_push_of_a_deploy_keeps_the_page() {
    let w = world();
    change(&w.ops, &web_on_h1(), &on(None)).await;
    // A deploy recreated the proxy: the volume, and the state, stay.
    w.ops.set_host_containers("h1", project("yoink-proxy-new"));
    crate::deploy::push_caddy_config_without(&*w.ops, &h("h1"), &config(), None, &BTreeSet::new())
        .await
        .expect("push");
    let loaded = w.caddy.loads().pop().unwrap();
    assert_eq!(handler_for(&loaded, "web.example.com")["status_code"], 503);
    assert_eq!(
        handler_for(&loaded, "api.example.com")["handler"],
        "reverse_proxy"
    );
    assert!(w.ops.calls().contains(&RecordedCall::ReadContainerFile(
        h("h1"),
        "yoink-proxy-new".into(),
        state_path(),
    )));
}

#[tokio::test]
async fn up_warns_while_maintenance_is_on() {
    let w = world();
    let cfg = config();
    assert!(up_check(&*w.ops, &cfg).await.unwrap().is_empty());
    change(&w.ops, &web_on_h1(), &on(None)).await;
    assert_eq!(
        up_check(&*w.ops, &cfg).await.unwrap(),
        [
            "warning: [h1] maintenance is on for web: this deploy keeps the 503 page. Run \
          `yoink maintenance off` to route requests to the services again"
        ]
    );
    change(&w.ops, &only_h1(), &Change::Off).await;
    assert!(up_check(&*w.ops, &cfg).await.unwrap().is_empty());
}

/// `yoink up` stops when yoink cannot read the state of a proxy host:
/// each push of the deploy would fail after it replaced containers.
/// The check only reads, so it changes no container.
#[tokio::test]
async fn up_stops_when_the_state_is_not_valid() {
    let w = world();
    w.ops.set_container_file("h2", &state_path(), b"{");
    let error = up_check(&*w.ops, &config()).await.unwrap_err();
    assert!(
        error.starts_with("[h2] could not read the maintenance state"),
        "{error}"
    );
    assert!(
        error.contains("`yoink maintenance off --reset --host h2`"),
        "{error}"
    );
    assert!(
        error.contains("stops before it changes a container"),
        "{error}"
    );
    assert!(
        w.ops.calls().iter().all(|c| matches!(
            c,
            RecordedCall::ListContainersByLabel(..) | RecordedCall::ReadContainerFile(..)
        )),
        "{:?}",
        w.ops.calls()
    );
}

#[tokio::test]
async fn status_shows_each_host_and_service() {
    let w = world();
    w.ops
        .set_host_containers("h2", vec![container(ADMIN_RELAY_NAME, None)]);
    w.ops.set_container_file(
        "h1",
        &state_path(),
        br#"{"version": 1, "services": {"web": {"since": "2026-11-30T09:00:00Z",
            "by": "ops@laptop", "message": "back soon"},
            "gone": {"since": "2026-11-29T09:00:00Z", "by": "ops@ci"}}}"#,
    );
    let all = status(&*w.ops, &config(), &MaintenanceRequest::default())
        .await
        .unwrap();
    assert_eq!(
        format_status(&all),
        "HOST  SERVICE  STATE                            SINCE                 BY          MESSAGE\n\
         h1    api      off\n\
         h1    web      on                               2026-11-30T09:00:00Z  ops@laptop  back soon\n\
         h1    gone     on (not in the config)           2026-11-29T09:00:00Z  ops@ci\n\
         h2    -        unknown: the proxy does not run"
    );
    // With --service, only the selected services.
    let web = status(&*w.ops, &config(), &web_on_h1()).await.unwrap();
    assert_eq!(
        format_status(&web),
        "HOST  SERVICE  STATE  SINCE                 BY          MESSAGE\n\
         h1    web      on     2026-11-30T09:00:00Z  ops@laptop  back soon"
    );
    // Status only reads: no lock.
    assert!(
        !w.ops
            .calls()
            .iter()
            .any(|c| matches!(c, RecordedCall::CreateContainer(..)))
    );
}

/// A `yoink up` holds the lock: nothing changes, and the error says why.
#[tokio::test]
async fn a_held_lock_changes_nothing() {
    let w = world();
    w.ops
        .push_create_container(Err(crate::docker_ops::DockerError::Bollard {
            host: "h1".into(),
            error: bollard::errors::Error::DockerResponseServerError {
                status_code: 409,
                message: "name in use".into(),
            },
        }));
    let mut held = project("yoink-proxy-1");
    held.push(container(lock::LOCK_NAME, None));
    w.ops.set_host_containers("h1", held);
    let (reports, _) = change(&w.ops, &only_h1(), &on(None)).await;
    let error = reports[0].error.as_deref().unwrap();
    assert!(error.contains("could not get the deploy lock"), "{error}");
    assert!(error.contains("`yoink up` can be in progress"), "{error}");
    assert_eq!(w.ops.container_file("h1", &state_path()), None);
    assert!(w.caddy.loads().is_empty());
}

/// A lock step that fails for another reason shows the raw error, not
/// the guess that a `yoink up` runs.
#[tokio::test]
async fn a_lock_failure_shows_the_raw_error() {
    let w = world();
    w.ops
        .push_create_container(Err(crate::docker_ops::DockerError::Invalid(
            "disk full".into(),
        )));
    let (reports, _) = change(&w.ops, &only_h1(), &on(None)).await;
    let error = reports[0].error.as_deref().unwrap();
    assert!(error.contains("disk full"), "{error}");
    assert!(error.contains("Nothing changed on this host"), "{error}");
    assert!(!error.contains("in progress"), "{error}");
    assert_eq!(w.ops.container_file("h1", &state_path()), None);
}

/// A second `on` keeps the time and the operator of the first. Without
/// `--message`, it keeps the message too.
#[tokio::test]
async fn a_second_on_keeps_since_and_by() {
    let w = world();
    w.ops.set_container_file(
        "h1",
        &state_path(),
        br#"{"version": 1, "services": {"web": {"since": "2026-11-30T09:00:00Z",
            "by": "ops@laptop", "message": "back soon"}}}"#,
    );
    let entry = |ops: &FakeDockerOps| -> Value {
        serde_json::from_slice::<Value>(&ops.container_file("h1", &state_path()).unwrap()).unwrap()
            ["services"]["web"]
            .clone()
    };
    change(&w.ops, &web_on_h1(), &on(None)).await;
    assert_eq!(
        entry(&w.ops),
        serde_json::json!({"since": "2026-11-30T09:00:00Z", "by": "ops@laptop",
            "message": "back soon"})
    );
    change(&w.ops, &web_on_h1(), &on(Some("back at 15:00"))).await;
    assert_eq!(
        entry(&w.ops),
        serde_json::json!({"since": "2026-11-30T09:00:00Z", "by": "ops@laptop",
            "message": "back at 15:00"})
    );
}

#[tokio::test]
async fn a_disabled_proxy_has_its_own_error() {
    let cfg = Config::parse_str(&CONFIG.replace(
        "proxy: { email: ops@example.com }",
        "proxy: { enabled: false }",
    ))
    .unwrap();
    let w = world();
    let error = status(&*w.ops, &cfg, &MaintenanceRequest::default())
        .await
        .unwrap_err();
    assert!(matches!(error, MaintenanceError::ProxyDisabled), "{error}");
    assert!(
        error.to_string().contains("`proxy.enabled: false`"),
        "{error}"
    );
}

/// Caddy rejects the push: yoink writes the old state back, so the next
/// `yoink up` does not turn the page on.
#[tokio::test]
async fn a_failed_push_writes_the_old_state_back() {
    let w = world();
    w.caddy.load_statuses(&[400]);
    let (reports, _) = change(&w.ops, &only_h1(), &on(None)).await;
    let error = reports[0].error.as_deref().unwrap();
    assert!(error.contains("push Caddy config"), "{error}");
    assert!(
        error.contains("wrote the old maintenance state back and pushed it again"),
        "{error}"
    );
    assert!(state_on(&w.ops, "h1").is_empty());
}

/// Caddy loads the 503 routes, then the route count check fails. The
/// second push, for the old state, routes the services again.
#[tokio::test]
async fn a_push_that_applied_and_failed_is_pushed_again_for_the_old_state() {
    let w = world();
    w.caddy.report_routes_once(99);
    let (reports, _) = change(&w.ops, &web_on_h1(), &on(None)).await;
    let error = reports[0].error.as_deref().unwrap();
    assert!(error.contains("route count mismatch"), "{error}");
    assert!(error.contains("so nothing changed"), "{error}");
    assert!(state_on(&w.ops, "h1").is_empty());
    let loads = w.caddy.loads();
    assert_eq!(loads.len(), 2);
    assert_eq!(
        handler_for(&loads[0], "web.example.com")["status_code"],
        503
    );
    assert_eq!(
        handler_for(&loads[1], "web.example.com")["handler"],
        "reverse_proxy"
    );
}

/// The second push fails too: the error says that Caddy and the state
/// can disagree, and what to run.
#[tokio::test]
async fn a_failed_second_push_says_that_caddy_and_the_state_can_disagree() {
    let w = world();
    w.caddy.report_routes_once(99);
    w.caddy.load_statuses(&[200, 400]);
    let (reports, _) = change(&w.ops, &web_on_h1(), &on(None)).await;
    let error = reports[0].error.as_deref().unwrap();
    assert!(error.contains("failed too"), "{error}");
    assert!(
        error.contains("Caddy and the maintenance state can disagree"),
        "{error}"
    );
    assert!(error.contains("`yoink up`"), "{error}");
    assert!(!error.contains("nothing changed"), "{error}");
    assert!(state_on(&w.ops, "h1").is_empty());
}

#[tokio::test]
async fn the_proxy_must_run() {
    let w = world();
    w.ops
        .set_host_containers("h1", vec![container("web-1", Some("web"))]);
    let (reports, _) = change(&w.ops, &only_h1(), &on(None)).await;
    let error = reports[0].error.as_deref().unwrap();
    assert!(
        error.contains("the proxy does not run on this host"),
        "{error}"
    );
}

#[tokio::test]
async fn unknown_services_and_hosts_are_errors() {
    let w = world();
    let dyn_ops: Arc<dyn DockerOps> = w.ops.clone();
    let audit = audit();
    let cfg = config();
    let error = |req: MaintenanceRequest| {
        let dyn_ops = dyn_ops.clone();
        let (audit, cfg) = (&audit, &cfg);
        async move {
            run(&dyn_ops, cfg, &req, &on(None), None, &audit.run, &|_| {})
                .await
                .unwrap_err()
                .to_string()
        }
    };
    let not_routed = error(MaintenanceRequest {
        services: vec!["db".into()],
        ..MaintenanceRequest::default()
    })
    .await;
    assert!(
        not_routed.contains("\"db\" is not a routed service"),
        "{not_routed}"
    );
    assert!(not_routed.contains("routed: api, web"), "{not_routed}");
    let unknown_host = error(MaintenanceRequest {
        host: Some("h9".into()),
        ..MaintenanceRequest::default()
    })
    .await;
    assert!(unknown_host.contains("h9"), "{unknown_host}");
    assert!(w.ops.calls().is_empty());
}

/// A state file that yoink cannot read stops `on`, `off` and each Caddy
/// push. Each error names `off --reset`.
#[tokio::test]
async fn a_state_file_that_is_not_valid_names_the_reset() {
    let w = world();
    w.ops.set_container_file("h1", &state_path(), b"{\"vers");
    for what in [on(None), Change::Off] {
        let (reports, _) = change(&w.ops, &only_h1(), &what).await;
        let error = reports[0].error.as_deref().unwrap();
        assert!(error.contains("is not valid"), "{error}");
        assert!(
            error.contains("`yoink maintenance off --reset --host h1`"),
            "{error}"
        );
    }
    let push = crate::deploy::push_caddy_config_without(
        &*w.ops,
        &h("h1"),
        &config(),
        None,
        &BTreeSet::new(),
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(
        push.contains("`yoink maintenance off --reset --host h1`"),
        "{push}"
    );
    assert!(w.caddy.loads().is_empty());
    // Nothing replaced the file.
    assert_eq!(
        w.ops.container_file("h1", &state_path()).as_deref(),
        Some(&b"{\"vers"[..])
    );
}

/// `off --reset` replaces a state file that yoink cannot read with the
/// empty state, and routes each service again.
#[tokio::test]
async fn reset_replaces_a_state_file_that_is_not_valid() {
    let w = world();
    w.ops
        .set_container_file("h1", &state_path(), br#"{"version": 9}"#);
    let (reports, audit) = change(&w.ops, &only_h1(), &Change::Reset).await;
    assert_eq!(reports[0].error, None);
    assert_eq!(reports[0].services, ["api", "web"]);
    let file: Value =
        serde_json::from_slice(&w.ops.container_file("h1", &state_path()).unwrap()).unwrap();
    assert_eq!(file["services"], serde_json::json!({}));
    let loaded = w.caddy.loads().pop().unwrap();
    for domain in ["api.example.com", "web.example.com"] {
        assert_eq!(handler_for(&loaded, domain)["handler"], "reverse_proxy");
    }
    let off = AuditEventKind::MaintenanceOff {
        services: vec!["api".into(), "web".into()],
    };
    assert!(audit.host.events().await.iter().any(|e| e.kind == off));
}

/// The push of a reset fails: yoink does not write the file that was
/// not valid back.
#[tokio::test]
async fn a_failed_reset_keeps_the_empty_state() {
    let w = world();
    w.ops.set_container_file("h1", &state_path(), b"not json");
    w.caddy.load_statuses(&[400]);
    let (reports, _) = change(&w.ops, &only_h1(), &Change::Reset).await;
    let error = reports[0].error.as_deref().unwrap();
    assert!(error.contains("keeps the empty state"), "{error}");
    let file: Value =
        serde_json::from_slice(&w.ops.container_file("h1", &state_path()).unwrap()).unwrap();
    assert_eq!(file["services"], serde_json::json!({}));
}

#[tokio::test]
async fn reset_takes_no_service() {
    let w = world();
    let dyn_ops: Arc<dyn DockerOps> = w.ops.clone();
    let audit = audit();
    let error = run(
        &dyn_ops,
        &config(),
        &web_on_h1(),
        &Change::Reset,
        None,
        &audit.run,
        &|_| {},
    )
    .await
    .unwrap_err();
    assert!(
        matches!(error, MaintenanceError::ResetWithService),
        "{error}"
    );
    assert!(w.ops.calls().is_empty());
}

/// Another config shares h1 and its proxy. The push of this config
/// renders only its own routes, so `on` and `off` refuse, as a scoped
/// `yoink down` does, and the entry of the other config stays.
#[tokio::test]
async fn a_proxy_shared_with_another_config_refuses() {
    let w = world();
    let mut shared = project("yoink-proxy-1");
    shared.push(container("shop-1", Some("shop")));
    w.ops.set_host_containers("h1", shared);
    let file = br#"{"version": 1, "services": {"shop": {"since": "2026-11-30T09:00:00Z", "by": "ops@ci"}}}"#;
    w.ops.set_container_file("h1", &state_path(), file);
    for what in [on(None), Change::Off, Change::Reset] {
        let (reports, audit) = change(&w.ops, &only_h1(), &what).await;
        let error = reports[0].error.as_deref().unwrap();
        assert!(
            error.contains(
                "refuse: the proxy on this host can also route services that this \
                 config does not declare (shop)"
            ),
            "{error}"
        );
        assert!(error.contains("run `yoink prune` first"), "{error}");
        assert!(error.contains("Nothing changed on this host"), "{error}");
        assert!(!audit.host.events().await.iter().any(|e| matches!(
            e.kind,
            AuditEventKind::MaintenanceOn { .. } | AuditEventKind::MaintenanceOff { .. }
        )));
    }
    assert_eq!(state_on(&w.ops, "h1"), ["shop"]);
    assert!(w.caddy.loads().is_empty());
    assert!(
        !w.ops
            .calls()
            .iter()
            .any(|c| matches!(c, RecordedCall::WriteContainerFile(..)))
    );
}

/// An unscoped `off` removes the entry of a service that no config on
/// the host has any more: no container carries its label.
#[tokio::test]
async fn an_unscoped_off_removes_a_leftover_entry() {
    let w = world();
    let file = br#"{"version": 1, "services": {
        "gone": {"since": "2026-11-30T09:00:00Z", "by": "ops@ci"},
        "web": {"since": "2026-11-30T09:00:00Z", "by": "ops@ci"}}}"#;
    w.ops.set_container_file("h1", &state_path(), file);
    let (reports, _) = change(&w.ops, &only_h1(), &Change::Off).await;
    assert_eq!(reports[0].error, None);
    assert_eq!(reports[0].services, ["gone", "web"]);
    assert!(state_on(&w.ops, "h1").is_empty());
}

/// The `caddy_extra_json:` hint comes only when Caddy bounces the load,
/// not when yoink cannot read the maintenance state.
#[tokio::test]
async fn the_caddy_extra_json_hint_is_only_for_a_bounced_load() {
    let cfg = Config::parse_str(&CONFIG.replace(
        "domain: web.example.com",
        "domain: web.example.com\n    caddy_extra_json: '{\"handler\": \"headers\"}'",
    ))
    .unwrap();
    let w = world();
    let push = || async {
        crate::deploy::push_caddy_config_without(&*w.ops, &h("h1"), &cfg, None, &BTreeSet::new())
            .await
            .unwrap_err()
            .to_string()
    };
    w.caddy.load_statuses(&[400]);
    let bounced = push().await;
    assert!(
        bounced.contains("hint: services with caddy_extra_json: web"),
        "{bounced}"
    );
    w.ops.set_container_file("h1", &state_path(), b"not json");
    let unreadable = push().await;
    assert!(unreadable.contains("is not valid"), "{unreadable}");
    assert!(!unreadable.contains("caddy_extra_json"), "{unreadable}");
}
