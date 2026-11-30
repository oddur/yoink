use super::*;

/// Regression: doctor said nothing when `secrets.file:` points
/// outside the config directory. Load accepts it, and every
/// secrets command fails later with `PathEscape`.
#[test]
fn secrets_file_outside_config_dir_is_an_error() {
    let config = Config::parse_str(
        r#"
hosts: [{ address: h1, user: deploy }]
secrets:
  provider: age
  file: ../elsewhere/sealed.age
  recipients: [age1lvc8nwnhjruuaagj99nj3zp0djh7m7tvqs055yfl8mjcahxuvu4sn954gy]
services:
  - name: api
    image: img
    tag: t
    run: { port: 8080 }
"#,
    )
    .expect("load accepts the path today");
    let findings = sealed_file_findings(&config).0;
    assert_eq!(findings.len(), 1);
    assert_eq!(findings[0].severity, Severity::Error);
    assert!(
        findings[0].title.contains("escapes"),
        "{:?}",
        titles(&findings)
    );
}

/// A `provider: age` config in `dir`, with `file_line` under `secrets:`.
fn age_config_in(dir: &std::path::Path, file_line: &str) -> Config {
    let path = dir.join("yoink.yaml");
    let text = format!(
        "hosts: [{{ address: h1, user: deploy }}]\nsecrets:\n  provider: age\n  {file_line}\n  \
             recipients: [age1lvc8nwnhjruuaagj99nj3zp0djh7m7tvqs055yfl8mjcahxuvu4sn954gy]\n\
             services:\n  - {{ name: api, image: img, tag: t, run: {{ port: 8080 }} }}\n"
    );
    std::fs::write(&path, text).unwrap();
    Config::load_from_path(&path).unwrap()
}

/// Regression: with `provider: age`, a missing sealed file and no
/// service that references secrets, doctor said "skipped".
/// `load_bundle` reads the file for every age config, so `yoink up`
/// failed. Doctor now reports the missing file as an error.
#[tokio::test]
async fn missing_sealed_file_is_an_error_for_every_age_config() {
    let dir = tempfile::tempdir().unwrap();
    let config = age_config_in(dir.path(), "");
    let findings = sealed_file_findings(&config).0;
    assert_eq!(findings.len(), 1, "{:?}", titles(&findings));
    assert_eq!(findings[0].severity, Severity::Error);
    assert!(
        findings[0].title.contains("does not exist"),
        "{:?}",
        titles(&findings)
    );
    // The same config fails the load that `yoink up` runs first.
    // The read fails before any identity is loaded.
    let load = crate::secrets::load_bundle(&config).await;
    assert!(matches!(
        load,
        Err(crate::secrets::SecretsError::SealedRead { .. })
    ));
    // Regression: the failed load gave a second error for the same
    // cause. Now the file check is the only one.
    let load_error = load.err().map(|e| e.to_string());
    let (_, bundle) = check_sealed_file_and_bundle(&config, false, load_error.as_deref());
    assert!(bundle.is_empty(), "{:?}", titles(&bundle));

    std::fs::write(config.sealed_path().unwrap(), b"").unwrap();
    let findings = sealed_file_findings(&config).0;
    assert_eq!(findings[0].severity, Severity::Pass);
    // With the file present, a failed load is still reported.
    let (_, bundle) = check_sealed_file_and_bundle(&config, false, Some("decrypt failed"));
    assert!(
        bundle[0].title.contains("did not load"),
        "{:?}",
        titles(&bundle)
    );
}

/// Regression: the check used `Path::exists`, so a sealed file it
/// could not stat (here: a parent that is a file, not a directory)
/// showed as "does not exist", and hid the bundle-load result.
#[test]
fn sealed_file_that_cannot_be_read_is_not_called_missing() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("notadir"), b"").unwrap();
    let config = age_config_in(dir.path(), "file: notadir/sealed.age");
    let (sealed, bundle) = check_sealed_file_and_bundle(&config, false, Some("read failed"));
    assert_eq!(sealed.len(), 1, "{:?}", titles(&sealed));
    assert_eq!(sealed[0].severity, Severity::Error);
    let all = [sealed, bundle].concat();
    assert!(
        all[0].title.starts_with("cannot read "),
        "{:?}",
        titles(&all)
    );
    assert!(all[1].title.contains("did not load"), "{:?}", titles(&all));
}

