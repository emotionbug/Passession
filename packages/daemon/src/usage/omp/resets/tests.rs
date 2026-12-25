use super::*;
use crate::transport::{OutboundFrame, SourceConfig};
use std::sync::{Arc, RwLock};

async fn rpc(app: &AppState, interactive: bool, mut message: Value) -> Value {
    let config = SourceConfig {
        id: "settings".into(),
        session_id: "session".into(),
        client_id: "client".into(),
        capabilities: json!({"owned_subscriptions":true}),
        principal: json!({"kind":"owner","id":"owner"}),
        permissions: Arc::new(RwLock::new(["daemon.manage".to_owned()].into())),
        routed: false,
        app_version: None,
        cancel: CancellationToken::new(),
    };
    let (source, mut output) = if interactive {
        RequestContext::attach_test_interactive_owner(config)
    } else {
        RequestContext::attach(config)
    };
    message["requestId"] = json!("policy");
    let request = source.for_request(message);
    app.dispatch(&request, request.request().unwrap())
        .await
        .unwrap();
    let reply = output.try_recv().unwrap();
    let OutboundFrame::Text(text) = &reply.frame else {
        panic!("Expected a text reply");
    };
    let mut envelope: Value = serde_json::from_str(text).unwrap();
    let response = envelope["message"].take();
    assert_eq!(response["payload"]["requestId"], "policy");
    response
}

#[tokio::test]
async fn only_interactive_owners_can_change_enabled_omp_profiles() {
    let root = tempfile::tempdir().unwrap();
    let app = AppState::new(
        root.path().join("daemon"),
        root.path().into(),
        root.path().join("psess"),
    );
    app.providers
        .apply_config(
            &json!({"providerOverrides":{"omp":{"enabled":false}}}),
            &Value::Null,
        )
        .await
        .unwrap();
    let list = json!({"type":"usage.omp_resets.get.request"});
    let change = json!({"type":"usage.omp_resets.set.request","providerId":"omp","key":"codexResets.autoRedeem5h","value":"yes"});
    for message in [&list, &change] {
        assert_eq!(
            rpc(&app, false, message.clone()).await["payload"]["code"],
            "permission_denied"
        );
    }
    assert_eq!(
        rpc(&app, true, list).await["payload"]["providers"],
        json!([])
    );
    for id in ["omp", "pi", "unknown"] {
        let mut message = change.clone();
        message["providerId"] = json!(id);
        assert_eq!(
            rpc(&app, true, message).await["payload"]["error"],
            UNAVAILABLE
        );
    }
}

#[cfg(unix)]
#[tokio::test]
async fn reads_only_supported_values_and_saves_one_verified_profile_setting() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().canonicalize().unwrap();
    let app = AppState::new(home.join("daemon"), home.clone(), home.join("psess"));
    let script = home.join("omp.sh");
    std::fs::write(&script, r#"
set -eu
[ "$PWD" = "$PROFILE_HOME" ]
[ "${PSESS_NODE_ENV-unset}" = unset ]
printf '%s\n' "$*" >> calls
case "$*" in
  '--profile work config list --json')
    if [ -e failed ]; then echo private-error >&2; exit 1; fi
    echo '{"codexResets.autoRedeem5h":{"value":"unset","description":"private"},"codexResets.expirySalvage":{"value":false},"claudeResets.keepCredits":{"value":2},"claudeResets.minBlockedMinutes":{"value":1.5},"claudeResets.autoRedeemFable":{"value":"no"},"claudeResets.autoRedeemWeekly":{"value":"private"},"codexResets.extra":{"value":"private"},"auth":{"value":"private"}}' ;;
  '--profile work config set codexResets.autoRedeem5h no --json')
    echo '{"key":"codexResets.autoRedeem5h","value":"no","overriddenBy":"private"}' ;;
  '--profile work config set codexResets.expirySalvage false --json')
    echo '{"key":"codexResets.expirySalvage","value":false}' ;;
  '--profile work config set claudeResets.minBlockedMinutes 0.5 --json')
    echo '{"key":"claudeResets.minBlockedMinutes","value":0.5}' ;;
  *) echo '{"key":"codexResets.autoRedeem5h","value":"yes","detail":"private"}' ;;
esac
"#).unwrap();
    let config = json!({"providerOverrides":{"omp":{"enabled":true,
        "command":["/bin/sh",script,"--profile","work","--mode=rpc-ui"],
        "env":{"PROFILE_HOME":home,"PSESS_NODE_ENV":"internal"},"options":{"catalogDiscovery":"manual"}
    }}});
    app.providers
        .apply_config(&config, &Value::Null)
        .await
        .unwrap();
    let list = json!({"type":"usage.omp_resets.get.request"});
    let result = rpc(&app, true, list.clone()).await;
    assert_eq!(
        result["payload"]["providers"],
        json!([{"providerId":"omp","settings":{
            "codexResets.autoRedeem5h":"unset","codexResets.expirySalvage":false,
            "claudeResets.keepCredits":2,"claudeResets.minBlockedMinutes":1.5,"claudeResets.autoRedeemFable":"no"
        }}])
    );
    let write = |key: &str, value: Value| json!({"type":"usage.omp_resets.set.request","providerId":"omp","key":key,"value":value});
    for (key, value) in [
        ("codexResets.autoRedeem5h", json!(true)),
        ("claudeResets.expirySalvage", json!(true)),
        ("claudeResets.keepCredits", json!(1.25)),
        ("codexResets.salvageHorizonHours", json!(-1)),
        ("codexResets.keepCredits", json!(2147483648u64)),
        ("auth", json!("yes")),
    ] {
        assert_eq!(
            rpc(&app, true, write(key, value)).await["payload"]["error"],
            INVALID
        );
    }
    assert_eq!(
        std::fs::read_to_string(home.join("calls")).unwrap(),
        "--profile work config list --json\n"
    );
    for (key, value, overridden) in [
        ("codexResets.autoRedeem5h", json!("no"), true),
        ("codexResets.expirySalvage", json!(false), false),
        ("claudeResets.minBlockedMinutes", json!(0.5), false),
    ] {
        assert_eq!(
            rpc(&app, true, write(key, value.clone())).await["payload"],
            json!({"requestId":"policy","providerId":"omp","key":key,"value":value,"overridden":overridden})
        );
    }
    let mismatch = rpc(
        &app,
        true,
        write("codexResets.autoRedeem5h", json!("unset")),
    )
    .await;
    assert_eq!(mismatch["payload"]["error"], UNCONFIRMED);
    std::fs::write(home.join("failed"), "").unwrap();
    let failure = rpc(&app, true, list).await;
    let profile = &failure["payload"]["providers"][0];
    assert_eq!(profile["settings"], json!({}));
    assert!(profile["error"].is_string());
    assert!(!failure.to_string().contains("private"));
}
