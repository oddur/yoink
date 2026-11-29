use super::*;
use crate::config::{ADMIN_NETWORK, ADMIN_RELAY_NAME, CADDY_CONFIG_VOLUME, INGRESS_NETWORK};
use crate::docker_ops::{FakeDockerOps, NetworkDetail, RecordedCall};
use crate::features::audit::MemorySink;

const CONFIG: &str = r#"
hosts:
  - { address: h1, user: root }
proxy: { email: ops@example.com }
services:
  - name: db
    image: postgres
    tag: "16"
    run:
      drain_timeout: 20s
      volumes: ["pgdata:/var/lib/postgresql/data"]
      binds: ["/srv/backup:/backup"]
  - name: api
    image: example/api
    tag: v1
    depends_on: [db]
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

fn two_hosts() -> Config {
    Config::parse_str(&CONFIG.replace(
        "  - { address: h1, user: root }\n",
        "  - { address: h1, user: root }\n  - { address: h2, user: root }\n",
    ))
    .expect("config parses")
}

fn container(name: &str, service: Option<&str>, state: &str, networks: &[&str]) -> ContainerInfo {
    ContainerInfo {
        host: "h1".into(),
        name: name.into(),
        image: String::new(),
        state: state.into(),
        status_text: String::new(),
        created_unix: None,
        yoink_service: service.map(Into::into),
        yoink_version: None,
        yoink_spec_hash: None,
        yoink_deployed_by: None,
        yoink_deployed_at: None,
        networks: networks.iter().map(|n| (*n).to_string()).collect(),
        other_labels: std::collections::BTreeMap::new(),
    }
}

/// A host that runs the whole project, with a stopped old `db`
/// container and a leaked probe.
fn project() -> Vec<ContainerInfo> {
    vec![
        container(
            "yoink-proxy-abc1234",
            Some(PROXY_SERVICE_NAME),
            "running",
            &[INGRESS_NETWORK],
        ),
        container(ADMIN_RELAY_NAME, None, "running", &[ADMIN_NETWORK]),
        container("db-1111111", Some("db"), "running", &["yoink"]),
        container("db-0000000", Some("db"), "exited", &["yoink"]),
        container(
            "api-2222222",
            Some("api"),
            "running",
            &["yoink", INGRESS_NETWORK],
        ),
        container(
            "web-3333333",
            Some("web"),
            "running",
            &["yoink", INGRESS_NETWORK],
        ),
        container("yoink-probe-api-1", None, "exited", &["yoink"]),
    ]
}

/// A fake whose hosts hold `project()`, whose networks exist, and
/// on which the deploy lock is free.
fn fake(hosts: &[&str]) -> Arc<FakeDockerOps> {
    let ops = Arc::new(FakeDockerOps::new());
    ops.mark_image_present("alpine", "3.20");
    for h in hosts {
        ops.set_host_containers(h, project());
    }
    for n in ["yoink", INGRESS_NETWORK] {
        ops.set_network(n, NetworkDetail::default());
    }
    for h in hosts {
        ops.set_host_volumes(h, &["pgdata", CADDY_CONFIG_VOLUME, "yoink_caddy_data"]);
    }
    let (k, v) = crate::deploy::network::ADMIN_NETWORK_LABEL;
    ops.set_network(
        ADMIN_NETWORK,
        NetworkDetail {
            labels: [(k.to_string(), v.to_string())].into(),
            ..NetworkDetail::default()
        },
    );
    ops
}

struct Audit {
    host: Arc<MemorySink>,
    operator: Arc<MemorySink>,
    down: DownAudit,
}

fn audit() -> Audit {
    let host = Arc::new(MemorySink::new());
    let operator = Arc::new(MemorySink::new());
    let down = DownAudit {
        ctx: RunContext::new("down"),
        host: host.clone(),
        operator: operator.clone(),
    };
    Audit {
        host,
        operator,
        down,
    }
}

async fn run_down(
    ops: &Arc<FakeDockerOps>,
    config: &Config,
    req: &DownRequest,
) -> (DownReport, Audit) {
    let audit = audit();
    let dyn_ops: Arc<dyn DockerOps> = ops.clone();
    let report = run(&dyn_ops, config, req, None, &audit.down, &|_| {})
        .await
        .expect("down runs");
    (report, audit)
}

fn position(calls: &[RecordedCall], wanted: &RecordedCall) -> usize {
    calls
        .iter()
        .position(|c| c == wanted)
        .unwrap_or_else(|| panic!("no {wanted:?} in {calls:?}"))
}

