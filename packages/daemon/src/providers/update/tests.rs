use super::*;
use crate::transport::{OutboundFrame, SourceConfig};
use std::sync::RwLock;

fn source(manage: bool, routed: bool, principal: &str) -> SourceConfig {
    SourceConfig {
        id: "update-source".into(),
        session_id: "update-session".into(),
        client_id: "update-client".into(),
        capabilities: json!({"owned_subscriptions":true}),
        principal: json!({"id":principal,"kind":principal}),
        permissions: Arc::new(RwLock::new(if manage {
            ["daemon.manage".to_owned()].into()
        } else {
            Default::default()
        })),
        routed,
        app_version: None,
        cancel: CancellationToken::new(),
    }
}

fn message(provider: &str, operation: &str) -> Value {
    json!({"type":"provider_update_request","requestId":"update","provider":provider,"operation":operation})
}

fn decode_reply(frame: &OutboundFrame) -> Value {
    let OutboundFrame::Text(text) = frame else {
        panic!("expected a provider update response");
    };
    let full: Value = serde_json::from_str(text).unwrap();
    assert_eq!(full["message"]["type"], "provider_update_response");
    let reply = full["message"]["payload"].clone();
    assert_eq!(reply["requestId"], "update");
    reply
}

#[tokio::test]
async fn provider_update_denies_without_manage_routed_and_non_owner_sources() {
    let broker = UpdateBroker::default();
    for config in [
        source(false, false, "owner"),
        source(true, true, "owner"),
        source(true, false, "agent"),
    ] {
        let (context, mut output) = RequestContext::attach(config);
        let request = message("omp", "start");
        broker
            .handle(
                &Weak::new(),
                &context.for_request(request.clone()),
                &request,
            )
            .await
            .unwrap();
        let reply = decode_reply(&output.recv().await.unwrap().frame);
        assert_eq!(
            reply,
            json!({"requestId":"update","provider":"omp","update":null,
            "error":{"code":"permission_denied","message":DENIED.1}})
        );
    }
    assert!(broker.inner.slots.lock().unwrap().is_empty());
}

#[test]
fn provider_update_request_rejects_wire_argv_and_unrecognized_operation() {
    let mut request = message("omp", "check");
    assert!(matches!(
        decode(&request),
        Ok(Operation::Run(Action::Check))
    ));
    request["argv"] = json!(["/bin/sh"]);
    assert!(matches!(
        decode(&request),
        Err(RpcError("invalid_request", _))
    ));
    assert!(matches!(
        decode(&message("omp", "downgrade")),
        Err(RpcError("invalid_request", _))
    ));
}

#[cfg(unix)]
mod process_tests {
    use super::*;
    use std::{fs, os::unix::fs::PermissionsExt};

    const FAKE_OMP: &str = r#"#!/bin/sh
case "$*" in
  --version)
    printf 'probe\n' >> "$FIXTURE/version-probes"
    printf 'omp/%s\n' "$(cat "$FIXTURE/version")"
    exit 0 ;;
  refresh)
    : > "$FIXTURE/refreshed"
    echo '[]'
    exit 0 ;;
  'update --check'|update) ;;
  *) echo 'unexpected arguments' >&2; exit 90 ;;
esac
if IFS= read -r unexpected; then exit 91; fi
printf '%s\n' "$*" >> "$FIXTURE/operations"
case "$(cat "$FIXTURE/mode")" in
  external)
    printf '\033[33m%s is installed and kept up to date by Test Manager; update it from Test Manager.\033[0m\n' "$0"
    exit 0 ;;
  hold)
    sleep 30 &
    printf '%s %s\n' "$$" "$!" > "$FIXTURE/pids"
    printf 'Working\rStill working\n'
    wait ;;
  fail)
    n=0
    while [ "$n" -lt 48 ]; do printf 'progress %s\n' "$n"; n=$((n+1)); done
    printf '%0200d0123456789-extra\n' 0
    printf '\033[31m\033]0;hidden title\007failed\001: Bearer bad-token from %s and %s/private\033[0m\n' "$FAKE_SECRET" "$HOME"
    exit 1 ;;
  current)
    printf '\033[2mCurrent version: %s\033[0m\n' "$(cat "$FIXTURE/version")"
    printf '\033[32m✓ Already up to date\033[0m\n'
    exit 0 ;;
  available|install|fallback)
    printf 'Current version: %s\n' "$(cat "$FIXTURE/version")"
    printf 'New version available: \033[32mv2.0.0-canary.2\033[0m\n'
    if [ "$*" = update ]; then
      printf '2.0.0-canary.2\n' > "$FIXTURE/version"
      if [ "$(cat "$FIXTURE/mode")" = install ]; then printf '✓ Updated to 2.0.0-canary.2 at %s\n' "$0"; fi
    fi
    exit 0 ;;
