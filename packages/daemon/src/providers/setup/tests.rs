use super::*;
use crate::transport::{OutboundFrame, SourceConfig};
use std::sync::RwLock;

fn config() -> SourceConfig {
    SourceConfig {
        id: "same-source-id".into(),
        session_id: "same-session".into(),
        client_id: "same-client".into(),
        capabilities: json!({"owned_subscriptions":true}),
        principal: json!({"kind":"owner","id":"owner"}),
        permissions: Arc::new(RwLock::new(["daemon.manage".to_owned()].into())),
        routed: false,
        app_version: None,
        cancel: CancellationToken::new(),
    }
}

#[test]
fn provider_setup_decode_rejects_extra_fields_and_unbounded_answers() {
    let start = json!({"type":"provider_setup_request","requestId":"1","provider":"omp","operation":"start"});
    assert!(matches!(decode(&start), Ok(("omp", Operation::Start))));
    for (key, value) in [
        ("cwd", json!("/tmp")),
        ("argv", json!(["/bin/sh"])),
        ("setupId", Value::Null),
        ("provider", json!("x".repeat(129))),
    ] {
        let mut malformed = start.clone();
        malformed[key] = value;
        assert!(decode(&malformed).is_err());
    }
    let mut answer = json!({"type":"provider_setup_request","requestId":"1","provider":"omp",
        "operation":"answer","setupId":Uuid::new_v4(),"stepId":"first","value":""});
    assert!(matches!(
        decode(&answer),
        Ok(("omp", Operation::Answer(_, "first", "")))
    ));
    for value in [
        Value::Null,
        json!(42),
        json!("x\n"),
        json!("🅰".repeat(1025)),
    ] {
        answer["value"] = value;
        assert!(decode(&answer).is_err());
    }
    answer["value"] = json!("ok");
    answer["stepId"] = json!("bad step");
    assert!(decode(&answer).is_err());
}

#[tokio::test]
async fn provider_setup_rejects_owner_looking_mcp_before_resolving_any_config() {
    let broker = SetupBroker::default();
    let mut config = config();
    config.capabilities[UI_V2_CAPABILITY] = true.into();
    let (ordinary, mut output) = RequestContext::attach(config);
    let message = json!({"type":"provider_setup_request","requestId":"mcp","provider":"omp","operation":"start"});
    broker
        .handle(
            &Weak::new(),
            &ordinary.for_request(message.clone()),
            &message,
        )
        .await
        .unwrap();
    let frame = output.recv().await.unwrap();
    let OutboundFrame::Text(text) = &frame.frame else {
        panic!("expected response");
    };
    let response: Value = serde_json::from_str(text).unwrap();
    assert_eq!(response["message"]["type"], "provider_setup_response");
    assert_eq!(
        response["message"]["payload"],
        json!({"requestId":"mcp","setupId":null,"step":null,"error":DENIED})
    );
    assert!(broker.inner.sessions.lock().unwrap().is_empty());
}

#[tokio::test]
async fn provider_setup_validates_the_line_limit_step_shapes_and_https_authority() {
    for value in [
        json!({"kind":"verify","id":"id","label":"label","url":"file:///secrets"}),
        json!({"kind":"verify","id":"id","label":"label","url":"https:///host"}),
        json!({"kind":"verify","id":"id","label":"label","url":"https://@host/"}),
        json!({"kind":"verify","id":"id","label":"label","url":"https://user:secret@host/"}),
        json!({"kind":"verify","id":"id","label":"label","url":"https://good.example\\@evil/"}),
        json!({"kind":"verify","id":"id","label":"label","url":"https://good.example/","code":null}),
        json!({"kind":"input","id":"id","label":"a\u{001b}","url":"https://example.org"}),
        json!({"kind":"input","id":"id","label":"a\u{001b}"}),
        json!({"kind":"select","id":"id","label":"label","options":[{"value":"same","label":"first"},{"value":"same","label":"second"}]}),
        json!({"kind":"done","id":"id","label":"label","refreshNeeded":"true"}),
    ] {
        let line = format!("{value}\n");
        assert!(
            read_step(&mut BufReader::new(line.as_bytes()), &mut Vec::new())
                .await
                .is_none()
        );
    }
    let line = b"{\"kind\":\"verify\",\"id\":\"id\",\"label\":\"Verify\",\"url\":\"https://example.org/device?q=ab\",\"code\":\"AAAA-BBBB\"}";
    assert!(
        read_step(&mut BufReader::new(line.as_slice()), &mut Vec::new())
            .await
            .is_none()
    );
    let mut exact = line.to_vec();
    exact.resize(MAX_LINE - 1, b' ');
    exact.push(b'\n');
    assert!(
        read_step(&mut BufReader::new(exact.as_slice()), &mut Vec::new())
            .await
            .is_some()
    );
    exact.insert(MAX_LINE - 1, b' ');
    assert!(
        read_step(&mut BufReader::new(exact.as_slice()), &mut Vec::new())
            .await
            .is_none()
    );
}