fn removed_names(calls: &[RecordedCall], host: &str) -> Vec<String> {
    calls
        .iter()
        .filter_map(|c| match c {
            RecordedCall::ForceRemoveContainer(h, name)
                if h.address == host && name != "yoink-deploy-lock-id" =>
            {
                Some(name.clone())
            }
            _ => None,
        })
        .collect()
}

fn h(address: &str) -> Host {
    Host {
        user: "root".into(),
        address: address.into(),
        port: None,
    }
}

#[tokio::test]
async fn unscoped_down_removes_the_project_and_its_networks() {
    let ops = fake(&["h1"]);
    // Docker lists a container of another project on `yoink`.
    ops.set_network_containers(
        "yoink",
        vec![container("other-app", None, "running", &["yoink"])],
    );
    let (report, _audit) = run_down(&ops, &config(), &DownRequest::default()).await;

    assert_eq!(report.hosts.len(), 1);
    let h1 = &report.hosts[0];
    assert_eq!(h1.error, None);
    assert!(
        !h1.caddy_pushed,
        "an unscoped down removes the proxy, no push"
    );
    assert!(ops.host_containers("h1").is_empty());

    // The edge first, then the dependents before their dependencies,
    // then the helpers.
    let calls = ops.calls();
    let removed = removed_names(&calls, "h1");
    assert_eq!(removed[0], "yoink-proxy-abc1234");
    assert_eq!(removed[1], ADMIN_RELAY_NAME);
    let at = |name: &str| removed.iter().position(|n| n == name).unwrap();
    assert!(at("api-2222222") < at("db-1111111"), "{removed:?}");
    assert_eq!(
        removed.last().map(String::as_str),
        Some("yoink-probe-api-1")
    );
    assert_eq!(removed.len(), 7);

    // A running container stops with its drain. A stopped one and a
    // helper are only removed.
    let stop = RecordedCall::StopContainer(h("h1"), "db-1111111".into(), Duration::from_secs(20));
    assert!(
        position(&calls, &stop)
            < position(
                &calls,
                &RecordedCall::ForceRemoveContainer(h("h1"), "db-1111111".into())
            )
    );
    let stopped: Vec<&str> = calls
        .iter()
        .filter_map(|c| match c {
            RecordedCall::StopContainer(_, name, _) => Some(name.as_str()),
            _ => None,
        })
        .collect();
    assert!(!stopped.contains(&"db-0000000"), "{stopped:?}");
    assert!(!stopped.contains(&ADMIN_RELAY_NAME), "{stopped:?}");

    // The network with a foreign container stays.
    assert_eq!(h1.removed_networks, [INGRESS_NETWORK, ADMIN_NETWORK]);
    assert_eq!(
        h1.kept_networks,
        [("yoink".to_string(), vec!["other-app".to_string()])]
    );
    assert!(!calls.contains(&RecordedCall::RemoveNetwork(h("h1"), "yoink".into())));
    // No volume without --volumes.
    assert!(
        !calls
            .iter()
            .any(|c| matches!(c, RecordedCall::RemoveVolume(..)))
    );

    // The lock: the first call creates it, the last call removes it.
    assert_eq!(
        calls.first(),
        Some(&RecordedCall::CreateContainer(
            h("h1"),
            lock::LOCK_NAME.into()
        ))
    );
    assert_eq!(
        calls.last(),
        Some(&RecordedCall::ForceRemoveContainer(
            h("h1"),
            "yoink-deploy-lock-id".into()
        ))
    );

    assert!(exit_status(&report).is_ok());
}

/// Each removal is a forensic audit event in the host log, inside
/// the lock events. The run events go to the operator log.
#[tokio::test]
async fn unscoped_down_writes_the_audit_events() {
    let ops = fake(&["h1"]);
    let (_report, audit) = run_down(&ops, &config(), &DownRequest::default()).await;
    let host_events: Vec<AuditEventKind> = audit
        .host
        .events()
        .await
        .into_iter()
        .map(|e| e.kind)
        .collect();
    assert_eq!(host_events.first(), Some(&AuditEventKind::LockAcquired));
    assert_eq!(host_events.last(), Some(&AuditEventKind::LockReleased));
    assert!(host_events.contains(&AuditEventKind::ContainerRemoved {
        service: "api".into(),
        container: "api-2222222".into(),
    }));
    assert!(host_events.contains(&AuditEventKind::ContainerRemoved {
        service: PROXY_SERVICE_NAME.into(),
        container: ADMIN_RELAY_NAME.into(),
    }));
    assert!(host_events.contains(&AuditEventKind::NetworkRemoved {
        network: INGRESS_NETWORK.into(),
    }));
    let removals = host_events
        .iter()
        .filter(|k| matches!(k, AuditEventKind::ContainerRemoved { .. }))
        .count();
    assert_eq!(removals, 7);

    let operator: Vec<AuditEventKind> = audit
        .operator
        .events()
        .await
        .into_iter()
        .map(|e| e.kind)
        .collect();
    assert!(matches!(
        &operator[0],
        AuditEventKind::RunStarted { command, services } if command == "down" && services.len() == 4
    ));
    assert_eq!(
        operator[1],
        AuditEventKind::RunFinished {
            command: "down".into(),
            ok: true,
            error: None,
        }
    );
}