/// Regression: the hint named `proxy.tls.cert` / `proxy.tls.key`.
/// The fields are `cert_secret` / `key_secret`, and the wrong names
/// break config parsing (`deny_unknown_fields`).
#[test]
fn tls_cert_hint_names_the_real_proxy_tls_fields() {
    // Load rejects a routed `tls: cert` service with no cert, so
    // the test drops the cert names after the parse.
    let mut config = Config::parse_str(
        r#"
deploy: { networks: [n] }
hosts: [{ address: h1, user: deploy }]
services:
  - name: api
    image: img
    tag: t
    domain: api.example.com
    tls: cert
    tls_cert_secret: API_CERT
    tls_key_secret: API_KEY
    run: { port: 8080 }
"#,
    )
    .unwrap();
    let api = config
        .services
        .iter_mut()
        .find(|s| s.name == "api")
        .unwrap();
    api.tls_cert_secret = None;
    api.tls_key_secret = None;
    let bundle = crate::base::bundle::SecretsBundle::new(std::collections::BTreeMap::new());
    let fixes: Vec<String> = check_tls_cert_secrets(&config, Some(&bundle))
        .into_iter()
        .filter_map(|f| f.fix)
        .collect();
    assert_eq!(fixes.len(), 2, "{fixes:?}");
    assert!(fixes[0].contains("`proxy.tls.cert_secret`"), "{fixes:?}");
    assert!(fixes[1].contains("`proxy.tls.key_secret`"), "{fixes:?}");
}

/// Regression: with only `tls: auto` services, doctor skipped the
/// `proxy.tls` secrets. The Caddy renderer still needs them, so
/// `yoink up` failed on a secret that doctor never checked.
#[test]
fn missing_proxy_tls_secret_is_an_error_with_tls_auto_services() {
    let config = Config::parse_str(
            r#"
deploy: { networks: [n] }
hosts: [{ address: h1, user: deploy }]
secrets: { provider: age, recipients: [age1lvc8nwnhjruuaagj99nj3zp0djh7m7tvqs055yfl8mjcahxuvu4sn954gy] }
proxy:
  tls:
    cert_secret: CF_CERT
    key_secret: CF_KEY
services:
  - name: api
    image: img
    tag: t
    domain: api.example.com
    run: { port: 8080 }
"#,
        )
        .unwrap();
    let mut values = std::collections::BTreeMap::new();
    values.insert(
        "CF_CERT".to_string(),
        zeroize::Zeroizing::new("cert".to_string()),
    );
    let bundle = crate::base::bundle::SecretsBundle::new(values);
    let findings = check_tls_cert_secrets(&config, Some(&bundle));
    let errors: Vec<&str> = findings
        .iter()
        .filter(|f| f.severity == Severity::Error)
        .map(|f| f.title.as_str())
        .collect();
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert!(errors[0].contains("proxy.tls.key_secret"), "{errors:?}");
    assert!(errors[0].contains("CF_KEY"), "{errors:?}");
}

/// Regression: doctor only warned about a missing `proxy.email:`
/// while `yoink up` fails at Caddy render for a `tls: auto`
/// service. Doctor must report an error.
#[test]
fn missing_proxy_email_with_tls_auto_is_an_error() {
    let config = Config::parse_str(
        r#"
deploy: { networks: [n] }
hosts: [{ address: h1, user: deploy }]
services:
  - name: api
    image: img
    tag: t
    domain: api.example.com
    run: { port: 8080 }
"#,
    )
    .unwrap();
    let findings = check_proxied_services(&config);
    assert!(
        findings
            .iter()
            .any(|f| f.severity == Severity::Error && f.title.contains("proxy.email")),
        "{:?}",
        titles(&findings)
    );
    assert!(
        crate::proxy::caddy::render(&config, |_| vec![], None).is_err(),
        "up fails at render for the same config"
    );
}