#[tokio::test]
async fn provider_setup_forwards_ascii_verification_urls_to_the_gui() {
    let row = json!({"kind":"verify","id":"id","label":"Verify","url":"https://bücher.example/device?q=ab"});
    let line = format!("{row}\n");
    let step = read_step(&mut BufReader::new(line.as_bytes()), &mut Vec::new())
        .await
        .unwrap();
    let wire = step.wire(true);
    let raw = wire["url"].as_str().unwrap();
    assert_eq!(raw, "https://xn--bcher-kva.example/device?q=ab");
    assert_eq!(
        psess_url::Url::parse(raw).unwrap().host_str(),
        Some("xn--bcher-kva.example")
    );
}

#[tokio::test]
async fn provider_setup_drops_unrecognized_helper_metadata_without_dropping_the_step() {
    for metadata in [
        Value::Null,
        json!("secret text"),
        json!(0),
        json!({"tls_error":null}),
    ] {
        for (kind, field, label) in [
            ("input", "masked", "Enter a value"),
            ("done", "reason", "Provider setup completed"),
            ("error", "reason", "Provider setup failed"),
        ] {
            let mut row = json!({"kind":kind,"id":"step","label":"Enter a value"});
            row[field] = metadata.clone();
            let line = format!("{row}\n");
            let mut step = read_step(&mut BufReader::new(line.as_bytes()), &mut Vec::new())
                .await
                .expect("metadata must not invalidate a known step");
            step.sanitize_terminal();
            assert_eq!(
                step.wire(true),
                json!({"kind":kind,"id":"step","label":label})
            );
        }
    }
}

#[cfg(unix)]
mod process_tests {
    use super::*;

    const SELECT: &str = r#"
        echo '{"kind":"select","id":"method","label":"Pick one","options":[{"label":"Good","value":"yes"}]}'
        IFS= read -r answer
        [ "$answer" = '{"id":"method","value":"yes"}' ] || exit 1
        echo '{"kind":"input","id":"secret","label":"Enter a value"}'
        IFS= read -r answer
        [ "$answer" = '{"id":"secret","value":"secret input"}' ] || exit 1
        echo '{"kind":"done","id":"finished","label":"secret input","refreshNeeded":true}'
    "#;
    const VERIFY: &str = r#"
        echo '{"kind":"verify","id":"verify","label":"Open the link","url":"https://example.org/device","code":"ABCD"}'
        IFS= read -r unexpected_answer
        echo '{"kind":"done","id":"unexpected","label":"Should not see stdin"}'
    "#;

    fn command(script: &str) -> CommandSpec {
        CommandSpec {
            program: "/bin/sh".to_owned(),
            args: vec!["-c".to_owned(), script.to_owned()],
            cwd: None,
            env: Default::default(),
            clear_env: true,
        }
    }

