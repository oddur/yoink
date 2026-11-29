use super::*;
use crate::base::bundle::SecretsBundle;
use crate::config::Config;
use crate::docker_ops::FakeDockerOps;
use crate::proxy::caddy::{render, render_with_maintenance};

const CONFIG: &str = r#"
hosts:
  - { address: h1, user: root }
proxy: { email: ops@example.com }
services:
  - name: web
    image: example/web
    tag: v1
    domain: [example.com, www.example.com]
    canonical_domain: example.com
    run: { port: 3000 }
  - name: api
    image: example/api
    tag: v1
    domain: example.com
    path_prefix: /api/*
    run: { port: 8080 }
"#;

const TLS_CONFIG: &str = r#"
hosts:
  - { address: h1, user: root }
secrets: { provider: age, recipients: [age1lvc8nwnhjruuaagj99nj3zp0djh7m7tvqs055yfl8mjcahxuvu4sn954gy] }
proxy:
  tls: { cert_secret: CERT, key_secret: KEY }
services:
  - name: web
    image: example/web
    tag: v1
    domain: example.com
    run: { port: 3000 }
"#;

fn config() -> Config {
    Config::parse_str(CONFIG).expect("config parses")
}

fn upstreams(svc: &str) -> Vec<String> {
    vec![format!("{svc}-1")]
}

fn on(services: &[&str], message: Option<&str>) -> MaintenanceState {
    let mut state = MaintenanceState::default();
    for s in services {
        state.turn_on(s, message, "ops@laptop");
    }
    state
}

fn routes(json: &Value) -> &Vec<Value> {
    json.pointer("/apps/http/servers/main/routes")
        .and_then(Value::as_array)
        .expect("routes")
}

/// The route whose host matcher is exactly `hosts`, and whose path
/// matcher is `path`.
fn route<'a>(json: &'a Value, hosts: &[&str], path: Option<&str>) -> &'a Value {
    routes(json)
        .iter()
        .find(|r| {
            let m = &r["match"][0];
            let p = m["path"].as_array().and_then(|p| p[0].as_str());
            m["host"] == json!(hosts) && p == path
        })
        .unwrap_or_else(|| panic!("no route for {hosts:?} {path:?} in {json:#}"))
}

fn last_handler(route: &Value) -> &Value {
    route["handle"]
        .as_array()
        .and_then(|h| h.last())
        .expect("handlers")
}

#[test]
fn a_service_in_maintenance_gets_a_static_503_route() {
    let cfg = config();
    let json = render_with_maintenance(&cfg, upstreams, None, &on(&["web"], None)).unwrap();

    let web = route(&json, &["example.com", "www.example.com"], None);
    assert_eq!(web["terminal"], json!(true));
    let handlers = web["handle"].as_array().unwrap();
    // HSTS first (tls: auto), then the page. No reverse_proxy.
    assert_eq!(handlers.len(), 2, "{web:#}");
    assert_eq!(handlers[0]["handler"], "headers");
    let page = &handlers[1];
    assert_eq!(page["handler"], "static_response");
    assert_eq!(page["status_code"], json!(503));
    assert_eq!(
        page["headers"],
        json!({
            "Content-Type": ["text/html; charset=utf-8"],
            "Retry-After": ["300"],
            "Cache-Control": ["no-store"],
        })
    );
    let body = page["body"].as_str().unwrap();
    assert!(body.contains("<h1>Down for maintenance</h1>"), "{body}");
    assert!(
        !body.contains('{'),
        "a brace starts a Caddy placeholder: {body}"
    );

    // The other service on the same domain still proxies.
    let api = route(&json, &["example.com"], Some("/api/*"));
    assert_eq!(last_handler(api)["handler"], "reverse_proxy");
    assert_eq!(
        last_handler(api)["upstreams"],
        json!([{"dial": "api-1:8080"}])
    );
}

/// Only the service routes change. ACME, the canonical redirect and the
/// admin block are the same as without maintenance.
#[test]
fn maintenance_keeps_acme_and_the_redirects() {
    let cfg = config();
    let normal = render(&cfg, upstreams, None).unwrap();
    let json = render_with_maintenance(&cfg, upstreams, None, &on(&["web", "api"], None)).unwrap();
    assert_eq!(json["apps"]["tls"], normal["apps"]["tls"]);
    assert_eq!(json["admin"], normal["admin"]);
    assert_eq!(routes(&json).len(), routes(&normal).len());
    let redirect = route(&json, &["www.example.com"], None);
    assert_eq!(redirect, route(&normal, &["www.example.com"], None));
    assert_eq!(last_handler(redirect)["status_code"], json!(308));
    let api = route(&json, &["example.com"], Some("/api/*"));
    assert_eq!(last_handler(api)["status_code"], json!(503));
}

/// With `proxy.tls`, the `:80` to `:443` redirect stays the first route,
/// and the inline certificate stays.
#[test]
fn maintenance_keeps_the_http_to_https_redirect() {
    let cfg = Config::parse_str(TLS_CONFIG).unwrap();
    let pem = |kind: &str| {
        zeroize::Zeroizing::new(format!(
            "-----BEGIN {kind}-----\nAA==\n-----END {kind}-----\n"
        ))
    };
    let bundle = SecretsBundle::new(
        [
            ("CERT".to_string(), pem("CERTIFICATE")),
            ("KEY".to_string(), pem("PRIVATE KEY")),
        ]
        .into(),
    );
    let normal = render(&cfg, upstreams, Some(&bundle)).unwrap();
    let json =
        render_with_maintenance(&cfg, upstreams, Some(&bundle), &on(&["web"], None)).unwrap();
    assert_eq!(routes(&json)[0], routes(&normal)[0]);
    assert_eq!(routes(&json)[0]["match"], json!([{"protocol": "http"}]));
    assert_eq!(json["apps"]["tls"], normal["apps"]["tls"]);
    let web = route(&json, &["example.com"], None);
    assert_eq!(last_handler(web)["status_code"], json!(503));
}

#[test]
fn the_empty_state_renders_the_normal_config() {
    let cfg = config();
    let mut state = on(&["web"], None);
    assert!(state.turn_off("web"));
    assert!(!state.turn_off("web"));
    let json = render_with_maintenance(&cfg, upstreams, None, &state).unwrap();
    assert_eq!(json, render(&cfg, upstreams, None).unwrap());
    let web = route(&json, &["example.com", "www.example.com"], None);
    assert_eq!(last_handler(web)["handler"], "reverse_proxy");
}

#[test]
fn the_message_is_escaped() {
    let cfg = config();
    let message = r#"<script>alert("x")</script> & {http.request.host} 'back'"#;
    let json =
        render_with_maintenance(&cfg, upstreams, None, &on(&["web"], Some(message))).unwrap();
    let web = route(&json, &["example.com", "www.example.com"], None);
    let body = last_handler(web)["body"].as_str().unwrap();
    assert!(
        body.contains(
            "<p>&lt;script&gt;alert(&quot;x&quot;)&lt;/script&gt; &amp; \
             &#123;http.request.host&#125; &#39;back&#39;</p>"
        ),
        "{body}"
    );
    assert!(!body.contains("<script>"));
    assert!(!body.contains('{'));
}

#[test]
fn a_custom_page_replaces_the_built_in_page() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("down.html"), "<h1>Back soon</h1>\n").unwrap();
    let yaml = CONFIG.replace(
        "    canonical_domain: example.com\n",
        "    canonical_domain: example.com\n    maintenance_page: down.html\n",
    );
    let path = dir.path().join("yoink.yaml");
    std::fs::write(&path, yaml).unwrap();
    let cfg = Config::load_from_path(&path).unwrap();
    let state = on(&["web", "api"], Some("x"));
    let json = render_with_maintenance(&cfg, upstreams, None, &state).unwrap();
    let web = route(&json, &["example.com", "www.example.com"], None);
    assert_eq!(last_handler(web)["body"], "<h1>Back soon</h1>\n");
    // `api` has no page of its own: the built-in page, with the message.
    let api = route(&json, &["example.com"], Some("/api/*"));
    let body = last_handler(api)["body"].as_str().unwrap();
    assert!(body.contains("<p>x</p>"), "{body}");
}

#[test]
fn a_bad_maintenance_page_fails_the_load() {
    let dir = tempfile::tempdir().unwrap();
    let load = |page_line: &str| {
        let yaml = CONFIG.replace(
            "    canonical_domain: example.com\n",
            &format!("    canonical_domain: example.com\n{page_line}"),
        );
        let path = dir.path().join("yoink.yaml");
        std::fs::write(&path, yaml).unwrap();
        Config::load_from_path(&path).unwrap_err().to_string()
    };
    let missing = load("    maintenance_page: missing.html\n");
    assert!(
        missing.contains("maintenance_page: cannot read"),
        "{missing}"
    );
    assert!(missing.contains("missing.html"), "{missing}");

    std::fs::write(
        dir.path().join("big.html"),
        vec![b'a'; crate::config::MAX_MAINTENANCE_PAGE_BYTES + 1],
    )
    .unwrap();
    let big = load("    maintenance_page: big.html\n");
    assert!(big.contains("more than the limit"), "{big}");

    std::fs::write(dir.path().join("bin.html"), [0xff, 0xfe]).unwrap();
    let binary = load("    maintenance_page: bin.html\n");
    assert!(binary.contains("not UTF-8"), "{binary}");

    let unrouted = Config::parse_str(
        "hosts: [{ address: h1, user: root }]\nservices:\n  - name: db\n    image: postgres\n    \
         tag: \"16\"\n    maintenance_page: down.html\n    run: {}\n",
    )
    .unwrap_err()
    .to_string();
    assert!(unrouted.contains("needs `domain:`"), "{unrouted}");
}

fn h1() -> Host {
    Host {
        address: "h1".into(),
        user: "root".into(),
        port: None,
    }
}

#[tokio::test]
async fn a_missing_state_file_is_the_empty_state() {
    let ops = FakeDockerOps::new();
    let state = read(&ops, &h1(), "yoink-proxy-1").await.unwrap();
    assert_eq!(state, MaintenanceState::default());
    assert_eq!(state.services().count(), 0);
}

/// The file is on the volume: a new proxy container reads what the
/// old one wrote.
#[tokio::test]
async fn the_state_survives_a_new_proxy_container() {
    let ops = FakeDockerOps::new();
    let state = on(&["web"], Some("back at 14:00"));
    write(&ops, &h1(), "yoink-proxy-old", &state).await.unwrap();
    let path = format!("{STATE_DIR}/{STATE_FILE}");
    let raw = String::from_utf8(ops.container_file("h1", &path).unwrap()).unwrap();
    assert!(raw.contains("\"version\": 1"), "{raw}");
    assert!(raw.contains("\"message\": \"back at 14:00\""), "{raw}");
    let read_back = read(&ops, &h1(), "yoink-proxy-new").await.unwrap();
    assert_eq!(read_back, state);
    let entry = read_back.entry("web").unwrap();
    assert_eq!(entry.by(), "ops@laptop");
    assert_eq!(entry.message(), Some("back at 14:00"));
    assert!(humantime::parse_rfc3339(entry.since()).is_ok());
}

#[tokio::test]
async fn a_bad_or_newer_state_file_is_an_error() {
    let ops = FakeDockerOps::new();
    let path = format!("{STATE_DIR}/{STATE_FILE}");
    ops.set_container_file("h1", &path, b"not json");
    let err = read(&ops, &h1(), "p").await.unwrap_err().to_string();
    assert!(err.contains("is not valid"), "{err}");
    ops.set_container_file("h1", &path, br#"{"version": 2, "services": {}}"#);
    let err = read(&ops, &h1(), "p").await.unwrap_err().to_string();
    assert!(err.contains("newer than this yoink knows"), "{err}");
    // Each error names the command that replaces the file.
    assert!(
        err.contains("`yoink maintenance off --reset --host h1`"),
        "{err}"
    );
}