/// The admin API of the proxy is on a unix socket, so `NET_RAW` on
/// a routed service gives no path to it. Doctor has no capability
/// finding any more.
#[test]
fn ingress_service_with_net_raw_is_no_finding() {
    let config = Config::parse_str(
        r#"
deploy: { networks: [n] }
hosts: [{ address: h1, user: deploy }]
services:
  - name: api
    image: img
    tag: t
    domain: api.example.com
    tls: off
    run: { port: 8080, options: { cap_add: [NET_RAW] } }
"#,
    )
    .unwrap();
    let findings = check_proxied_services(&config);
    assert!(
        !findings.iter().any(|f| f.title.contains("NET_RAW")),
        "{:?}",
        titles(&findings)
    );
}

/// Regression: with `proxy.enabled: false`, doctor reported the
/// missing `proxy.email:` as an error. yoink renders no Caddy
/// config then, and `yoink up` succeeds.
#[test]
fn missing_proxy_email_is_no_error_when_the_proxy_is_off() {
    let config = Config::parse_str(
        r#"
deploy: { networks: [n] }
hosts: [{ address: h1, user: deploy }]
proxy: { enabled: false }
services:
  - name: api
    image: img
    tag: t
    domain: api.example.com
    run: { port: 8080 }
"#,
    )
    .unwrap();
    assert!(!config.proxy_uses_acme());
    let findings = check_proxied_services(&config);
    assert!(
        !findings
            .iter()
            .any(|f| f.severity == Severity::Error && f.title.contains("proxy.email")),
        "{:?}",
        titles(&findings)
    );
}

/// Regression: doctor warned about a placeholder `proxy.email:`
/// without ACME (here an inline `proxy.tls` cert). The address
/// then gets no Let's Encrypt mail, so the warning was noise.
#[test]
fn placeholder_proxy_email_is_not_reported_without_acme() {
    let yaml = |tls: &str| {
        format!(
            r#"
deploy: {{ networks: [n] }}
hosts: [{{ address: h1, user: deploy }}]
proxy:
  email: you@example.com
{tls}
services:
  - name: api
    image: img
    tag: t
    domain: api.example.com
    run: {{ port: 8080 }}
"#
        )
    };
    let inline = Config::parse_str(&yaml(
        "  tls:\n    cert_secret: CF_CERT\n    key_secret: CF_KEY",
    ))
    .unwrap();
    assert!(!inline.proxy_uses_acme());
    let findings = check_proxied_services(&inline);
    assert!(
        !findings.iter().any(|f| f.title.contains("placeholder")),
        "{:?}",
        titles(&findings)
    );
    let acme = Config::parse_str(&yaml("")).unwrap();
    assert!(acme.proxy_uses_acme());
    let findings = check_proxied_services(&acme);
    assert!(
        findings
            .iter()
            .any(|f| f.severity == Severity::Warn && f.title.contains("placeholder")),
        "{:?}",
        titles(&findings)
    );
}

/// Regression: without ACME (here an inline `proxy.tls` cert),
/// doctor warned that "Let's Encrypt registration uses a
/// placeholder". No Let's Encrypt registration happens then.
#[test]
fn missing_proxy_email_is_not_reported_without_acme() {
    let config = Config::parse_str(
        r#"
deploy: { networks: [n] }
hosts: [{ address: h1, user: deploy }]
proxy:
  tls:
    cert_secret: CF_CERT
    key_secret: CF_KEY
services:
  - name: api
    image: img
    tag: t
    domain: api.example.com
    run: { port: 8080 }
"#,
    )
    .unwrap();
    let findings = check_proxied_services(&config);
    assert!(
        !findings.iter().any(|f| f.title.contains("proxy.email")),
        "{:?}",
        titles(&findings)
    );
}

