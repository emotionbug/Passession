use super::*;
#[cfg(unix)]
use std::time::Duration;

#[cfg(unix)]
async fn shell(home: &tempfile::TempDir, args: Vec<String>) -> Arc<Terminal> {
    let mut env = BTreeMap::new();
    env.insert("HOME".into(), home.path().to_string_lossy().into_owned());
    env.insert("PATH".into(), "/usr/bin:/bin".into());
    env.insert("SHELL".into(), "/bin/sh".into());
    let (changed, _) = broadcast::channel(8);
    Terminal::spawn(
        CreateTerminal {
            cwd: home.path().to_path_buf(),
            workspace_id: "wks_isolated".into(),
            name: None,
            command: Some("/bin/sh".into()),
            args,
            env,
            rows: 24,
            cols: 80,
        },
        "test-token".into(),
        changed,
    )
    .await
    .unwrap()
}

#[cfg(unix)]
#[tokio::test]
async fn failed_terminal_kill_keeps_live_record_without_notifying_directory() {
    let home = tempfile::tempdir().unwrap();
    let terminal = shell(&home, vec![]).await;
    let service = TerminalService::new(Weak::new());
    service
        .terminals
        .write()
        .unwrap()
        .insert(terminal.id.clone(), terminal.clone());
    let mut changed = service.changed.subscribe();
    let error = service
        .finish_kill(&terminal.id, Err(anyhow!("process did not stop")), false)
        .unwrap_err();
    assert_eq!(error.to_string(), "process did not stop");
    let still_live = service.live_for_workspace(&terminal.workspace_id);
    assert_eq!(still_live.len(), 1);
    assert_eq!(still_live[0]["id"], terminal.id);
    assert!(matches!(
        changed.try_recv(),
        Err(broadcast::error::TryRecvError::Empty)
    ));

    service.kill_with_policy(&terminal.id, false).await.unwrap();
    assert!(
        service
            .live_for_workspace(&terminal.workspace_id)
            .is_empty()
    );
    changed.try_recv().unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn real_pty_has_terminal_descriptors_and_drains_final_capture() {
    let home = tempfile::tempdir().unwrap();
    let terminal = shell(
        &home,
        vec![
            "-c".into(),
            r"test -t 0 && test -t 1 && printf '\033[31mPSESS_PTY_FINAL\033[0m\r\n'; exit 7".into(),
        ],
    )
    .await;
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(5), terminal.wait())
            .await
            .unwrap()
            .unwrap(),
        7
    );
    let (lines, total) = terminal.capture(None, None, true).await.unwrap();
    assert!(total >= 24);
    assert!(lines.iter().any(|line| line.contains("PSESS_PTY_FINAL")));
    assert!(!lines.iter().any(|line| line.contains('\x1b')));
    assert_eq!(terminal.info()["workspaceId"], "wks_isolated");
    terminal.terminate().await.unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn source_resize_claims_and_real_shell_completion() {
    let home = tempfile::tempdir().unwrap();
    let terminal = shell(&home, vec![]).await;
    terminal.resize("one", 31, 97, true).await.unwrap();
    terminal.resize("two", 20, 40, false).await.unwrap();
    let snapshot = terminal.snapshot(true).await.unwrap();
    assert_eq!(snapshot["rows"], 31);
    assert_eq!(snapshot["cols"], 97);
    terminal.resize("two", 22, 70, true).await.unwrap();
    let mut lifecycle = terminal.subscribe_lifecycle();
    terminal
        .input(b"stty size; printf '\\033]633;D;9\\007'\r")
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if matches!(
                lifecycle.recv().await.unwrap(),
                TerminalEvent::CommandFinished(Some(9))
            ) {
                break;
            }
        }
    })
    .await
    .unwrap();
    let (lines, _) = terminal.capture(None, None, true).await.unwrap();
    assert!(lines.iter().any(|line| line.trim() == "22 70"));
    terminal.input(b"exit\r").await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), terminal.wait())
        .await
        .unwrap()
        .unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn noisy_output_does_not_drop_command_lifecycle() {
    let home = tempfile::tempdir().unwrap();
    let terminal = shell(&home, vec![]).await;
    let mut lifecycle = terminal.subscribe_lifecycle();
    terminal.input(b"i=0; while [ $i -lt 6000 ]; do printf 'output-%s\\r\\n' $i; i=$((i+1)); done; printf '\\033]633;D;0\\007'\r").await.unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if matches!(
                lifecycle.recv().await.unwrap(),
                TerminalEvent::CommandFinished(Some(0))
            ) {
                break;
            }
        }
    })
    .await
    .unwrap();
    terminal.terminate().await.unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn blocked_input_does_not_prevent_owned_termination() {
    let home = tempfile::tempdir().unwrap();
    let terminal = shell(
        &home,
        vec!["-c".into(), "stty -echo -icanon; sleep 60".into()],
    )
    .await;
    let writer = terminal.clone();
    let task = tokio::spawn(async move { writer.input(&vec![b'x'; 1024 * 1024]).await });
    tokio::time::sleep(Duration::from_millis(50)).await;
    tokio::time::timeout(Duration::from_secs(5), terminal.terminate())
        .await
        .unwrap()
        .unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn attention_unknown_finished_and_interrupt_are_distinct() {
    let home = tempfile::tempdir().unwrap();
    let terminal = shell(&home, vec![]).await;
    assert!(terminal.info()["activity"].is_null());
    terminal.set_activity("working");
    terminal.set_activity("idle");
    assert_eq!(terminal.info()["activity"]["attentionReason"], "finished");
    assert!(!terminal.set_activity("idle"));
    terminal.set_activity("clear_attention");
    assert!(terminal.info()["activity"].get("attentionReason").is_none());
    terminal.set_activity("attention");
    assert_eq!(
        terminal.info()["activity"]["attentionReason"],
        "needs_input"
    );
    terminal.set_activity("working");
    terminal.input(&[3]).await.unwrap();
    assert!(terminal.info()["activity"].is_null());
    terminal.terminate().await.unwrap();
}

#[test]
fn binary_frames_keep_exact_five_opcode_layout() {
    for opcode in 1..=5 {
        let bytes = streams::frame(opcode, 255, b"payload");
        assert_eq!(&bytes[..2], &[opcode, 255]);
        assert_eq!(&bytes[2..], b"payload");
    }
}

#[cfg(unix)]
#[tokio::test]
async fn physical_source_slots_cannot_write_each_others_pty() {
    use crate::transport::OutboundFrame;
    use std::collections::HashSet;
    let home = tempfile::tempdir().unwrap();
    let terminal = shell(&home, vec![]).await;
    let service = TerminalService::new(Weak::new());
    service
        .terminals
        .write()
        .unwrap()
        .insert(terminal.id.clone(), terminal.clone());
    let permissions = Arc::new(RwLock::new(HashSet::from([
        "workspace.read".to_owned(),
        "workspace.write".to_owned(),
    ])));
    let (owner, mut frames) = RequestContext::attach(crate::transport::SourceConfig {
        id: "source-one".into(),
        session_id: "session".into(),
        client_id: "client-one".into(),
        capabilities: json!({"owned_subscriptions":true}),
        principal: json!({"kind":"owner"}),
        permissions: permissions.clone(),
        routed: false,
        app_version: None,
        cancel: tokio_util::sync::CancellationToken::new(),
    });
    let (other, _) = RequestContext::attach(crate::transport::SourceConfig {
        id: "source-two".into(),
        session_id: "session".into(),
        client_id: "client-two".into(),
        capabilities: json!({"owned_subscriptions":true}),
        principal: json!({"kind":"owner"}),
        permissions,
        routed: false,
        app_version: None,
        cancel: tokio_util::sync::CancellationToken::new(),
    });
    let message = json!({"type":"subscribe_terminal_request","terminalId":terminal.id,"requestId":"owned-subscribe"});
    let request = owner.for_request(message.clone());
    streams::subscribe(&service, &request, &message)
        .await
        .unwrap();
    let first = frames.recv().await.unwrap();
    let slot = match &first.frame {
        OutboundFrame::Text(text) => {
            serde_json::from_str::<Value>(text).unwrap()["message"]["payload"]["slot"]
                .as_u64()
                .unwrap() as u8
        }
        _ => panic!("subscription acknowledgement must precede binary state"),
    };
    let second = frames.recv().await.unwrap();
    assert!(matches!(&second.frame,OutboundFrame::Binary(bytes) if bytes[0]==4 && bytes[1]==slot));
    service
        .handle_binary(
            &other,
            &streams::frame(2, slot, b"printf 'FOREIGN_SOURCE_EXECUTED\\n'\r"),
        )
        .await
        .unwrap();
    let mut lifecycle = terminal.subscribe_lifecycle();
    service
        .handle_binary(
            &owner,
            &streams::frame(
                2,
                slot,
                b"printf 'OWNED_SOURCE_EXECUTED\\n'; printf '\\033]633;D;0\\007'\r",
            ),
        )
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if matches!(
                lifecycle.recv().await.unwrap(),
                TerminalEvent::CommandFinished(Some(0))
            ) {
                break;
            }
        }
    })
    .await
    .unwrap();
    let (lines, _) = terminal.capture(None, None, true).await.unwrap();
    assert!(
        lines
            .iter()
            .any(|line| line.contains("OWNED_SOURCE_EXECUTED"))
    );
    assert!(
        !lines
            .iter()
            .any(|line| line.contains("FOREIGN_SOURCE_EXECUTED"))
    );
    terminal.terminate().await.unwrap();
    owner.cancellation().cancel();
    other.cancellation().cancel();
}