/// `--service api`: Caddy stops routing `api.example.com` before
/// the container stops. The proxy, the relay, `web` and the
/// networks stay.
#[tokio::test]
async fn scoped_down_of_a_routed_service_pushes_caddy_without_it() {
    use crate::proxy::admin::fake_caddy::FakeCaddy;
    let caddy = FakeCaddy::start();
    let ops = fake(&["h1"]);
    ops.set_inspect(crate::docker_ops::ContainerDetail {
        name: ADMIN_RELAY_NAME.into(),
        ports: vec!["40000:2020/tcp".into()],
        ..Default::default()
    });
    ops.forward_loopback_to(40000, caddy.port);
    let req = DownRequest {
        services: vec!["api".into()],
        ..DownRequest::default()
    };
    let (report, _audit) = run_down(&ops, &config(), &req).await;
    let h1 = &report.hosts[0];
    assert_eq!(h1.error, None);
    assert!(h1.caddy_pushed);
    assert_eq!(h1.removed_containers, ["api-2222222"]);

    let loads = caddy.loads();
    assert_eq!(loads.len(), 1);
    let pushed = loads[0].to_string();
    assert!(pushed.contains("web.example.com"), "{pushed}");
    assert!(!pushed.contains("api.example.com"), "{pushed}");

    let calls = ops.calls();
    let push = position(&calls, &RecordedCall::ForwardLoopback(h("h1"), 40000));
    let stop = position(
        &calls,
        &RecordedCall::StopContainer(h("h1"), "api-2222222".into(), Duration::from_secs(15)),
    );
    assert!(push < stop, "the push comes before the stop");
    let left: Vec<String> = ops
        .host_containers("h1")
        .into_iter()
        .map(|c| c.name)
        .collect();
    assert!(left.contains(&"yoink-proxy-abc1234".to_string()));
    assert!(left.contains(&ADMIN_RELAY_NAME.to_string()));
    assert!(left.contains(&"web-3333333".to_string()));
    assert!(
        !calls
            .iter()
            .any(|c| matches!(c, RecordedCall::RemoveNetwork(..)))
    );
}

/// Another config shares the host (staging alongside prod). An
/// unscoped down removes its own services, and keeps the shared
/// proxy, the relay, the helpers and the networks still in use.
#[tokio::test]
async fn unscoped_down_keeps_what_another_config_shares() {
    let ops = fake(&["h1"]);
    let mut host = project();
    host.push(container(
        "api-staging-4444444",
        Some("api-staging"),
        "running",
        &[INGRESS_NETWORK],
    ));
    ops.set_host_containers("h1", host);
    let req = DownRequest {
        volumes: true,
        ..DownRequest::default()
    };
    let plans = plan(&*ops, &config(), &req).await.unwrap();
    let notes = &plans[0].plan.as_ref().unwrap().notes;
    let has = |text: &str| notes.iter().any(|n| n.contains(text));
    assert!(
        has("keep yoink-proxy-abc1234 (another config can use the proxy"),
        "{notes:?}"
    );
    assert!(!has("`hosts:`"), "{notes:?}");
    assert!(has("run `yoink down --service yoink-proxy`"), "{notes:?}");
    assert!(
        has("the routes of api, web stay in the Caddy config until the other config"),
        "{notes:?}"
    );

    let (report, _audit) = run_down(&ops, &config(), &req).await;
    let h1 = &report.hosts[0];
    assert_eq!(h1.error, None);
    let mut removed = h1.removed_containers.clone();
    removed.sort();
    assert_eq!(
        removed,
        ["api-2222222", "db-0000000", "db-1111111", "web-3333333"]
    );
    // The kept probe, proxy and relay still use every network.
    assert!(h1.removed_networks.is_empty());
    let kept: Vec<&str> = h1.kept_networks.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(kept, ["yoink", INGRESS_NETWORK, ADMIN_NETWORK]);
    assert_eq!(h1.removed_volumes, ["pgdata"]);
    let left: Vec<String> = ops
        .host_containers("h1")
        .into_iter()
        .map(|c| c.name)
        .collect();
    assert!(
        left.contains(&"yoink-proxy-abc1234".to_string()),
        "{left:?}"
    );
    assert!(left.contains(&ADMIN_RELAY_NAME.to_string()), "{left:?}");
    assert!(left.contains(&"yoink-probe-api-1".to_string()), "{left:?}");
}

