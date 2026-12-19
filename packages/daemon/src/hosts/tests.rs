use super::target::Endpoint;
use super::*;

fn isolated(home: &std::path::Path) -> HostsService {
    let service = HostsService::new(Weak::new());
    service.inner.home.set(home.to_owned()).unwrap();
    service
        .inner
        .identity
        .set(json!({"serverId":"srv_local","label":"test"}))
        .unwrap();
    // Storage tests do not acquire any network or external process resources.
    service.inner.closed.store(true, Ordering::Release);
    service
}
#[tokio::test]
async fn registration_deduplicates_intent_and_preserves_ownership() {
    let directory = tempfile::tempdir().unwrap();
    let service = isolated(directory.path());
    let input = json!({"connection":"127.0.0.1:6767","sourceKey":"device","metadata":{"z":"last","a":"first"}});
    let first = service.add(&input, "owner-a").await.unwrap();
    let same=service.add(&json!({"metadata":{"a":"first","z":"last"},"sourceKey":"device","connection":"127.0.0.1:6767"}),"owner-a").await.unwrap();
    assert_eq!(first["registrationId"], same["registrationId"]);
    assert!(first.get("connection").is_none());
    assert_eq!(first.get("os"), Some(&Value::Null));
    let conflict = service
        .add(
            &json!({"connection":"127.0.0.1:6768","sourceKey":"device"}),
            "owner-a",
        )
        .await
        .unwrap_err();
    assert_eq!(
        conflict.downcast_ref::<HostError>().unwrap().code,
        "source_conflict"
    );
    let id = first["registrationId"].as_str().unwrap();
    service
        .update(
            id,
            &json!({"label":"Shared label","enabled":false}),
            "owner-b",
            false,
        )
        .await
        .unwrap();
    let denied = service
        .update(
            id,
            &json!({"connection":"127.0.0.1:6768"}),
            "owner-b",
            false,
        )
        .await
        .unwrap_err();
    assert_eq!(
        denied.downcast_ref::<HostError>().unwrap().code,
        "permission_denied"
    );
    assert!(service.remove(id, "owner-b", false).await.is_err());
    service.remove(id, "access-manager", true).await.unwrap();
    let saved: Value = serde_json::from_slice(
        &tokio::fs::read(directory.path().join("hosts.json"))
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(saved, json!([]));
}
#[tokio::test]
async fn invalid_saved_connection_does_not_block_other_registrations() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    let app = AppState::new(home.clone(), root.path().into(), root.path().join("psess"));
    app.config
        .initialize_with_overrides(&json!({"listen":"127.0.0.1:0"}))
        .await
        .unwrap();
    let row = |id: &str, connection: &str, enabled: bool| {
        json!({"registrationId":id,"connection":connection,"serverId":null,"label":null,
            "metadata":{},"source":{"id":"owner","key":id},"enabled":enabled,
            "status":"disabled","targetDescription":"saved","lastOnlineAt":null,
            "nextRetryAt":null,"error":null})
    };
    tokio::fs::write(
        home.join("hosts.json"),
        serde_json::to_vec(&[
            row("broken", "127.0.0.1:0", true),
            row("old", "relay://127.0.0.1:1/srv_one?key=secret", true),
            row("healthy", "127.0.0.1:6767", false),
        ])
        .unwrap(),
    )
    .await
    .unwrap();

    app.transport.prepare().await.unwrap();
    let service = &app.transport.hosts;
    let mut changes = service.inner.changes.subscribe();
    app.transport.start().await.unwrap();
    let directory = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            changes.changed().await.unwrap();
            let directory = service.list().await.unwrap();
            let hosts = &directory["hosts"];
            if hosts[0]["status"] == "error" && hosts[1]["status"] == "error" {
                break directory;
            }
        }
    })
    .await
    .unwrap();
    for index in [0, 1] {
        let host = &directory["hosts"][index];
        assert_eq!(host["error"]["code"], "invalid_connection");
        assert!(host["nextRetryAt"].is_null());
        assert!(!host.to_string().contains("secret"));
    }
    assert_eq!(directory["hosts"][2]["registrationId"], "healthy");
    assert_eq!(directory["hosts"][2]["status"], "disabled");
    app.transport.shutdown().await.unwrap();
}