/// Regression: a `tls: cert` service without `domain:`, or with the
/// proxy off, made doctor ask for the bundle. No Caddy config is
/// rendered for it, so the config deploys without a bundle.
#[test]
fn unrouted_tls_cert_services_do_not_need_the_bundle() {
    let config = |proxy: &str, domain: &str| {
        Config::parse_str(&format!(
            r#"
deploy: {{ networks: [n] }}
hosts: [{{ address: h1, user: deploy }}]
{proxy}
services:
  - name: api
    image: img
    tag: t
    {domain}
    tls: cert
    tls_cert_secret: API_CERT
    tls_key_secret: API_KEY
    run: {{ port: 8080 }}
"#
        ))
        .unwrap()
    };
    let no_domain = config("", "");
    assert!(!tls_needs_bundle(&no_domain));
    assert!(check_bundle_loaded(&no_domain, false, None).is_empty());

    let proxy_off = config("proxy: { enabled: false }", "domain: api.example.com");
    assert!(!tls_needs_bundle(&proxy_off));
    assert!(check_bundle_loaded(&proxy_off, false, None).is_empty());

    let routed = config("", "domain: api.example.com");
    assert!(tls_needs_bundle(&routed));
    assert_eq!(check_bundle_loaded(&routed, false, None).len(), 1);

    // The proxy runs for `proxy.tls`, but the unrouted service
    // needs no cert of its own in the bundle.
    let global = config(
        "proxy: { enabled: true, tls: { cert_secret: CF_CERT, key_secret: CF_KEY } }",
        "",
    );
    let bundle = crate::base::bundle::SecretsBundle::new(
        [("CF_CERT", "c"), ("CF_KEY", "k")]
            .into_iter()
            .map(|(k, v)| (k.to_string(), zeroize::Zeroizing::new(v.to_string())))
            .collect(),
    );
    let findings = check_tls_cert_secrets(&global, Some(&bundle));
    assert!(
        findings.iter().all(|f| f.severity != Severity::Error),
        "{:?}",
        titles(&findings)
    );
}

/// Regression: with `proxy.tls` set and no bundle, doctor reported
/// nothing, and no other check did when no service lists
/// `secrets:`. `yoink up` then fails at Caddy render.
#[test]
fn tls_certs_without_a_bundle_are_an_error() {
    let config = Config::parse_str(
        r#"
deploy: { networks: [n] }
hosts: [{ address: h1, user: deploy }]
proxy:
  tls:
    cert_secret: CF_CERT
    key_secret: CF_KEY
services:
  - name: api
    image: img
    tag: t
    domain: api.example.com
    run: { port: 8080 }
"#,
    )
    .unwrap();
    let findings = check_bundle_loaded(&config, false, None);
    assert!(
        findings
            .iter()
            .any(|f| f.severity == Severity::Error && f.title.contains("bundle")),
        "{:?}",
        titles(&findings)
    );
}