/// The proxy is off in this config: the note points to `yoink
/// prune`, not to a `--service` that does not exist.
#[tokio::test]
async fn shared_note_without_a_proxy_points_to_prune() {
    let cfg = Config::parse_str(
        r#"
hosts:
  - { address: h1, user: root }
services:
  - name: db
    image: postgres
    tag: "16"
    run: {}
"#,
    )
    .unwrap();
    assert!(cfg.service(PROXY_SERVICE_NAME).is_none());
    let ops = fake(&["h1"]);
    let plans = plan(&*ops, &cfg, &DownRequest::default()).await.unwrap();
    let notes = &plans[0].plan.as_ref().unwrap().notes;
    assert!(
        notes
            .iter()
            .any(|n| n
                .contains("This config has no proxy, so `yoink prune` removes the proxy too")),
        "{notes:?}"
    );
    assert!(!notes.iter().any(|n| n.contains("--service")), "{notes:?}");
}

/// A dry run that could not read a host, or that a host refuses,
/// exits with an error.
#[tokio::test]
async fn dry_run_fails_when_a_host_cannot_be_planned() {
    let ops = fake(&["h1", "h2"]);
    let dyn_ops: Arc<dyn DockerOps> = ops.clone();
    assert!(
        cmd_down(
            dyn_ops.clone(),
            &two_hosts(),
            &DownRequest::default(),
            false,
            true
        )
        .await
        .is_ok()
    );
    ops.fail_host("h2");
    let err = cmd_down(dyn_ops, &two_hosts(), &DownRequest::default(), false, true)
        .await
        .unwrap_err()
        .to_string();
    assert_eq!(err, "the plan failed on 1 of 2 host(s): h2");
    assert!(ops.host_containers("h1").len() == project().len());
}

/// The proxy can route the services of another config. A push of
/// this config drops their routes, so a scoped down of a routed
/// service refuses the host and changes nothing.
#[tokio::test]
async fn scoped_routed_down_refuses_a_host_that_another_config_shares() {
    let ops = fake(&["h1"]);
    let mut host = project();
    host.push(container(
        "api-staging-4444444",
        Some("api-staging"),
        "running",
        &[INGRESS_NETWORK],
    ));
    ops.set_host_containers("h1", host.clone());
    let req = DownRequest {
        services: vec!["api".into()],
        ..DownRequest::default()
    };
    let plans = plan(&*ops, &config(), &req).await.unwrap();
    let text = format_plan(&plans);
    assert!(text.contains("[h1] refuse: "), "{text}");
    assert!(text.contains("(api-staging)"), "{text}");
    assert!(!text.contains("remove api-2222222"), "{text}");

    let (report, _audit) = run_down(&ops, &config(), &req).await;
    let error = report.hosts[0].error.as_deref().expect("the host refuses");
    assert!(error.starts_with("refuse: "), "{error}");
    assert!(
        error.contains("`yoink up` from the other config"),
        "{error}"
    );
    assert!(report.hosts[0].removed_containers.is_empty());
    assert_eq!(ops.host_containers("h1"), host);
    assert!(
        !ops.calls()
            .iter()
            .any(|c| matches!(c, RecordedCall::ForwardLoopback(..)))
    );
    assert!(exit_status(&report).is_err());

    // A service without a route needs no push, so it goes.
    let req = DownRequest {
        services: vec!["db".into()],
        ..DownRequest::default()
    };
    let (report, _audit) = run_down(&ops, &config(), &req).await;
    assert_eq!(report.hosts[0].error, None);
    assert_eq!(
        report.hosts[0].removed_containers,
        ["db-0000000", "db-1111111"]
    );
}

