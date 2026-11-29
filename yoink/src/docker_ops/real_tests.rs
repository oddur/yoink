//! Tests of `real.rs`.

use super::*;

/// Regression: the port strings dropped `HostIp`, so diff saw a
/// publish pinned to a host ip as drift.
#[test]
fn parse_inspect_ports_keep_a_pinned_host_ip() {
    use bollard::models::{ContainerInspectResponse, NetworkSettings, PortBinding};
    let bind = |ip: &str, port: &str| PortBinding {
        host_ip: Some(ip.into()),
        host_port: Some(port.into()),
    };
    let ports = HashMap::from([
        (
            "80/tcp".to_string(),
            Some(vec![bind("0.0.0.0", "80"), bind("::", "80")]),
        ),
        ("81/tcp".to_string(), Some(vec![bind("127.0.0.1", "8081")])),
        ("82/udp".to_string(), Some(vec![bind("::1", "8082")])),
        ("83/tcp".to_string(), Some(vec![bind("", "8083")])),
        ("84/tcp".to_string(), None),
    ]);
    let resp = ContainerInspectResponse {
        network_settings: Some(NetworkSettings {
            ports: Some(ports),
            ..Default::default()
        }),
        ..Default::default()
    };
    assert_eq!(
        parse_inspect("c", &resp).ports,
        [
            "(unpublished) 84/tcp",
            "127.0.0.1:8081:81/tcp",
            "8083:83/tcp",
            "80:80/tcp",
            "80:80/tcp",
            "[::1]:8082:82/udp",
        ]
    );
}

#[test]
fn system_time_of_docker_info_parses_with_any_offset() {
    // 2026-11-28T12:00:00Z
    let utc = 1_795_867_200;
    assert_eq!(
        parse_system_time("2026-11-28T12:00:00.123456789Z"),
        Some(utc)
    );
    assert_eq!(parse_system_time("2026-11-28T12:00:00Z"), Some(utc));
    assert_eq!(parse_system_time("2026-11-28T13:00:00.5+01:00"), Some(utc));
    assert_eq!(
        parse_system_time("2026-11-28T06:30:00.000000001-05:30"),
        Some(utc)
    );
    assert_eq!(parse_system_time("not a time"), None);
    assert_eq!(parse_system_time("2026-11-28T12:00:00"), None);
}

/// A leaked probe must not look foreign on the admin network, so
/// each probe has the yoink labels.
#[test]
fn probe_bodies_have_the_yoink_probe_labels() {
    for body in [
        probe_body("yoink-proxy-admin", Vec::new()),
        probe_body_with_image(HEALTHCHECK_TCP_IMAGE, "yoink-proxy-admin", Vec::new()),
    ] {
        let labels = body.labels.expect("labels");
        assert_eq!(
            labels.get("yoink.managed").map(String::as_str),
            Some("true")
        );
        assert_eq!(labels.get("yoink.role").map(String::as_str), Some("probe"));
        assert!(!labels.contains_key("yoink.service"));
    }
}