/// Regression: with services that reference secrets and TLS certs
/// that need the bundle, a missing bundle was reported twice. The
/// fix said to set `secrets:` even when the block was set and only
/// the load failed.
#[test]
fn a_missing_bundle_is_reported_once_with_a_fix_for_its_cause() {
    let yaml = |secrets: &str| {
        format!(
            r#"
deploy: {{ networks: [n] }}
hosts: [{{ address: h1, user: deploy }}]
{secrets}
proxy:
  tls:
    cert_secret: CF_CERT
    key_secret: CF_KEY
services:
  - name: api
    image: img
    tag: t
    domain: api.example.com
    secrets: [DB_URL]
    run: {{ port: 8080 }}
"#
        )
    };
    let missing = |config: &Config, error: Option<&str>| {
        let mut findings = check_bundle_loaded(config, false, error);
        findings.extend(check_tls_cert_secrets(config, None));
        findings.extend(check_secret_references(config, None));
        findings
            .into_iter()
            .filter(|f| f.severity == Severity::Error)
            .collect::<Vec<_>>()
    };

    let no_block = Config::parse_str(&yaml("")).unwrap();
    let findings = missing(&no_block, None);
    assert_eq!(findings.len(), 1, "{:?}", titles(&findings));
    assert!(
        findings[0]
            .title
            .contains("services that reference secrets and the TLS certs")
    );
    assert!(findings[0].title.contains("no `secrets:` block"));
    assert!(
        findings[0]
            .fix
            .as_deref()
            .unwrap()
            .contains("set `secrets:`")
    );

    let block = Config::parse_str(&yaml(
            "secrets:\n  provider: age\n  recipients: [age1lvc8nwnhjruuaagj99nj3zp0djh7m7tvqs055yfl8mjcahxuvu4sn954gy]",
        ))
        .unwrap();
    let findings = missing(&block, Some("read sealed file: not found"));
    assert_eq!(findings.len(), 1, "{:?}", titles(&findings));
    assert!(findings[0].title.contains("did not load"));
    assert_eq!(
        findings[0].detail.as_deref(),
        Some("read sealed file: not found")
    );
    assert!(
        !findings[0]
            .fix
            .as_deref()
            .unwrap()
            .contains("set `secrets:`")
    );

    assert!(check_bundle_loaded(&block, true, None).is_empty());
}

/// Regression: with a `secrets:` block and secrets referenced only
/// by a pre-deploy hook, doctor dropped the load error. `yoink up`
/// loads the bundle first and failed where doctor passed.
#[test]
fn a_failed_load_is_an_error_when_no_service_needs_the_bundle() {
    let config = Config::parse_str(
        r#"
hosts: [{ address: h1, user: deploy }]
secrets:
  provider: age
  recipients: [age1lvc8nwnhjruuaagj99nj3zp0djh7m7tvqs055yfl8mjcahxuvu4sn954gy]
hooks:
  pre_deploy:
    - name: migrate
      cmd: [./migrate]
      secrets: [DB_URL]
services:
  - name: api
    image: img
    tag: t
    run: { port: 8080 }
"#,
    )
    .unwrap();
    assert!(!services_reference_secrets(&config));
    assert!(!tls_needs_bundle(&config));
    let findings = check_bundle_loaded(&config, false, Some("decrypt failed"));
    assert_eq!(findings.len(), 1, "{:?}", titles(&findings));
    assert_eq!(findings[0].severity, Severity::Error);
    assert!(findings[0].title.contains("did not load"));
    assert_eq!(findings[0].detail.as_deref(), Some("decrypt failed"));

    // Without a `secrets:` block the load gives no bundle and no
    // error, and `yoink up` does not fail on it.
    let no_block = Config::parse_str(
        r#"
hosts: [{ address: h1, user: deploy }]
services:
  - name: api
    image: img
    tag: t
    run: { port: 8080 }
"#,
    )
    .unwrap();
    assert!(check_bundle_loaded(&no_block, false, None).is_empty());
}

fn titles(findings: &[Finding]) -> Vec<(Severity, &str)> {
    findings
        .iter()
        .map(|f| (f.severity, f.title.as_str()))
        .collect()
}

#[test]
fn identity_findings_report_the_source() {
    let f = identity_findings(
        "age1x",
        &sealed::IdentitySource::EnvKey,
        2,
        true,
        None,
        true,
    );
    assert_eq!(f.len(), 1);
    assert!(
        f[0].detail
            .as_deref()
            .unwrap()
            .contains("YOINK_AGE_KEY env var")
    );
}

#[test]
fn identity_findings_warn_when_keychain_and_file_hold_the_same_key() {
    let path = std::path::Path::new("/tmp/k.key");
    let f = identity_findings(
        "age1x",
        &sealed::IdentitySource::Keychain,
        2,
        true,
        Some(path),
        true,
    );
    assert_eq!(
        titles(&f)[1],
        (
            Severity::Warn,
            "the age identity is in the keychain and in a key file"
        )
    );
}