#[cfg(unix)]
#[tokio::test]
async fn an_output_flood_waits_for_a_slow_socket_instead_of_disconnecting_it() {
    use crate::transport::OutboundFrame;
    use std::collections::HashSet;
    let home = tempfile::tempdir().unwrap();
    // Enough output to fill the scrollback, so each snapshot is several MB.
    let terminal = shell(
        &home,
        vec![
            "-c".into(),
            "sleep 0.3; yes 0123456789abcdef | head -c 12000000".into(),
        ],
    )
    .await;
    let service = TerminalService::new(Weak::new());
    service
        .terminals
        .write()
        .unwrap()
        .insert(terminal.id.clone(), terminal.clone());
    let (source, mut frames) = RequestContext::attach(crate::transport::SourceConfig {
        id: "slow-link".into(),
        session_id: "session".into(),
        client_id: "client".into(),
        capabilities: json!({"owned_subscriptions":true}),
        principal: json!({"kind":"owner"}),
        permissions: Arc::new(RwLock::new(HashSet::from(["workspace.read".to_owned()]))),
        routed: false,
        app_version: None,
        cancel: tokio_util::sync::CancellationToken::new(),
    });
    let message =
        json!({"type":"subscribe_terminal_request","terminalId":terminal.id,"requestId":"flood"});
    streams::subscribe(&service, &source.for_request(message.clone()), &message)
        .await
        .unwrap();
    // A slow socket: the writer keeps each batch reserved until the link has taken all of it.
    let (mut batch, mut peak, mut exited) = (Vec::new(), 0, false);
    let finished = tokio::time::timeout(Duration::from_secs(120), async {
        while !exited && source.is_live() {
            match tokio::time::timeout(Duration::from_millis(50), frames.recv()).await {
                Ok(Some(frame)) => {
                    exited = matches!(&frame.frame, OutboundFrame::Text(text) if text.contains("terminal_stream_exit"));
                    batch.push(frame);
                    peak = peak.max(source.buffered_amount());
                }
                Ok(None) => break,
                Err(_) => batch.clear(),
            }
        }
    })
    .await;
    assert!(
        source.is_live(),
        "the client was disconnected ({peak} bytes queued)"
    );
    assert!(finished.is_ok(), "the stream never finished");
    assert!(exited, "the stream ended without its exit event");
    assert!(peak < 32 * 1024 * 1024, "{peak} bytes queued");
    source.cancellation().cancel();
}