esac
exit 92
"#;

    struct Fixture {
        root: tempfile::TempDir,
        app: Arc<AppState>,
        config: Value,
    }

    impl Fixture {
        async fn new(mode: &str) -> Self {
            let root = tempfile::tempdir().unwrap();
            let program = root.path().join("omp");
            fs::write(&program, FAKE_OMP).unwrap();
            fs::set_permissions(&program, fs::Permissions::from_mode(0o700)).unwrap();
            std::os::unix::fs::symlink(&program, root.path().join("alias-omp")).unwrap();
            fs::write(root.path().join("version"), "1.2.3\n").unwrap();
            fs::write(root.path().join("mode"), mode).unwrap();
            let app = AppState::new(
                root.path().join("daemon"),
                root.path().to_owned(),
                program.clone(),
            );
            app.config
                .initialize_with_overrides(&json!({}))
                .await
                .unwrap();
            let config = json!({"providerOverrides":{
                "omp": {
                    "enabled":true,
                    "command":[program,"--provider-launch-only"],
                    "env":{"FIXTURE":root.path(),"HOME":root.path().join("user"),"PATH":"/usr/bin:/bin","FAKE_SECRET":"secret-for-test"},
                    "options":{"catalogDiscovery":"manual","catalogRefreshCommand":[program,"refresh"]}
                },
                "inherited":{"extends":"omp","label":"Inherited"},
                "pinned":{"extends":"omp","label":"Pinned","command":[root.path().join("alias-omp")]},
                "opted-in":{"extends":"omp","label":"Opted in","command":[root.path().join("alias-omp")],"options":{"catalogDiscovery":"manual","toolUpdate":"self"}},
                "off":{"extends":"omp","label":"Updates off","options":{"catalogDiscovery":"manual","toolUpdate":"off"}},
                "disabled":{"extends":"omp","label":"Disabled provider","enabled":false}
            }});
            app.providers
                .apply_config(&config, &Value::Null)
                .await
                .unwrap();
            Self { root, app, config }
        }

        async fn rpc(&self, provider: &str, operation: &str) -> Value {
            let request = message(provider, operation);
            let (context, mut output) =
                RequestContext::attach_test_authenticated_owner(source(true, false, "owner"));
            self.app
                .dispatch(&context.for_request(request.clone()), &request)
                .await
                .unwrap();
            let reply = decode_reply(&output.recv().await.unwrap().frame);
            assert_eq!(reply["provider"], provider);
            reply
        }

        async fn result(&self, provider: &str, state: &str) -> Value {
            tokio::time::timeout(Duration::from_secs(3), async {
                loop {
                    let reply = self.rpc(provider, "status").await;
                    assert!(reply["error"].is_null(), "{reply}");
                    let update = reply["update"].clone();
                    if !matches!(update["state"].as_str(), Some("checking" | "updating")) {
                        assert_eq!(update["state"], state, "{update}");
                        return update;
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("provider update should finish")
        }

        async fn wait_for(&self, name: &str) -> String {
            let file = self.root.path().join(name);
            tokio::time::timeout(Duration::from_secs(3), async {
                loop {
                    if let Ok(value) = fs::read_to_string(&file)
                        && (name != "pids" || value.ends_with('\n'))
                    {
                        return value;
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("fixture should record activity")
        }

        fn mode(&self, mode: &str) {
            fs::write(self.root.path().join("mode"), mode).unwrap();
        }

        async fn close(self) {
            self.app.providers.shutdown().await.unwrap();
        }
    }

    #[tokio::test]
    async fn provider_update_check_current_and_available_without_startup_or_status_processes() {
        let fixture = Fixture::new("current").await;
        assert_eq!(
            fixture.rpc("omp", "status").await["update"],
            json!({
                "state":"unknown","installedVersion":null,"latestVersion":null,"checkedAt":null,
                "activeSessions":0,"detail":null,"log":[]
            })
        );
        assert!(!fixture.root.path().join("operations").exists());
        assert!(!fixture.root.path().join("version-probes").exists());
        assert_eq!(
            fixture.rpc("omp", "check").await["update"]["state"],
            "checking"
        );
        let current = fixture.result("omp", "current").await;
        assert_eq!(current["installedVersion"], "1.2.3");
        assert_eq!(current["log"], json!([]));
        chrono::DateTime::parse_from_rfc3339(current["checkedAt"].as_str().unwrap()).unwrap();
        fixture.mode("available");
        assert_eq!(
            fixture.rpc("omp", "check").await["update"]["state"],
            "checking"
        );
        let available = fixture.result("omp", "available").await;
        assert_eq!(available["installedVersion"], "1.2.3");
        assert_eq!(available["latestVersion"], "2.0.0-canary.2");
        assert_eq!(
            fixture.wait_for("operations").await,
            "update --check\nupdate --check\n"
        );
        fixture.close().await;
    }

    #[tokio::test]
    async fn provider_update_success_reprobes_refreshes_and_accepts_version_fallback() {
        for mode in ["install", "fallback"] {
            let fixture = Fixture::new(mode).await;
            assert_eq!(
                fixture.rpc("omp", "start").await["update"]["state"],
                "updating"
            );
            let updated = fixture.result("omp", "updated").await;
            assert_eq!(updated["installedVersion"], "2.0.0-canary.2");
            assert_eq!(fixture.wait_for("operations").await, "update\n");
            fixture.wait_for("refreshed").await;
            assert_eq!(fixture.wait_for("version-probes").await, "probe\nprobe\n");
            fixture.close().await;
        }
    }

    #[tokio::test]
    async fn provider_update_failure_keeps_versions_and_sanitizes_and_bounds_log() {
        let fixture = Fixture::new("available").await;
        fixture.rpc("omp", "check").await;
        fixture.result("omp", "available").await;
        fixture.mode("fail");
        fixture.rpc("omp", "start").await;
        let failed = fixture.result("omp", "failed").await;
        assert_eq!(failed["installedVersion"], "1.2.3");
        assert_eq!(failed["latestVersion"], "2.0.0-canary.2");
        let log = failed["log"].as_array().unwrap();
        assert_eq!(log.len(), 40);
        let details = failed["detail"].as_str().unwrap();
        assert!(details.starts_with("failed:"), "{failed}");
        for line in log
            .iter()
            .map(|value| value.as_str().unwrap())
            .chain([details])
        {
            assert!(line.chars().count() <= 200 && !line.chars().any(char::is_control));
            for hidden in [
                "secret-for-test",
                "bad-token",
                "hidden title",
                fixture.root.path().to_str().unwrap(),
            ] {
                assert!(!line.contains(hidden), "{line}");
            }
        }
        assert!(!fixture.root.path().join("refreshed").exists());
        fixture.close().await;
    }

    #[tokio::test]
    async fn provider_update_external_manager_message_carries_detail_not_a_log() {
        let fixture = Fixture::new("external").await;
        fixture.rpc("omp", "check").await;
        let external = fixture.result("omp", "external").await;
        assert_eq!(external["installedVersion"], "1.2.3");
        assert!(
            external["detail"]
                .as_str()
                .unwrap()
                .ends_with("; update it from Test Manager.")
        );
        assert_eq!(external["log"], json!([]));
        fixture.close().await;
    }

    fn running(pid: i32) -> bool {
        #[cfg(target_os = "linux")]
        if let Ok(stat) = fs::read_to_string(format!("/proc/{pid}/stat"))
            && stat
                .rsplit_once(") ")
                .is_some_and(|(_, rest)| rest.starts_with('Z'))
        {
            return false;
        }
        // The PID comes from the temp fixture and signal 0 never sends a signal.
        (unsafe { libc::kill(pid, 0) }) == 0
    }

    async fn stopped(pids: &str) {
        let pids: Vec<i32> = pids
            .split_whitespace()
            .map(|pid| pid.parse().unwrap())
            .collect();
        assert_eq!(pids.len(), 2);
        tokio::time::timeout(Duration::from_secs(2), async {
            while pids.iter().copied().any(running) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("both the updater and its child should stop");
    }

    #[tokio::test]
    async fn provider_update_shared_executable_is_exclusive_and_cancel_stops_its_tree() {
        let fixture = Fixture::new("hold").await;
        assert_eq!(
            fixture.rpc("omp", "check").await["update"]["state"],
            "checking"
        );
        assert_eq!(
            fixture.rpc("omp", "check").await["update"]["state"],
            "checking"
        );
        let pids = fixture.wait_for("pids").await;
        for provider in ["omp", "inherited", "opted-in"] {
            assert_eq!(
                fixture.rpc(provider, "start").await["error"]["code"],
                "busy"
            );
        }
        assert_eq!(
            fixture.rpc("inherited", "status").await["update"]["state"],
            "unknown"
        );
        assert_eq!(fixture.wait_for("operations").await, "update --check\n");
        let cancelled = fixture.rpc("omp", "cancel").await["update"].clone();
        assert_eq!(cancelled["state"], "failed");
        assert_eq!(cancelled["detail"], "Provider update cancelled");
        stopped(&pids).await;
        fixture.mode("current");
        fixture.rpc("opted-in", "check").await;
        fixture.result("opted-in", "current").await;
        fixture.close().await;
    }

    #[tokio::test]
    async fn provider_update_shutdown_stops_updater_tree() {
        let fixture = Fixture::new("hold").await;
        fixture.rpc("omp", "start").await;
        let pids = fixture.wait_for("pids").await;
        let progress = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let update = fixture.rpc("omp", "status").await["update"].clone();
                if update["detail"] == "Still working" {
                    break update;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(progress["log"], json!(["Working", "Still working"]));
        fixture.close().await;
        stopped(&pids).await;
    }

    #[tokio::test]
    async fn provider_update_snapshot_and_profile_options_gate_updates() {
        let fixture = Fixture::new("current").await;
        for (provider, supported) in [
            ("omp", true),
            ("inherited", true),
            ("pinned", false),
            ("opted-in", true),
            ("off", false),
            ("disabled", false),
            ("codex", false),
        ] {
            let entry = fixture
                .app
                .providers
                .catalog(provider, None, false)
                .await
                .unwrap();
            assert_eq!(
                entry.get("updateSupported"),
                supported.then_some(&Value::Bool(true)),
                "{entry}"
            );
            let reply = fixture.rpc(provider, "status").await;
            if supported {
                assert_eq!(reply["update"]["state"], "unknown");
            } else {
                assert_eq!(reply["error"]["code"], "unsupported");
            }
        }
        assert_eq!(
            fixture.rpc("no-such-provider", "status").await["error"]["code"],
            "unsupported"
        );
        let mut invalid = fixture.config.clone();
        invalid["providerOverrides"]["omp"]["options"]["toolUpdate"] = json!(true);
        assert!(
            fixture
                .app
                .providers
                .apply_config(&invalid, &Value::Null)
                .await
                .is_err()
        );
        assert!(
            fixture
                .app
                .providers
                .validate_options("omp", &json!({"toolUpdate":"off"}))
                .is_ok()
        );
        assert!(
            fixture
                .app
                .providers
                .validate_options("omp", &json!({"toolUpdate":"bad"}))
                .is_err()
        );
        fixture.close().await;
    }
}