#[test]
fn identity_findings_warn_on_a_single_keychain_only_recipient() {
    let f = identity_findings(
        "age1x",
        &sealed::IdentitySource::Keychain,
        1,
        true,
        None,
        true,
    );
    assert_eq!(
        titles(&f)[1],
        (
            Severity::Warn,
            "the only recipient is a keychain-only identity"
        )
    );
    // A second recipient is the backup: no warning.
    let f = identity_findings(
        "age1x",
        &sealed::IdentitySource::Keychain,
        2,
        true,
        None,
        true,
    );
    assert_eq!(f.len(), 1);
}

/// The hint to move a key file into the keychain is an info line on
/// macOS only, and never a warning.
#[test]
fn identity_findings_hint_at_the_keychain_for_a_key_file_on_macos() {
    let source = sealed::IdentitySource::KeysDir("/tmp/k.key".into());
    let f = identity_findings("age1x", &source, 1, true, None, true);
    assert_eq!(
        titles(&f)[1],
        (Severity::Pass, "the age identity is a plaintext key file")
    );
    assert!(f[1].fix.as_deref().unwrap().contains("import --keychain"));
    assert_eq!(
        identity_findings("age1x", &source, 1, true, None, false).len(),
        1
    );
    // It is a warning, not a pass: that key cannot decrypt the file.
    let f = identity_findings("age1x", &source, 1, false, None, true);
    assert_eq!(
        titles(&f),
        [(
            Severity::Warn,
            "the age identity is not a recipient of this config"
        )]
    );
    // A legacy key that is not a recipient of the project: no hint.
    assert_eq!(
        identity_findings("age1x", &source, 1, false, None, true).len(),
        1
    );
    // `YOINK_AGE_KEY_FILE` outranks the keychain: no hint.
    let env_file = sealed::IdentitySource::EnvFile("/tmp/k.key".into());
    assert_eq!(
        identity_findings("age1x", &env_file, 1, true, None, true).len(),
        1
    );
}

#[test]
fn image_store_findings_name_the_transport_of_each_host() {
    use crate::docker_ops::{DockerError, DockerVersion, ImageStore};
    fn down<T>() -> Result<T, DockerError> {
        Err(DockerError::Invalid("unreachable".into()))
    }
    let host = |a: &str| Host {
        address: a.into(),
        user: "root".into(),
        port: None,
    };
    let version = || {
        Ok(DockerVersion {
            server_version: Some("27.5.1".into()),
            api_version: None,
            os: None,
            arch: None,
        })
    };
    let findings = check_image_stores(
        &[
            (host("old"), Ok(ImageStore::Classic)),
            (host("new"), Ok(ImageStore::Containerd)),
            (host("down"), down()),
            (host("odd"), down()),
        ],
        &[
            (host("old"), version()),
            (host("new"), version()),
            (host("down"), down()),
            (host("odd"), version()),
        ],
    );
    assert_eq!(
        titles(&findings),
        [
            (
                Severity::Pass,
                "old: classic image store; local images ship with tarball"
            ),
            (
                Severity::Pass,
                "new: containerd image store; local images ship with unregistry"
            ),
            (
                Severity::Warn,
                "odd: image store unknown; `--transport auto` tries unregistry"
            ),
        ]
    );
    assert!(
        findings[0]
            .detail
            .as_deref()
            .is_some_and(|d| d.contains("No action is needed"))
    );
}

#[test]
fn arches_compatible_pairs() {
    assert!(arches_compatible("x86_64", "amd64"));
    assert!(arches_compatible("aarch64", "arm64"));
    assert!(!arches_compatible("aarch64", "amd64"));
}

#[test]
fn canonical_platform_normalises() {
    assert_eq!(canonical_platform("x86_64"), "amd64");
    assert_eq!(canonical_platform("aarch64"), "arm64");
    assert_eq!(canonical_platform("nonsense"), "unknown");
}

#[test]
fn is_likely_hub_library_recognises_postgres() {
    assert!(is_likely_hub_library("postgres"));
    assert!(is_likely_hub_library("redis"));
    assert!(!is_likely_hub_library("ghcr.io/you/app"));
    assert!(!is_likely_hub_library("my-internal-app"));
}