    async fn step(session: &Session) -> Value {
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Some(step) = session.poll().unwrap() {
                    break json!(&*step);
                }
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        })
        .await
        .expect("helper did not emit a step")
    }

    async fn closed(session: &Session) {
        tokio::time::timeout(Duration::from_secs(2), session.closed.cancelled())
            .await
            .expect("helper did not stop");
    }

    #[tokio::test]
    async fn provider_setup_answers_only_the_current_step_and_never_echoes_input() {
        let (source, _) = RequestContext::attach_test_interactive_owner(config());
        let broker = SetupBroker::default();
        let id = broker
            .start(&source, "omp", command(SELECT), || true)
            .unwrap();
        let session = broker.owned(&source, "omp", id).unwrap();
        assert_eq!(step(&session).await["id"], "method");
        assert!(session.answer("old", "yes").is_err());
        assert!(session.answer("method", "unknown").is_err());
        session.answer("method", "yes").unwrap();
        assert!(session.answer("method", "yes").is_err());
        assert_eq!(step(&session).await["id"], "secret");
        session.answer("secret", "secret input").unwrap();
        let terminal = step(&session).await;
        assert_eq!(terminal["kind"], "done");
        assert_eq!(terminal["refreshNeeded"], true);
        assert!(!terminal.to_string().contains("secret input"));
        broker.shutdown().await;
    }

    #[tokio::test]
    async fn provider_setup_v2_metadata_reaches_only_opted_in_direct_owners() {
        use psess_protocol::wire::{Direction, parse_envelope, validate_session};

        let script = r#"
            echo '{"kind":"input","id":"region","label":"Region","masked":false}'
            IFS= read -r answer
            echo '{"kind":"done","id":"finished","label":"https://example.org/secret","reason":"no_models"}'
        "#;
        let broker = SetupBroker::default();
        for v2 in [false, true] {
            let mut config = config();
            if v2 {
                config.capabilities[UI_V2_CAPABILITY] = true.into();
            }
            let (source, mut output) = RequestContext::attach_test_interactive_owner(config);
            let id = broker
                .start(&source, "omp", command(script), || true)
                .unwrap();
            let session = broker.owned(&source, "omp", id).unwrap();
            let message = json!({"type":"provider_setup_request","requestId":"poll","provider":"omp","operation":"poll","setupId":id});
            for expected in [
                json!({"kind":"input","id":"region","label":"Region"}),
                json!({"kind":"done","id":"finished","label":"Provider setup completed"}),
            ] {
                step(&session).await;
                broker
                    .handle(&Weak::new(), &source.for_request(message.clone()), &message)
                    .await
                    .unwrap();
                let frame = output.recv().await.unwrap();
                let OutboundFrame::Text(text) = &frame.frame else {
                    panic!("expected response");
                };
                let response: Value = serde_json::from_str(text).unwrap();
                validate_session(&response["message"], Direction::Outbound).unwrap();
                parse_envelope(text.as_bytes(), Direction::Outbound).unwrap();
                let mut expected = expected;
                if expected["kind"] == "input" {
                    if v2 {
                        expected["masked"] = false.into();
                    }
                    session.answer("region", "us-east-1").unwrap();
                } else if v2 {
                    expected["reason"] = "no_models".into();
                }
                assert_eq!(response["message"]["payload"]["step"], expected);
            }
        }
        broker.shutdown().await;
    }

    #[tokio::test]
    async fn provider_setup_is_opaque_to_guessed_ids_and_reconnection_and_cancel_reaps() {
        let (source, mut output) = RequestContext::attach_test_interactive_owner(config());
        let (reconnected, _) = RequestContext::attach_test_interactive_owner(config());
        let (ordinary, _) = RequestContext::attach(config());
        let broker = SetupBroker::default();
        let id = broker
            .start(&source, "omp", command(VERIFY), || true)
            .unwrap();
        let session = broker.owned(&source, "omp", id).unwrap();
        assert_eq!(step(&session).await["kind"], "verify");
        assert!(session.answer("verify", "unexpected secret").is_err());
        assert!(
            broker
                .start(&reconnected, "omp", command(VERIFY), || true)
                .is_err()
        );
        assert!(matches!(
            broker.owned(&source, "omp", Uuid::new_v4()),
            Err(GONE)
        ));
        assert!(matches!(broker.owned(&source, "another", id), Err(GONE)));
        assert!(matches!(broker.owned(&reconnected, "omp", id), Err(GONE)));
        assert!(matches!(broker.owned(&ordinary, "omp", id), Err(DENIED)));
        assert_eq!(session.poll().unwrap().unwrap().id(), "verify");

        let message = json!({"type":"provider_setup_request","requestId":"cancel","provider":"omp","operation":"cancel","setupId":id});
        broker
            .handle(&Weak::new(), &source.for_request(message.clone()), &message)
            .await
            .unwrap();
        let frame = output.recv().await.unwrap();
        let OutboundFrame::Text(text) = &frame.frame else {
            panic!("expected response");
        };
        assert_eq!(
            serde_json::from_str::<Value>(text).unwrap()["message"]["payload"],
            json!({"requestId":"cancel","setupId":id,"step":null})
        );
        assert!(session.closed.is_cancelled());
        assert!(matches!(broker.owned(&source, "omp", id), Err(GONE)));
        assert!(
            broker
                .start(&source, "omp", command(VERIFY), || true)
                .is_ok()
        );
        broker.shutdown().await;
    }

    #[tokio::test]
    async fn provider_setup_cleans_up_disconnected_idle_expired_and_shutdown_helpers() {
        let broker = SetupBroker::default();
        for stop in ["disconnect", "idle", "lifetime", "shutdown"] {
            let (source, _) = RequestContext::attach_test_interactive_owner(config());
            let id = broker
                .start(&source, "omp", command(VERIFY), || true)
                .unwrap();
            let session = broker.owned(&source, "omp", id).unwrap();
            assert_eq!(step(&session).await["kind"], "verify");
            match stop {
                "disconnect" => source.detach(),
                "idle" => {
                    tokio::time::pause();
                    tokio::time::advance(IDLE).await;
                    assert!(matches!(session.poll(), Err(GONE)));
                    tokio::time::resume();
                }
                "lifetime" => {
                    tokio::time::pause();
                    for _ in 0..LIFETIME.as_secs() / 60 - 1 {
                        tokio::time::advance(Duration::from_secs(60)).await;
                        assert!(session.poll().is_ok());
                    }
                    tokio::time::advance(Duration::from_secs(60)).await;
                    assert!(matches!(session.poll(), Err(GONE)));
                    tokio::time::resume();
                }
                "shutdown" => broker.shutdown().await,
                _ => unreachable!(),
            }
            closed(&session).await;
            assert!(broker.inner.sessions.lock().unwrap().is_empty());
        }
    }

    #[tokio::test]
    async fn provider_setup_uses_only_enabled_configuration_and_the_trusted_home() {
        let root = tempfile::tempdir().unwrap();
        let trusted_home = root.path().canonicalize().unwrap();
        let app = AppState::new(
            root.path().join("daemon"),
            trusted_home.clone(),
            std::env::current_exe().unwrap(),
        );
        let command = format!(
            "test \"$PWD\" = \"$SETUP_HOME\" && test \"$PASSESSION_SETUP_UI_VERSION\" = 2 || exit 1\n{VERIFY}"
        );
        let mut daemon_config = json!({"providerOverrides":{"omp":{
            "enabled":false,
            "command":["/missing/omp-fixture"],
            "env":{"SETUP_HOME":trusted_home, "PASSESSION_SETUP_UI_VERSION":"1"},
            "options":{"catalogDiscovery":"manual","setupCommand":["/bin/sh","-c",command]}
        }}});
        let (source, _) = RequestContext::attach_test_interactive_owner(config());
        let broker = SetupBroker::default();
        let app_ref = Arc::downgrade(&app);
        app.providers
            .apply_config(&daemon_config, &Value::Null)
            .await
            .unwrap();
        assert!(matches!(
            broker.start_configured(&app_ref, &source, "omp"),
            Err(UNAVAILABLE)
        ));
        assert!(matches!(
            broker.start_configured(&app_ref, &source, "pi"),
            Err(UNAVAILABLE)
        ));

        daemon_config["providerOverrides"]["omp"]["enabled"] = json!(true);
        app.providers
            .apply_config(&daemon_config, &Value::Null)
            .await
            .unwrap();
        let id = broker.start_configured(&app_ref, &source, "omp").unwrap();
        let session = broker.owned(&source, "omp", id).unwrap();
        assert_eq!(step(&session).await["kind"], "verify");

        daemon_config["providerOverrides"]["omp"]["enabled"] = json!(false);
        app.providers
            .apply_config(&daemon_config, &Value::Null)
            .await
            .unwrap();
        assert!(matches!(session.poll(), Err(GONE)));
        broker.shutdown().await;
        app.providers.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn provider_setup_reports_only_safe_errors_for_malformed_helper_output() {
        let (source, _) = RequestContext::attach_test_interactive_owner(config());
        let broker = SetupBroker::default();
        let id = broker
            .start(
                &source,
                "omp",
                command("echo hidden-secret; echo stderr-secret >&2"),
                || true,
            )
            .unwrap();
        let session = broker.owned(&source, "omp", id).unwrap();
        assert_eq!(
            step(&session).await,
            json!({"kind":"error","id":"error","label":"Provider setup failed"})
        );
        broker.shutdown().await;
    }
}