#[cfg(unix)]
#[tokio::test]
async fn reattach_uses_the_observers_slot_and_refreshes_after_resize_and_output() {
    use psess_protocol::binary_frames::{
        TerminalOpcode, decode_terminal_frame, decode_terminal_snapshot,
    };
    let home = tempfile::tempdir().unwrap();
    let terminal = shell(
        &home,
        vec![
            "-c".into(),
            r#"printf before; read answer; printf 'after:%s' "$answer""#.into(),
        ],
    )
    .await;
    let mode = streams::RestoreMode::AnsiSnapshot;
    let snapshot = |slot| {
        let terminal = terminal.clone();
        async move {
            let restore = terminal.restore_frame(mode, slot).await.unwrap();
            let frame = decode_terminal_frame(&restore.bytes).unwrap();
            assert_eq!(frame.slot, slot);
            assert_eq!(frame.opcode, TerminalOpcode::Snapshot);
            decode_terminal_snapshot(frame.payload).unwrap()
        }
    };
    tokio::time::timeout(Duration::from_secs(5), async {
        let mut changes = terminal.subscribe();
        loop {
            if snapshot(1).await["ansi"]
                .as_str()
                .unwrap()
                .contains("before")
            {
                break;
            }
            changes.recv().await.unwrap();
        }
        let before = snapshot(255).await;
        assert_eq!(before["cols"], 80);
        terminal.resize("owner", 10, 32, true).await.unwrap();
        let resized = snapshot(2).await;
        assert_eq!(resized["cols"], 32);
        assert_eq!(resized["rows"], 10);
        terminal.input(b"ready\r").await.unwrap();
        terminal.wait().await.unwrap();
        let after = snapshot(1).await;
        assert!(after["ansi"].as_str().unwrap().contains("after:ready"));
        let bare = terminal
            .restore_frame(
                streams::RestoreMode::BareAnsi {
                    history: screen::HISTORY_LINES,
                },
                255,
            )
            .await
            .unwrap();
        let frame = decode_terminal_frame(&bare.bytes).unwrap();
        assert_eq!(frame.slot, 255);
        assert_eq!(frame.opcode, TerminalOpcode::Restore);
        assert_eq!(frame.payload, after["ansi"].as_str().unwrap().as_bytes());
    })
    .await
    .unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn update_without_claim_does_not_take_terminal_size() {
    let home = tempfile::tempdir().unwrap();
    let terminal = shell(&home, vec![]).await;
    terminal.resize("observer", 10, 20, false).await.unwrap();
    let snapshot = terminal.snapshot(false).await.unwrap();
    assert_eq!(snapshot["rows"], 24);
    assert_eq!(snapshot["cols"], 80);
    terminal.resize("owner", 30, 90, true).await.unwrap();
    terminal.release_size("owner");
    terminal.resize("observer", 10, 20, false).await.unwrap();
    assert_eq!(terminal.snapshot(false).await.unwrap()["cols"], 90);
    terminal.terminate().await.unwrap();
}

#[cfg(unix)]
async fn script_workspace(config: Value) -> (tempfile::TempDir, Arc<AppState>, String) {
    use crate::projects::store;

    let root = tempfile::tempdir().unwrap();
    let cwd = root.path().join("workspace");
    let home = root.path().join("home");
    tokio::fs::create_dir(&cwd).await.unwrap();
    tokio::fs::write(cwd.join("psess.json"), config.to_string())
        .await
        .unwrap();
    let workspace_id = "wks_scripts".to_owned();
    let store = store::Store::load(&home).await.unwrap();
    store
        .upsert_project(
            store::create_project(json!({
                "projectId":"prj_scripts", "rootPath":cwd, "kind":"non_git",
                "displayName":"Scripts", "createdAt":"2026-01-01T00:00:00.000Z",
                "updatedAt":"2026-01-01T00:00:00.000Z"
            }))
            .unwrap(),
        )
        .await
        .unwrap();
    store
        .upsert_workspace(
            store::create_workspace(json!({
                "workspaceId":workspace_id, "projectId":"prj_scripts", "cwd":cwd,
                "kind":"directory", "displayName":"Scripts",
                "createdAt":"2026-01-01T00:00:00.000Z",
                "updatedAt":"2026-01-01T00:00:00.000Z"
            }))
            .unwrap(),
        )
        .await
        .unwrap();
    let app = AppState::new(home, root.path().into(), std::env::current_exe().unwrap());
    app.config.initialize().await.unwrap();
    app.projects.initialize().await.unwrap();
    // Deliberately use a shell without OSC completion integration.
    app.terminals.register_workspace_env(
        &workspace_id,
        BTreeMap::from([
            ("SHELL".into(), "/bin/sh".into()),
            ("HOME".into(), root.path().to_string_lossy().into_owned()),
            ("PATH".into(), "/usr/bin:/bin".into()),
        ]),
    );
    (root, app, workspace_id)
}

#[cfg(unix)]
#[tokio::test]
async fn workspace_terminal_cleanup_continues_after_a_missing_script_terminal() {
    let (root, app, id) = script_workspace(json!({"scripts": {
        "build": {"command":"while :; do sleep 1; done","type":"script"}
    }}))
    .await;
    let script = app.terminals.script_start(&id, "build").await.unwrap();
    let script_id = script["terminalId"].as_str().unwrap();
    let script_terminal = app.terminals.get(script_id).await.unwrap();
    let terminal = app
        .terminals
        .create(CreateTerminal {
            cwd: root.path().join("workspace"),
            workspace_id: id.clone(),
            name: None,
            command: None,
            args: Vec::new(),
            env: BTreeMap::new(),
            rows: 24,
            cols: 80,
        })
        .await
        .unwrap();

    app.terminals.terminals.write().unwrap().remove(script_id);
    let cleanup = app.terminals.kill_workspace(&id).await;
    let forgotten = app.terminals.get(&terminal.id).await.is_err();
    script_terminal.terminate().await.unwrap();
    app.terminals.shutdown().await.unwrap();

    assert!(
        cleanup
            .unwrap_err()
            .to_string()
            .contains("no longer available")
    );
    assert!(forgotten);
}

#[cfg(unix)]
async fn subscribe_to_finished_script(
    service: &TerminalService,
    terminal_id: &str,
    expected_ansi: Option<&str>,
) {
    use crate::transport::OutboundFrame;
    use std::collections::HashSet;

    let (context, mut frames) = RequestContext::attach(crate::transport::SourceConfig {
        id: "finished-log-reader".into(),
        session_id: "finished-log-session".into(),
        client_id: "finished-log-client".into(),
        capabilities: json!({"owned_subscriptions":true,"terminal_reflowable_snapshot":true}),
        principal: json!({"kind":"owner"}),
        permissions: Arc::new(RwLock::new(HashSet::from(["workspace.read".to_owned()]))),
        routed: false,
        app_version: None,
        cancel: tokio_util::sync::CancellationToken::new(),
    });
    let mut message = json!({
        "type":"subscribe_terminal_request", "terminalId":terminal_id,
        "requestId":"finished-log"
    });
    if expected_ansi.is_some() {
        message["preferAnsiSnapshot"] = json!(true);
    }
    let request = context.for_request(message.clone());
    service.handle(&request, &message).await.unwrap();
    let result = tokio::time::timeout(Duration::from_secs(5), async {
        let mut restored = false;
        let mut acknowledged = false;
        loop {
            match &frames.recv().await.unwrap().frame {
                OutboundFrame::Text(text) => {
                    let value: Value = serde_json::from_str(text).unwrap();
                    let message = &value["message"];
                    match message["type"].as_str() {
                        Some("subscribe_terminal_response") => {
                            assert!(message["payload"]["error"].is_null());
                            acknowledged = true;
                        }
                        Some("terminal_stream_exit") => {
                            assert!(acknowledged && restored);
                            assert!(message["payload"]["error"].is_null(), "{message}");
                            break;
                        }
                        _ => {}
                    }
                }
                OutboundFrame::Binary(bytes) => {
                    assert!(acknowledged);
                    if bytes[0] == 4 {
                        let state =
                            psess_protocol::binary_frames::decode_terminal_snapshot(&bytes[2..])
                                .unwrap();
                        if let Some(expected) = expected_ansi {
                            let ansi = state["ansi"].as_str().unwrap();
                            assert!(ansi.contains("script-log-1\r\n"));
                            assert!(ansi.contains(expected));
                            assert_eq!(state["grid"], json!([]));
                            assert_eq!(state["scrollback"], json!([]));
                        } else {
                            assert!(state.get("ansi").is_none());
                            assert!(state["grid"][0][0]["char"].is_string());
                            assert!(state["gridWrapped"].is_array());
                        }
                        restored = true;
                    }
                }
                _ => {}
            }
        }
    })
    .await;
    context.cancellation().cancel();
    result.expect("finished script must restore logs and report stream exit");
}

#[cfg(unix)]
#[tokio::test]
async fn configured_script_exit_tracks_process_and_retains_logs() {
    let (root, app, workspace_id) = script_workspace(json!({})).await;
    let cwd = root.path().join("workspace");
    let mut previous_terminal: Option<String> = None;
    for expected_code in [0, 7] {
        let command = format!(
            "test -t 0 && test -t 1 || exit 99\n\
             printf '\\033]633;D;91\\007'\n\
             printf 'READY\\n'\n\
             while [ ! -f release-{expected_code} ]; do sleep 0.01; done\n\
             i=1; while [ \"$i\" -le 240 ]; do printf 'script-log-%s\\n' \"$i\"; i=$((i+1)); done\n\
             printf 'FINAL-{expected_code}\\n'\n{}",
            if expected_code == 0 { "true" } else { "exit 7" },
        );
        tokio::fs::write(
            cwd.join("psess.json"),
            json!({"scripts":{"build":{"command":command,"type":"script"}}}).to_string(),
        )
        .await
        .unwrap();
        let launched = app
            .terminals
            .script_start(&workspace_id, "build")
            .await
            .unwrap();
        let terminal_id = launched["terminalId"].as_str().unwrap();
        let terminal = app.terminals.get(terminal_id).await.unwrap();
        if let Some(previous) = previous_terminal.take() {
            assert_ne!(terminal_id, previous);
            assert!(app.terminals.get(&previous).await.is_err());
        }
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let (lines, _) = terminal.capture(None, None, true).await.unwrap();
                if lines.iter().any(|line| line.trim() == "READY") {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        let running = app.terminals.script_list(&workspace_id).await.unwrap();
        assert_eq!(running[0]["lifecycle"], "running");
        assert!(running[0]["exitCode"].is_null());
        assert!(
            app.terminals
                .script_start(&workspace_id, "build")
                .await
                .is_err()
        );
        tokio::fs::write(cwd.join(format!("release-{expected_code}")), b"")
            .await
            .unwrap();
        let stopped = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let scripts = app.terminals.script_list(&workspace_id).await.unwrap();
                if scripts[0]["lifecycle"] == "stopped" {
                    break scripts[0].clone();
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("script must finish without interactive-shell completion hooks");
        assert_eq!(stopped["exitCode"], expected_code);
        assert_eq!(stopped["terminalId"], terminal_id);
        assert_eq!(terminal.wait().await.unwrap(), expected_code);
        assert!(
            app.terminals
                .list(Some(&workspace_id), None)
                .await
                .is_empty()
        );
        let retained = app.terminals.get(terminal_id).await.unwrap();
        let (lines, _) = retained.capture(None, None, true).await.unwrap();
        for line in 1..=240 {
            assert!(
                lines
                    .iter()
                    .any(|text| text.trim() == format!("script-log-{line}"))
            );
        }
        assert!(
            lines
                .iter()
                .any(|line| line.trim() == format!("FINAL-{expected_code}"))
        );
        subscribe_to_finished_script(
            &app.terminals,
            terminal_id,
            Some(&format!("FINAL-{expected_code}")),
        )
        .await;
        previous_terminal = Some(terminal_id.to_owned());
    }
    app.terminals.kill_workspace(&workspace_id).await.unwrap();
    assert!(
        app.terminals
            .get(&previous_terminal.unwrap())
            .await
            .is_err()
    );
    app.terminals.shutdown().await.unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn configured_service_exit_and_stop_release_routes_but_retain_logs() {
    let (root, app, workspace_id) = script_workspace(json!({
        "scripts":{"web":{
            "type":"service",
            "command":"printf 'SERVICE_LOG\\n'; while [ ! -f release ]; do sleep 0.01; done; exit 7"
        }}
    }))
    .await;
    for stop_requested in [false, true] {
        let launched = app
            .terminals
            .script_start(&workspace_id, "web")
            .await
            .unwrap();
        let terminal_id = launched["terminalId"].as_str().unwrap();
        let hostname = launched["hostname"].as_str().unwrap();
        let terminal = app.terminals.get(terminal_id).await.unwrap();
        assert_eq!(launched["lifecycle"], "running");
        assert!(launched["health"].is_null());
        assert!(app.terminals.scripts.route(hostname).is_some());
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let (lines, _) = terminal.capture(None, None, true).await.unwrap();
                if lines.iter().any(|line| line.trim() == "SERVICE_LOG") {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        if stop_requested {
            app.terminals
                .script_stop(&workspace_id, "web")
                .await
                .unwrap();
        } else {
            tokio::fs::write(root.path().join("workspace/release"), b"")
                .await
                .unwrap();
        }
        let stopped = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let scripts = app.terminals.script_list(&workspace_id).await.unwrap();
                if scripts[0]["lifecycle"] == "stopped" {
                    break scripts[0].clone();
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        let code = terminal.wait().await.unwrap();
        assert_eq!(stopped["exitCode"], code);
        if !stop_requested {
            assert_eq!(code, 7);
            tokio::fs::remove_file(root.path().join("workspace/release"))
                .await
                .unwrap();
        }
        assert!(stopped["health"].is_null());
        assert!(app.terminals.scripts.route(hostname).is_none());
        let retained = app.terminals.get(terminal_id).await.unwrap();
        let (lines, _) = retained.capture(None, None, true).await.unwrap();
        assert!(lines.iter().any(|line| line.trim() == "SERVICE_LOG"));
        subscribe_to_finished_script(&app.terminals, terminal_id, None).await;
    }
    let scripts = app.terminals.script_list(&workspace_id).await.unwrap();
    let terminal_id = scripts[0]["terminalId"].as_str().unwrap();
    app.terminals.remove_workspace_runtime(&workspace_id);
    assert!(app.terminals.get(terminal_id).await.is_err());
    app.terminals.shutdown().await.unwrap();
}