/// A running sidecar belongs to a command that runs now: the down
/// keeps it and says why. Probes and stopped helpers go.
#[tokio::test]
async fn unscoped_down_keeps_running_sidecars() {
    let ops = fake(&["h1"]);
    let mut host = project();
    host.extend([
        container("yoink-unregistry-1a2b", None, "running", &[]),
        container("yoink-pf-api-8080-77", None, "running", &["yoink"]),
        container("yoink-vscode-api-88", None, "running", &[]),
        container("yoink-debug-api-1111111-99", None, "running", &[]),
        container("yoink-pf-api-8080-66", None, "exited", &["yoink"]),
        container("yoink-tcp-probe-db-2", None, "running", &["yoink"]),
    ]);
    ops.set_host_containers("h1", host);
    let plans = plan(&*ops, &config(), &DownRequest::default())
        .await
        .unwrap();
    let p = plans[0].plan.as_ref().unwrap();
    let helpers: Vec<&str> = p
        .containers
        .iter()
        .filter(|c| c.role == Role::Helper)
        .map(|c| c.name.as_str())
        .collect();
    assert_eq!(
        helpers,
        [
            "yoink-probe-api-1",
            "yoink-pf-api-8080-66",
            "yoink-tcp-probe-db-2"
        ]
    );
    let text = format_plan(&plans);
    for line in [
        "[h1] keep yoink-unregistry-1a2b (in use: the image transfer of a `yoink up` uses it)",
        "[h1] keep yoink-pf-api-8080-77 (in use: a `yoink pf` session uses it)",
        "[h1] keep yoink-vscode-api-88 (in use: a `yoink vscode` session uses it)",
        "[h1] keep yoink-debug-api-1111111-99 (in use: a debug shell uses it)",
    ] {
        assert!(text.contains(line), "{text}");
    }
    // The kept pf sidecar is on `yoink`, so the network stays.
    let yoink = p.networks.iter().find(|n| n.name == "yoink").unwrap();
    assert_eq!(yoink.blockers, ["yoink-pf-api-8080-77"]);

    let (report, _audit) = run_down(&ops, &config(), &DownRequest::default()).await;
    let mut left: Vec<String> = ops
        .host_containers("h1")
        .into_iter()
        .map(|c| c.name)
        .collect();
    left.sort();
    assert_eq!(
        left,
        [
            "yoink-debug-api-1111111-99",
            "yoink-pf-api-8080-77",
            "yoink-unregistry-1a2b",
            "yoink-vscode-api-88"
        ]
    );
    assert_eq!(report.hosts[0].error, None);
}

/// The proxy is stopped when yoink plans, so the plan has no push.
/// The proxy can start before the lock, and the push under the lock
/// needs the secrets: the down loads them all the same.
#[tokio::test]
async fn secrets_load_also_when_the_first_plan_has_no_push() {
    let ops = fake(&["h1"]);
    let mut host = project();
    host[0].state = ContainerState::Exited;
    ops.set_host_containers("h1", host);
    let req = DownRequest {
        services: vec!["api".into()],
        ..DownRequest::default()
    };
    let plans = plan(&*ops, &config(), &req).await.unwrap();
    assert!(plans[0].plan.as_ref().unwrap().caddy_push.is_empty());
    assert!(may_push_caddy(&config(), &req).unwrap());

    let unrouted = DownRequest {
        services: vec!["db".into()],
        ..DownRequest::default()
    };
    assert!(!may_push_caddy(&config(), &unrouted).unwrap());
    assert!(!may_push_caddy(&config(), &DownRequest::default()).unwrap());
}

/// When the Caddy push fails, the routed service stays, so that its
/// domain keeps its working upstream.
#[tokio::test]
async fn failed_caddy_push_removes_nothing() {
    let ops = fake(&["h1"]);
    let req = DownRequest {
        services: vec!["api".into()],
        ..DownRequest::default()
    };
    let (report, _audit) = run_down(&ops, &config(), &req).await;
    let error = report.hosts[0].error.as_deref().expect("the push fails");
    assert!(error.contains("removed nothing"), "{error}");
    assert!(
        ops.host_containers("h1")
            .iter()
            .any(|c| c.name == "api-2222222")
    );
    assert!(exit_status(&report).is_err());
}

/// `--service yoink-proxy` removes the proxy and the relay, and
/// pushes nothing.
#[tokio::test]
async fn scoped_down_of_the_proxy_also_removes_the_relay() {
    let ops = fake(&["h1"]);
    let req = DownRequest {
        services: vec![PROXY_SERVICE_NAME.into()],
        volumes: true,
        ..DownRequest::default()
    };
    let (report, _audit) = run_down(&ops, &config(), &req).await;
    let h1 = &report.hosts[0];
    assert_eq!(h1.error, None);
    assert_eq!(
        h1.removed_containers,
        ["yoink-proxy-abc1234", ADMIN_RELAY_NAME]
    );
    assert!(!h1.caddy_pushed);
    // The certificates stay on a scoped down.
    assert!(h1.removed_volumes.is_empty());
    assert!(
        !ops.calls()
            .iter()
            .any(|c| matches!(c, RecordedCall::ForwardLoopback(..)))
    );
}