#[test]
fn check_build_blocks_passes_clean_config() {
    let cfg = Config::parse_str(
            "deploy:\n  networks: [yoink]\nhosts:\n  - { address: h, user: u }\n\
             services:\n  - name: api\n    image: ghcr.io/me/api\n    run: { port: 8080, healthcheck_path: / }\n"
        )
        .unwrap();
    let f = check_build_blocks(&cfg);
    assert_eq!(f.len(), 1);
    assert_eq!(f[0].severity, Severity::Pass);
}

#[test]
fn check_build_blocks_warns_bare_image_without_build() {
    let cfg = Config::parse_str(
            "deploy:\n  networks: [yoink]\nhosts:\n  - { address: h, user: u }\n\
             services:\n  - name: my-tool\n    image: my-tool\n    run: { port: 8080, healthcheck_path: / }\n"
        )
        .unwrap();
    let f = check_build_blocks(&cfg);
    assert_eq!(f.len(), 1);
    assert_eq!(f[0].severity, Severity::Warn);
    assert!(f[0].title.contains("my-tool"));
}

#[test]
fn dockerfile_path_check_errors_when_missing() {
    let cfg = Config::parse_str(
            "deploy:\n  networks: [yoink]\nhosts:\n  - { address: h, user: u }\n\
             services:\n  - name: app\n    image: app\n    build: { context: nonexistent-dir }\n    run: { port: 8080, healthcheck_path: / }\n"
        )
        .unwrap();
    let f = check_dockerfile_paths(&cfg);
    assert_eq!(f.len(), 1);
    assert_eq!(f[0].severity, Severity::Error);
    assert!(f[0].title.contains("Dockerfile not found"));
}

#[test]
fn provider_command_missing_binary_errors() {
    let cfg = Config::parse_str(
        "deploy:\n  networks: [yoink]\nhosts:\n  - { address: h, user: u }\n\
             secrets: { provider: command, command: [\"definitely-not-a-real-binary-xyzzy\"] }\n\
             services:\n  - name: a\n    image: a\n    run: {}\n",
    )
    .unwrap();
    let f = check_provider_command(&cfg);
    assert_eq!(f.len(), 1);
    assert_eq!(f[0].severity, Severity::Error);
    assert!(f[0].title.contains("not found on PATH"));
}

#[test]
fn provider_command_present_passes() {
    // `sh` is on every reasonable PATH.
    let cfg = Config::parse_str(
        "deploy:\n  networks: [yoink]\nhosts:\n  - { address: h, user: u }\n\
             secrets: { provider: command, command: [sh, -c, \"echo X=1\"] }\n\
             services:\n  - name: a\n    image: a\n    run: {}\n",
    )
    .unwrap();
    let f = check_provider_command(&cfg);
    assert_eq!(f.len(), 1);
    assert_eq!(f[0].severity, Severity::Pass);
}

#[test]
fn which_on_path_finds_sh() {
    assert!(which_on_path("sh").is_some());
    assert!(which_on_path("definitely-not-on-path-xyzzy").is_none());
}

#[test]
fn check_build_blocks_skips_hub_library_bare_image() {
    let cfg = Config::parse_str(
        "deploy:\n  networks: [yoink]\nhosts:\n  - { address: h, user: u }\n\
             services:\n  - name: db\n    image: postgres\n    tag: \"16-alpine\"\n    run: {}\n",
    )
    .unwrap();
    let f = check_build_blocks(&cfg);
    assert_eq!(f.len(), 1);
    assert_eq!(f[0].severity, Severity::Pass);
}