#[tokio::test]
async fn failed_persistence_does_not_publish_registration() {
    let directory = tempfile::tempdir().unwrap();
    tokio::fs::create_dir(directory.path().join("hosts.json"))
        .await
        .unwrap();
    let service = isolated(directory.path());
    let revision = *service.inner.changes.borrow();
    assert!(
        service
            .add(&json!({"connection":"127.0.0.1:6767"}), "owner")
            .await
            .is_err()
    );
    assert!(service.inner.rows.read().unwrap().is_empty());
    assert_eq!(*service.inner.changes.borrow(), revision);
}
#[tokio::test]
async fn updates_retain_unknown_fields_and_identity_until_explicit_replacement() {
    let directory = tempfile::tempdir().unwrap();
    let service = isolated(directory.path());
    let initial = service
        .add(&json!({"connection":"127.0.0.1:6767"}), "owner")
        .await
        .unwrap();
    let id = initial["registrationId"].as_str().unwrap();
    {
        let mut rows = service.inner.rows.write().unwrap();
        rows[0]["futureGrant"] = json!({"ceiling":["workspace.read"]});
        rows[0]["serverId"] = json!("srv_pinned");
        rows[0]["os"] = json!("windows");
    }
    let changed = service
        .update(id, &json!({"connection":"127.0.0.1:6768"}), "owner", false)
        .await
        .unwrap();
    assert_eq!(changed["serverId"], "srv_pinned");
    assert_eq!(changed["os"], "windows");
    assert_eq!(
        changed["futureGrant"],
        json!({"ceiling":["workspace.read"]})
    );
    assert!(
        service
            .update(id, &json!({"replaceIdentity":true}), "owner", false)
            .await
            .is_err()
    );
    let replaced = service
        .update(
            id,
            &json!({"replaceIdentity":true,"connection":"127.0.0.1:6769"}),
            "owner",
            false,
        )
        .await
        .unwrap();
    assert!(replaced["serverId"].is_null());
    assert_eq!(replaced.get("os"), Some(&Value::Null));
    let saved: Value = serde_json::from_slice(
        &tokio::fs::read(directory.path().join("hosts.json"))
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        saved[0]["futureGrant"],
        json!({"ceiling":["workspace.read"]})
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            tokio::fs::metadata(directory.path().join("hosts.json"))
                .await
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }
}
#[test]
fn binary_routes_preserve_payload_and_reject_malformed_ids() {
    let body = [0x11, 0x03, b'i', b'd', b'1', 0, 255];
    let frame = encode_frame("route-π", &body).unwrap();
    let (id, start) = decode_frame(&frame).unwrap();
    assert_eq!(id, "route-π");
    assert_eq!(&frame[start..], body);
    assert!(decode_frame(&[0x30, 0, 1, 0xff, 1]).is_err());
    assert!(decode_frame(&[0x30, 1, 1]).is_err());
    assert!(encode_frame("", &body).is_err());
    let max = "x".repeat(256);
    assert!(encode_frame(&max, &body).is_ok());
    assert!(encode_frame(&(max + "x"), &body).is_err());
}
#[test]
fn connection_grammar_hides_credentials_and_preserves_native_endpoints() {
    let target = Target::parse("wss://example.test/?password=secret&custom=hidden").unwrap();
    assert_eq!(target.description, "wss://example.test");
    assert_eq!(target.password.as_deref(), Some("secret"));
    let Endpoint::Socket { url, .. } = target.endpoint else {
        panic!("socket expected")
    };
    assert!(url.contains("custom=hidden"));
    assert!(!url.contains("password"));
    assert!(url.contains("/ws?"));
    let ssh =
        Target::parse("ssh://user@example.test:2222?daemonPort=7000&password=private").unwrap();
    assert_eq!(ssh.password.as_deref(), Some("private"));
    let Endpoint::Ssh {
        host,
        port: Some(2222),
        daemon_port: 7000,
    } = ssh.endpoint
    else {
        panic!("ssh endpoint must preserve the requested host and ports")
    };
    assert_eq!(host, "user@example.test");
    for invalid in [
        "ssh://-option",
        "ssh://host?daemonPort=1&daemonPort=2",
        "tcp://host:6767/path",
        "host:0",
        "ws://user:secret@host/",
        "ssh://host?unknown=secret",
        "relay://relay.example:443/srv_one?key=secret&ssl=true",
        "wss://example.test/ws?role=client&serverId=srv_one&v=2",
        "https://example.test/#connect=relay%3A%2F%2Fexample.test",
        "https://example.test/#offer=secret",
    ] {
        let error = Target::parse(invalid).err().unwrap();
        assert_eq!(
            error.downcast_ref::<HostError>().unwrap().code,
            "invalid_connection"
        );
        assert!(!error.to_string().contains("secret"));
    }
    assert!(matches!(
        Target::parse("unix:///tmp/psess.sock").unwrap().endpoint,
        Endpoint::Socket { ipc: Some(_), .. }
    ));
    assert!(matches!(
        Target::parse("pipe://\\\\.\\pipe\\psess").unwrap().endpoint,
        Endpoint::Socket { ipc: Some(_), .. }
    ));
    let ssh = Target::parse("ssh://host?daemonPort=6.767e3").unwrap();
    assert!(matches!(
        ssh.endpoint,
        Endpoint::Ssh {
            daemon_port: 6767,
            ..
        }
    ));
}