/// `--volumes` removes the named volumes that the removed services
/// declare, never a bind mount. A volume in use stays.
#[tokio::test]
async fn volumes_removes_declared_named_volumes_only() {
    let ops = fake(&["h1"]);
    let req = DownRequest {
        volumes: true,
        ..DownRequest::default()
    };
    let (report, audit) = run_down(&ops, &config(), &req).await;
    let mut removed = report.hosts[0].removed_volumes.clone();
    removed.sort();
    assert_eq!(removed, ["pgdata", CADDY_CONFIG_VOLUME, "yoink_caddy_data"]);
    let calls = ops.calls();
    assert!(calls.contains(&RecordedCall::RemoveVolume(h("h1"), "pgdata".into(), false)));
    assert!(
        !calls
            .iter()
            .any(|c| matches!(c, RecordedCall::RemoveVolume(_, v, _) if v.starts_with('/')))
    );
    assert!(audit.host.events().await.iter().any(|e| e.kind
        == AuditEventKind::VolumeRemoved {
            volume: "pgdata".into()
        }));

    // Scoped: only the volume of `db`.
    let ops = fake(&["h1"]);
    ops.set_volume_in_use("pgdata");
    let req = DownRequest {
        services: vec!["db".into()],
        volumes: true,
        ..DownRequest::default()
    };
    let (report, _audit) = run_down(&ops, &config(), &req).await;
    let h1 = &report.hosts[0];
    assert_eq!(h1.error, None);
    assert!(h1.removed_volumes.is_empty());
    assert_eq!(h1.kept_volumes, ["pgdata"]);
    let volume_calls: Vec<RecordedCall> = ops
        .calls()
        .into_iter()
        .filter(|c| matches!(c, RecordedCall::RemoveVolume(..)))
        .collect();
    assert_eq!(
        volume_calls,
        [RecordedCall::RemoveVolume(h("h1"), "pgdata".into(), false)]
    );
}

/// `--volumes` plans only the volumes on the host. A volume that is
/// gone at the remove is no removal. A second down has nothing to
/// remove.
#[tokio::test]
async fn volumes_that_are_gone_are_not_removed_again() {
    let ops = fake(&["h1"]);
    ops.set_host_volumes("h1", &["pgdata"]);
    let req = DownRequest {
        services: vec!["db".into()],
        volumes: true,
        ..DownRequest::default()
    };
    let (report, audit) = run_down(&ops, &config(), &req).await;
    assert_eq!(report.hosts[0].removed_volumes, ["pgdata"]);
    assert!(ops.host_volumes("h1").is_empty());
    assert_eq!(
        audit
            .host
            .events()
            .await
            .iter()
            .filter(|e| matches!(e.kind, AuditEventKind::VolumeRemoved { .. }))
            .count(),
        1
    );

    let plans = plan(&*ops, &config(), &req).await.unwrap();
    assert!(plans[0].plan.as_ref().unwrap().is_empty());
    assert_eq!(format_plan(&plans), "[h1] nothing to remove");
    let before = ops.calls().len();
    let (report, audit) = run_down(&ops, &config(), &req).await;
    assert!(report.hosts[0].removed_volumes.is_empty());
    assert!(
        !ops.calls()[before..]
            .iter()
            .any(|c| matches!(c, RecordedCall::RemoveVolume(..)))
    );
    assert!(
        !audit
            .host
            .events()
            .await
            .iter()
            .any(|e| matches!(e.kind, AuditEventKind::VolumeRemoved { .. }))
    );
}

/// A volume that another process removes between the plan and the
/// remove is no removal and no audit event.
#[tokio::test]
async fn volume_that_goes_before_the_remove_is_not_counted() {
    let ops = FakeDockerOps::new();
    ops.set_host_volumes("h1", &[]);
    let audit = audit();
    let mut report = HostReport::default();
    let lines = std::sync::Mutex::new(Vec::new());
    remove_volumes(
        &ops,
        &h("h1"),
        &["pgdata".to_string()],
        &audit.down,
        &|l| lines.lock().unwrap().push(l),
        &mut report,
    )
    .await
    .unwrap();
    assert!(report.removed_volumes.is_empty());
    assert!(audit.host.events().await.is_empty());
    assert_eq!(
        *lines.lock().unwrap(),
        ["[h1] volume pgdata is already gone"]
    );
}