#[test]
fn check_registry_consistency_passes_when_image_uses_configured_registry() {
    let cfg = Config::parse_str(
            "deploy:\n  networks: [yoink]\nhosts:\n  - { address: h, user: u }\n\
             registry:\n  server: ghcr.io\n  username_secret: U\n  password_secret: P\n\
             secrets: { provider: command, command: [sh, -c, \"echo X=1\"] }\n\
             services:\n  - name: api\n    image: ghcr.io/me/api\n    tag: v1\n    run: { port: 8080, healthcheck_path: / }\n"
        )
        .unwrap();
    let f = check_registry_consistency(&cfg);
    assert_eq!(f.len(), 1);
    assert_eq!(f[0].severity, Severity::Pass);
    assert!(f[0].title.contains("ghcr.io"));
}

#[test]
fn check_registry_consistency_warns_on_orphan_registry_block() {
    let cfg = Config::parse_str(
            "deploy:\n  networks: [yoink]\nhosts:\n  - { address: h, user: u }\n\
             registry:\n  server: 4db05qgnlk.registry.depot.dev\n  username_secret: U\n  password_secret: P\n\
             secrets: { provider: command, command: [sh, -c, \"echo X=1\"] }\n\
             services:\n  - name: db\n    image: postgres\n    tag: \"16\"\n    run: { port: 5432, healthcheck_path: / }\n"
        )
        .unwrap();
    let f = check_registry_consistency(&cfg);
    assert_eq!(f.len(), 1);
    assert_eq!(f[0].severity, Severity::Warn);
    assert!(f[0].title.contains("no service references it"));
}

#[test]
fn check_registry_consistency_silent_without_registry_block() {
    let cfg = Config::parse_str(
            "deploy:\n  networks: [yoink]\nhosts:\n  - { address: h, user: u }\n\
             services:\n  - name: api\n    image: ghcr.io/me/api\n    tag: v1\n    run: { port: 8080, healthcheck_path: / }\n"
        )
        .unwrap();
    let f = check_registry_consistency(&cfg);
    assert!(f.is_empty(), "no registry block → no finding (good or bad)");
}

#[test]
fn check_registry_consistency_reports_each_registries_entry() {
    let cfg = Config::parse_str(
            "deploy:\n  networks: [yoink]\nhosts:\n  - { address: h, user: u }\n\
             registries:\n\
             \x20 - { server: ghcr.io, username_secret: U, password_secret: P }\n\
             \x20 - { server: quay.io, username_secret: U2, password_secret: P2 }\n\
             secrets: { provider: command, command: [sh, -c, \"echo X=1\"] }\n\
             services:\n  - name: api\n    image: ghcr.io/me/api\n    tag: v1\n    run: { port: 8080, healthcheck_path: / }\n"
        )
        .unwrap();
    let f = check_registry_consistency(&cfg);
    assert_eq!(f.len(), 2, "one finding per registry");
    assert_eq!(f[0].severity, Severity::Pass);
    assert!(f[0].title.contains("ghcr.io"));
    assert!(f[0].title.contains("1 service(s)"));
    assert_eq!(f[1].severity, Severity::Warn);
    assert!(f[1].title.contains("quay.io"));
    assert!(f[1].title.contains("no service references it"));
}

/// Local images do not ship to the local host, so doctor does not ask
/// it for its image store.
#[tokio::test]
async fn doctor_skips_the_image_store_of_the_local_host() {
    use crate::docker_ops::{FakeDockerOps, ImageStore, RecordedCall};
    let config = Config::parse_str(
        "hosts: [{ address: local, user: u }, { address: h1, user: u }]\nservices: []\n",
    )
    .unwrap();
    let ops = Arc::new(FakeDockerOps::new());
    ops.set_image_store("h1", ImageStore::Containerd);
    let findings = run_doctor(&config, ops.clone()).await;
    let asked: Vec<String> = ops
        .calls()
        .into_iter()
        .filter_map(|c| match c {
            RecordedCall::ImageStore(h) => Some(h.address),
            _ => None,
        })
        .collect();
    assert_eq!(asked, ["h1"]);
    let local_store = |t: &str| t.starts_with("local:") && t.contains("image store");
    assert!(!titles(&findings).iter().any(|(_, t)| local_store(t)));
}