/// A volume that a service which stays on the host declares too is
/// not removed.
#[test]
fn shared_volume_of_a_staying_service_is_kept() {
    let cfg = Config::parse_str(&CONFIG.replace(
        "domain: web.example.com\n    run: { port: 3000 }",
        "domain: web.example.com\n    run: { port: 3000, volumes: [\"pgdata:/d\"] }",
    ))
    .unwrap();
    let req = DownRequest {
        services: vec!["db".into()],
        volumes: true,
        ..DownRequest::default()
    };
    let selection = select(&cfg, &req).unwrap();
    let host = h("h1");
    let on_host = selection.on_host(&cfg, &host);
    assert!(volumes_to_remove(&cfg, &selection, &host, &on_host, false).is_empty());
    assert_eq!(volume_name("./data:/d"), None);
    assert_eq!(volume_name("/srv:/d"), None);
    assert_eq!(volume_name("cache:/d:ro"), Some("cache"));
}

/// `-s api -s db -s api`: `api` depends on `db`, so `api` stops
/// first, and `api` is in the plan once.
#[tokio::test]
async fn scoped_down_stops_in_dependency_order() {
    let ops = fake(&["h1"]);
    let req = DownRequest {
        services: vec!["api".into(), "db".into(), "api".into()],
        ..DownRequest::default()
    };
    let plans = plan(&*ops, &config(), &req).await.unwrap();
    let p = plans[0].plan.as_ref().unwrap();
    let names: Vec<&str> = p.containers.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(names, ["api-2222222", "db-0000000", "db-1111111"]);
}

#[tokio::test]
async fn dry_run_plan_changes_nothing_and_takes_no_lock() {
    let ops = fake(&["h1"]);
    let req = DownRequest {
        volumes: true,
        ..DownRequest::default()
    };
    let plans = plan(&*ops, &config(), &req).await.unwrap();
    let p = plans[0].plan.as_ref().unwrap();
    assert_eq!(p.containers.len(), 7);
    assert_eq!(p.networks.len(), 3);
    assert!(p.networks.iter().all(|n| n.blockers.is_empty()));
    for call in ops.calls() {
        assert!(
            matches!(
                call,
                RecordedCall::ListContainersByLabel(..) | RecordedCall::ListContainersOnNetwork(..)
            ),
            "a dry run only reads: {call:?}"
        );
    }
    assert_eq!(ops.host_containers("h1"), project());

    let text = format_plan(&plans);
    assert!(
        text.contains("[h1] stop (drain 20s) and remove db-1111111 (service db)"),
        "{text}"
    );
    assert!(
        text.contains("[h1] remove db-0000000 (service db)"),
        "{text}"
    );
    assert!(
        text.contains(&format!("[h1] remove {ADMIN_RELAY_NAME} (admin relay)")),
        "{text}"
    );
    assert!(text.contains("[h1] remove network yoink-ingress"), "{text}");
    assert!(
        text.contains("[h1] remove volume pgdata and its data"),
        "{text}"
    );
}

/// Each host has its own networks: a removal on one host does not
/// remove the network of the other.
#[tokio::test]
async fn unscoped_down_removes_the_networks_on_each_host() {
    let ops = fake(&["h1", "h2"]);
    let (report, audit) = run_down(&ops, &two_hosts(), &DownRequest::default()).await;
    for h in &report.hosts {
        assert_eq!(h.error, None);
        assert_eq!(
            h.removed_networks,
            ["yoink", INGRESS_NETWORK, ADMIN_NETWORK],
            "{}",
            h.host
        );
    }
    let removed: Vec<String> = audit
        .host
        .events()
        .await
        .into_iter()
        .filter(|e| matches!(e.kind, AuditEventKind::NetworkRemoved { .. }))
        .map(|e| e.host)
        .collect();
    assert_eq!(removed.iter().filter(|h| *h == "h1").count(), 3);
    assert_eq!(removed.iter().filter(|h| *h == "h2").count(), 3);
    for host in ["h1", "h2"] {
        assert_eq!(ops.inspect_network(&h(host), "yoink").await.unwrap(), None);
    }
}

/// A host that fails does not stop the others, and the run is an
/// error.
#[tokio::test]
async fn failing_host_does_not_stop_the_others() {
    let ops = fake(&["h1", "h2"]);
    ops.fail_host("h2");
    let (report, audit) = run_down(&ops, &two_hosts(), &DownRequest::default()).await;
    assert_eq!(report.hosts.len(), 2);
    assert_eq!(report.hosts[0].error, None);
    assert!(ops.host_containers("h1").is_empty());
    let h2 = &report.hosts[1];
    assert!(
        h2.error.as_deref().unwrap().contains("deploy lock"),
        "{h2:?}"
    );
    assert_eq!(ops.host_containers("h2"), project());

    let text = format_report(&report);
    assert!(
        text.contains("[h1] done: 7 container(s), 3 network(s), 0 volume(s) removed"),
        "{text}"
    );
    assert!(text.contains("[h2] FAILED"), "{text}");
    assert!(text.contains("continued on the other hosts"), "{text}");
    let err = exit_status(&report).unwrap_err().to_string();
    assert_eq!(err, "down failed on 1 of 2 host(s): h2");
    let operator = audit.operator.events().await;
    assert!(matches!(
        &operator[1].kind,
        AuditEventKind::RunFinished { ok: false, error: Some(e), .. } if e.starts_with("h2: ")
    ));
}

/// While another run holds the lock, the host fails and keeps
/// everything. The lock of the other run stays.
#[tokio::test]
async fn held_lock_removes_nothing() {
    let ops = fake(&["h1"]);
    ops.push_create_container(Err(DockerError::Bollard {
        host: "h1".into(),
        error: bollard::errors::Error::DockerResponseServerError {
            status_code: 409,
            message: "name in use".into(),
        },
    }));
    let mut held = project();
    held.push(container(lock::LOCK_NAME, None, "running", &[]));
    ops.set_host_containers("h1", held.clone());
    let (report, _audit) = run_down(&ops, &config(), &DownRequest::default()).await;
    assert!(
        report.hosts[0]
            .error
            .as_deref()
            .unwrap()
            .contains("`yoink up`")
    );
    assert_eq!(ops.host_containers("h1"), held);
}

#[tokio::test]
async fn unknown_host_or_service_is_an_error() {
    let ops = fake(&["h1"]);
    let bad_service = DownRequest {
        services: vec!["apii".into()],
        ..DownRequest::default()
    };
    let err = plan(&*ops, &config(), &bad_service).await.unwrap_err();
    assert!(matches!(err, DownError::UnknownService { ref name, .. } if name == "apii"));
    assert!(err.to_string().contains("known: "), "{err}");

    let bad_host = DownRequest {
        host: Some("h9".into()),
        ..DownRequest::default()
    };
    let err = plan(&*ops, &config(), &bad_host).await.unwrap_err();
    assert!(err.to_string().contains("unknown --host \"h9\""), "{err}");
    let dyn_ops: Arc<dyn DockerOps> = ops.clone();
    let audit = audit();
    assert!(
        run(&dyn_ops, &config(), &bad_host, None, &audit.down, &|_| {})
            .await
            .is_err()
    );
    assert!(ops.calls().is_empty(), "{:?}", ops.calls());
}

/// `--host` keeps the down on that host, and a service that does not
/// run there is an error.
#[tokio::test]
async fn host_filter_respects_the_hosts_of_a_service() {
    let cfg = Config::parse_str(&two_hosts_yaml_with_db_on_h2()).unwrap();
    let only_db_on_h1 = DownRequest {
        services: vec!["db".into()],
        host: Some("h1".into()),
        ..DownRequest::default()
    };
    assert!(matches!(
        select(&cfg, &only_db_on_h1),
        Err(DownError::NotOnHost { .. })
    ));
    let ops = fake(&["h1", "h2"]);
    let plans = plan(&*ops, &cfg, &DownRequest::default()).await.unwrap();
    let h1 = plans[0].plan.as_ref().unwrap();
    assert!(
        !h1.containers
            .iter()
            .any(|c| c.service.as_deref() == Some("db"))
    );
    assert!(
        h1.notes.iter().any(|n| n.contains("db-1111111")),
        "{:?}",
        h1.notes
    );
    let h2 = plans[1].plan.as_ref().unwrap();
    assert!(h2.containers.iter().any(|c| c.name == "db-1111111"));
}

fn two_hosts_yaml_with_db_on_h2() -> String {
    CONFIG
        .replace(
            "  - { address: h1, user: root }\n",
            "  - { address: h1, user: root }\n  - { address: h2, user: root }\n",
        )
        .replace("    tag: \"16\"\n", "    tag: \"16\"\n    hosts: [h2]\n")
}
