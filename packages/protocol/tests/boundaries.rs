use psess_protocol::{
    MAX_SAFE_INTEGER, binary_frames::*, helpers::*, providers::*, routing::*, timeline::*, wire::*,
};
use serde_json::{Value, json};

#[test]
fn cancel_agent_accepts_legacy_and_observed_turns_but_rejects_malformed_fences() {
    for (fields, valid) in [
        (json!({}), true),
        (json!({"expectedTurnId":"a"}), true),
        (
            json!({"expectedTurnId":null,"expectedMessageId":"sending"}),
            true,
        ),
        (json!({"expectedTurnId":""}), false),
        (json!({"expectedTurnId":false}), false),
        (json!({"expectedMessageId":null}), false),
        (json!({"expectedMessageId":""}), false),
    ] {
        let mut request = json!({"type":"cancel_agent_request","agentId":"agent"});
        request
            .as_object_mut()
            .unwrap()
            .extend(fields.as_object().unwrap().clone());
        assert_eq!(
            validate_session(&request, Direction::Inbound).is_ok(),
            valid
        );
        let ws = serde_json::to_vec(&json!({"type":"session","message":request})).unwrap();
        assert_eq!(parse_envelope(&ws, Direction::Inbound).is_ok(), valid);
    }
}

#[test]
fn omp_paste_optional_threshold_and_upload_marker_survive_both_envelopes() {
    let check = |message: Value, direction, valid| {
        let parsed = SessionMessage::parse(message.clone(), direction);
        let bytes = serde_json::to_vec(&json!({"type":"session","message":message})).unwrap();
        let envelope = parse_envelope(&bytes, direction);
        if valid {
            assert_eq!(parsed.unwrap().into_value(), message);
            let Envelope::Session { message: decoded } = envelope.unwrap() else {
                panic!("expected a session message");
            };
            assert_eq!(decoded.into_value(), message);
        } else {
            assert!(parsed.is_err() && envelope.is_err(), "{message}");
        }
    };
    let mut settings = json!({"type":"list_provider_features_response","payload":{
        "provider":"custom-omp","features":[],"requestId":"r","fetchedAt":"now"
    }});
    check(settings.clone(), Direction::Outbound, true);
    for (value, valid) in [
        (json!(0), true),
        (json!(100), true),
        (json!(-1), false),
        (json!("2000"), false),
        (json!(0.5), false),
    ] {
        settings["payload"]["ompPasteAutoFileThreshold"] = value;
        check(settings.clone(), Direction::Outbound, valid);
    }
    let config = json!({"provider":"omp","cwd":"/work"});
    let mut file = json!({"type":"uploaded_file","id":"upload-id","fileName":"paste.md",
        "path":"/uploads/paste.md","mimeType":"text/plain","size":42});
    for (marker, valid) in [
        (None, true),
        (Some(json!(true)), true),
        (Some(json!("true")), false),
    ] {
        if let Some(value) = marker {
            file["ompPaste"] = value;
        }
        check(
            json!({"type":"agent.create.request","requestId":"r","config":config,
            "attachments":[file]}),
            Direction::Inbound,
            valid,
        );
        check(
            json!({"type":"workspace.create.request","requestId":"r",
            "source":{"kind":"directory","path":"/work"},
            "agent":{"config":config,"attachments":[file]}}),
            Direction::Inbound,
            valid,
        );
        check(
            json!({"type":"file.upload.response","payload":{
            "requestId":"r","file":file,"error":null}}),
            Direction::Outbound,
            valid,
        );
    }
}

#[test]
fn usage_quota_scope_is_optional_and_preserved_in_both_envelopes() {
    let mut update = json!({"type":"usage.list_reports.update","payload":{
        "requestId":"r","report":{"id":"omp:a","account":{},"sourceId":"omp",
        "sourceLabel":"OMP","fetchedAt":"2026-01-01T00:00:00Z",
        "report":{"status":"available","windows":[]}}
    }});
    assert_update_roundtrip(&update, Direction::Outbound, Some("r"));
    update["payload"]["report"]["quotaScope"] = json!("shared-store");
    assert_update_roundtrip(&update, Direction::Outbound, Some("r"));
    update["payload"]["report"]["quotaScope"] = json!(123);
    assert_update_rejected(&update, Direction::Outbound);
}

#[test]
fn omp_reset_settings_preserve_partial_profiles_without_inserting_defaults() {
    for features in [json!({}), json!({"ompResetSettings":true})] {
        let info = json!({"type":"status","payload":{"status":"server_info","features":features}});
        assert_update_roundtrip(&info, Direction::Outbound, None);
    }
    let request = json!({"type":"usage.omp_resets.get.request","requestId":"r"});
    assert_update_roundtrip(&request, Direction::Inbound, Some("r"));
    let mut response = json!({"type":"usage.omp_resets.get.response","payload":{
        "requestId":"r","providers":[
            {"providerId":"work-omp","settings":{
                "codexResets.autoRedeem5h":"unset","codexResets.expirySalvage":false,
                "claudeResets.keepCredits":2147483648_u64,"claudeResets.minBlockedMinutes":2147483648.5
            }},
            {"providerId":"omp","settings":{},"error":"Unavailable"}
        ]
    }});
    assert_update_roundtrip(&response, Direction::Outbound, Some("r"));
    for settings in [
        json!({"claudeResets.expirySalvage":true}),
        json!({"codexResets.autoRedeem5h":true}),
        json!({"claudeResets.keepCredits":1.5}),
        json!({"codexResets.salvageHorizonHours":-1}),
    ] {
        response["payload"]["providers"][0]["settings"] = settings;
        assert_update_rejected(&response, Direction::Outbound);
    }
    response["payload"]["providers"][0]["settings"] = json!({});
    response["payload"]["providers"][1]["settings"] = json!({"claudeResets.autoRedeemFable":"yes"});
    assert_update_rejected(&response, Direction::Outbound);
}

#[test]
fn omp_reset_settings_validate_each_write_and_acknowledgement_by_key() {
    for (key, value, valid) in [
        ("codexResets.autoRedeem5h", json!("unset"), true),
        ("codexResets.autoRedeemWeekly", json!("no"), true),
        ("claudeResets.autoRedeem5h", json!("yes"), true),
        ("claudeResets.autoRedeemWeekly", json!("unset"), true),
        ("claudeResets.autoRedeemFable", json!("no"), true),
        ("codexResets.expirySalvage", json!(false), true),
        ("codexResets.keepCredits", json!(0), true),
        ("claudeResets.keepCredits", json!(2147483647), true),
        ("codexResets.minBlockedMinutes", json!(0.5), true),
        ("claudeResets.minBlockedMinutes", json!(0), true),
        ("codexResets.salvageHorizonHours", json!(1.25), true),
        ("claudeResets.salvageHorizonHours", json!(2147483647), true),
        ("codexResets.autoRedeemFable", json!("yes"), false),
        ("claudeResets.expirySalvage", json!(true), false),
        ("codexResets.expirySalvage", json!("yes"), false),
        ("claudeResets.autoRedeemFable", json!(true), false),
        ("codexResets.autoRedeemWeekly", json!("always"), false),
        ("codexResets.keepCredits", json!(0.5), false),
        ("claudeResets.keepCredits", json!(2147483648_u64), false),
        ("codexResets.minBlockedMinutes", json!(-0.25), false),
        (
            "claudeResets.salvageHorizonHours",
            json!(2147483647.5),
            false,
        ),
    ] {
        let request = json!({"type":"usage.omp_resets.set.request","requestId":"r",
            "providerId":"work-omp","key":key,"value":value});
        let response = json!({"type":"usage.omp_resets.set.response","payload":{
            "requestId":"r","providerId":"work-omp","key":key,"value":value,"overridden":true
        }});
        if valid {
            assert_update_roundtrip(&request, Direction::Inbound, Some("r"));
            assert_update_roundtrip(&response, Direction::Outbound, Some("r"));
        } else {
            assert_update_rejected(&request, Direction::Inbound);
            assert_update_rejected(&response, Direction::Outbound);
        }
    }
    let invalid = json!({"type":"usage.omp_resets.set.request","requestId":"r",
        "providerId":"","key":"codexResets.keepCredits","value":1});
    assert_update_rejected(&invalid, Direction::Inbound);
    let incomplete = json!({"type":"usage.omp_resets.set.response","payload":{
        "requestId":"r","providerId":"omp","key":"codexResets.keepCredits","value":1
    }});
    assert_update_rejected(&incomplete, Direction::Outbound);
}

#[test]
fn peer_file_requests_preserve_attachment_uploads_and_reject_ambiguous_destinations() {
    let check = |message: &Value, direction, valid| {
        assert_eq!(
            validate_session(message, direction).is_ok(),
            valid,
            "{message}"
        );
        let frame = serde_json::to_vec(&json!({"type":"session","message":message})).unwrap();
        assert_eq!(
            parse_envelope(&frame, direction).is_ok(),
            valid,
            "{message}"
        );
    };
    let mut upload = json!({"type":"file.upload.request","requestId":"u","size":0,
        "fileName":"a.bin","mimeType":"application/octet-stream","modifiedAt":""});
    check(&upload, Direction::Inbound, true);
    upload["peerTarget"] = json!({"cwd":"/work","path":"a.bin","overwrite":false});
    check(&upload, Direction::Inbound, true);
    upload["peerTarget"]["overwrite"] = json!("false");
    check(&upload, Direction::Inbound, false);
    let mut read = json!({"type":"file_explorer_request","requestId":"d","cwd":"/work",
        "mode":"file","path":"a.bin","acceptBinary":true,"peerTransfer":true});
    check(&read, Direction::Inbound, true);
    read["peerTransfer"] = json!(1);
    check(&read, Direction::Inbound, false);

    let mut update =
        json!({"type":"file.upload.update","payload":{"requestId":"u","receivedBytes":0}});
    check(&update, Direction::Outbound, true);
    update["payload"]["receivedBytes"] = json!(-1);
    check(&update, Direction::Outbound, false);
    let mut receipt = json!({"type":"file.upload.response","payload":{
        "requestId":"u","file":null,"error":null,"peerFile":{"path":"a.bin","size":0}
    }});
    check(&receipt, Direction::Outbound, true);
    receipt["payload"]["peerFile"]["size"] = json!(1.5);
    check(&receipt, Direction::Outbound, false);
}

#[test]
fn direct_access_requires_an_explicit_custom_address_and_never_returns_a_password() {
    let mut set = json!({"type":"daemon.direct_access.set.request","requestId":"s",
        "change":{"mode":"custom","listen":"[::1]:6767"}});
    validate_session(&set, Direction::Inbound).unwrap();
    set["change"]["mode"] = json!("network");
    assert!(validate_session(&set, Direction::Inbound).is_err());
    set["change"] = json!({"mode":"custom"});
    assert!(validate_session(&set, Direction::Inbound).is_err());
    set["change"] = json!({"mode":"unchanged","password":null});
    assert!(validate_session(&set, Direction::Inbound).is_err());
    for action in ["get", "set"] {
        let mut reply = json!({"type":format!("daemon.direct_access.{action}.response"),
            "payload":{"requestId":"r","config":{"listen":"[::1]:6767","network":false,
                "passwordSet":true,"listenOverridden":false,"passwordOverridden":false,
                "restartRequired":true}}});
        validate_session(&reply, Direction::Outbound).unwrap();
        reply["payload"]["config"]["password"] = json!("not-for-display");
        assert!(validate_session(&reply, Direction::Outbound).is_err());
    }
}

#[test]
fn provider_setup_schemas_accept_optional_metadata_only_on_the_correct_step_shapes() {
    let mut reply = json!({"type":"provider_setup_response","payload":{
        "requestId":"poll","setupId":"0f8b6c5e-2a71-4c5b-9a43-7f2a1d0c9e11","step":null
    }});
    for (step, valid) in [
        (json!({"id":"legacy","kind":"input","label":"Enter"}), true),
        (
            json!({"id":"input","kind":"input","label":"Region","masked":false}),
            true,
        ),
        (
            json!({"id":"input","kind":"input","label":"Region","masked":"false"}),
            false,
        ),
        (
            json!({"id":"input","kind":"input","label":"Region","reason":"network_error"}),
            false,
        ),
        (
            json!({"id":"done","kind":"done","label":"Completed","refreshNeeded":true,"reason":"no_profiles"}),
            true,
        ),
        (
            json!({"id":"error","kind":"error","label":"Failed","reason":"network_error"}),
            true,
        ),
        (
            json!({"id":"error","kind":"error","label":"Failed","reason":"raw helper output"}),
            false,
        ),
        (
            json!({"id":"error","kind":"error","label":"Failed","reason":"network_error","masked":false}),
            false,
        ),
    ] {
        reply["payload"]["step"] = step;
        assert_eq!(validate_session(&reply, Direction::Outbound).is_ok(), valid);
        let ws = serde_json::to_vec(&json!({"type":"session","message":reply})).unwrap();
        assert_eq!(parse_envelope(&ws, Direction::Outbound).is_ok(), valid);
    }
}

fn provider_update_boundary(message: &Value, direction: Direction, valid: bool) {
    assert_eq!(
        validate_session(message, direction).is_ok(),
        valid,
        "{message}"
    );
    let ws = serde_json::to_vec(&json!({"type":"session","message":message})).unwrap();
    assert_eq!(parse_envelope(&ws, direction).is_ok(), valid, "{message}");
}

#[test]
fn provider_update_request_schema_only_accepts_fixed_operations() {
    let mut request = json!({"type":"provider_update_request","requestId":"1","provider":"omp","operation":"status"});
    for operation in ["status", "check", "start", "cancel"] {
        request["operation"] = json!(operation);
        provider_update_boundary(&request, Direction::Inbound, true);
    }
    request["operation"] = json!("poll");
    provider_update_boundary(&request, Direction::Inbound, false);
    request["operation"] = json!("start");
    request["argv"] = json!(["/bin/sh"]);
    provider_update_boundary(&request, Direction::Inbound, false);
    request.as_object_mut().unwrap().remove("argv");
    request.as_object_mut().unwrap().remove("provider");
    provider_update_boundary(&request, Direction::Inbound, false);
}

#[test]
fn provider_update_response_schema_requires_exact_nullable_fields() {
    let mut reply = json!({"type":"provider_update_response","payload":{
        "requestId":"1","provider":"omp","error":null,"update":{
            "state":"available","installedVersion":"1.0.0","latestVersion":"2.0.0",
            "checkedAt":"2026-11-18T16:37:00Z","activeSessions":3,"detail":null,"log":[]
        }
    }});
    provider_update_boundary(&reply, Direction::Outbound, true);
    for (key, invalid) in [
        ("state", json!("completed")),
        ("activeSessions", json!(-1)),
        ("checkedAt", json!("last Tuesday")),
        ("detail", json!([])),
        ("log", json!(vec!["progress"; 41])),
        ("log", json!(["x".repeat(201)])),
    ] {
        let mut malformed = reply.clone();
        malformed["payload"]["update"][key] = invalid;
        provider_update_boundary(&malformed, Direction::Outbound, false);
    }
    let mut malformed = reply.clone();
    malformed["payload"]["update"]["env"] = json!({});
    provider_update_boundary(&malformed, Direction::Outbound, false);
    malformed["payload"]["update"]
        .as_object_mut()
        .unwrap()
        .remove("env");
    malformed["payload"]["update"]
        .as_object_mut()
        .unwrap()
        .remove("detail");
    provider_update_boundary(&malformed, Direction::Outbound, false);
    reply["payload"]["error"] =
        json!({"code":"permission_denied","message":"Requires daemon.manage"});
    provider_update_boundary(&reply, Direction::Outbound, false);
    reply["payload"]["update"] = Value::Null;
    provider_update_boundary(&reply, Direction::Outbound, true);
    reply["payload"]["error"]["code"] = json!("access_denied");
    provider_update_boundary(&reply, Direction::Outbound, false);
    reply["payload"]["error"] = Value::Null;
    provider_update_boundary(&reply, Direction::Outbound, false);
}

#[test]
fn provider_update_snapshot_support_is_optional_in_full_and_compact_entries() {
    let entry = json!({"provider":"omp","status":"loading"});
    let mut reply = json!({"type":"get_providers_snapshot_response","payload":{
        "requestId":"1","generatedAt":"2026-11-18T16:37:00Z","entries":[entry],
        "compactSnapshot":{"entries":[entry],"thinkingSets":[]}
    }});
    provider_update_boundary(&reply, Direction::Outbound, true);
    reply["payload"]["entries"][0]["updateSupported"] = json!(true);
    reply["payload"]["compactSnapshot"]["entries"][0]["updateSupported"] = json!(true);
    provider_update_boundary(&reply, Direction::Outbound, true);
    reply["payload"]["compactSnapshot"]["entries"][0]["updateSupported"] = json!(false);
    provider_update_boundary(&reply, Direction::Outbound, false);
}

#[test]
fn daemon_release_check_preserves_unknown_latest_and_rejects_path_pins() {
    let request = json!({"type":"daemon.update.check.request","requestId":"check"});
    let response = json!({"type":"daemon.update.check.response","payload":{
        "requestId":"check","serverId":"host","current":{"version":"1.0.0","sourceSha":""},
        "latest":null,"supported":false,"updateAvailable":false,"owner":null,
        "supportError":"Not an owned standalone runtime","checkError":"Release unavailable"
    }});
    for (message, direction) in [
        (request, Direction::Inbound),
        (response, Direction::Outbound),
    ] {
        let parsed = SessionMessage::parse(message.clone(), direction).unwrap();
        let bytes = encode_envelope(&parsed.into_envelope(), direction).unwrap();
        assert!(parse_envelope(&bytes, direction).is_ok());
    }
    let mut submit = json!({"type":"daemon.update.submit.request","requestId":"submit",
        "operationId":"0f8b6c5e-2a71-4c5b-9a43-7f2a1d0c9e11","source":"release",
        "expectedRelease":{"version":"2.0.0","manifestSha512":"A".repeat(88)}});
    assert!(validate_session(&submit, Direction::Inbound).is_ok());
    submit["expectedRelease"]["path"] = json!("/tmp/runtime");
    assert!(validate_session(&submit, Direction::Inbound).is_err());
    submit["expectedRelease"] = json!({"version":"2.0.0","manifestSha512":"short"});
    assert!(validate_session(&submit, Direction::Inbound).is_err());
    submit["expectedRelease"] = Value::Null;
    assert!(validate_session(&submit, Direction::Inbound).is_ok());
}

#[test]
fn daemon_release_check_roundtrips_github_rate_limit() {
    let response = json!({"type":"daemon.update.check.response","payload":{
        "requestId":"check","serverId":"host","targetKind":"daemon",
        "current":{"version":"1.0.0","sourceSha":""},
        "latest":null,"supported":true,"updateAvailable":false,"owner":null,
        "supportError":null,"checkError":"GitHub rate limit",
        "checkErrorCode":"github_rate_limited","retryAt":"2026-11-18T16:37:00Z"
    }});
    let parsed = SessionMessage::parse(response, Direction::Outbound).unwrap();
    let bytes = encode_envelope(&parsed.into_envelope(), Direction::Outbound).unwrap();
    assert!(parse_envelope(&bytes, Direction::Outbound).is_ok());
}

#[test]
fn desktop_app_update_roundtrips_pinned_target_and_authorization_status() {
    let mut submit = json!({"type":"daemon.update.submit.request","requestId":"submit",
        "operationId":"0f8b6c5e-2a71-4c5b-9a43-7f2a1d0c9e11","source":"release",
        "targetKind":"app","forceRunning":false,"idleTimeoutMs":300_000,
        "expectedRelease":{"version":"2.0.0","manifestSha512":"A".repeat(88)}});
    let parsed = SessionMessage::parse(submit.clone(), Direction::Inbound).unwrap();
    let bytes = encode_envelope(&parsed.into_envelope(), Direction::Inbound).unwrap();
    assert!(parse_envelope(&bytes, Direction::Inbound).is_ok());
    submit["expectedRelease"] = Value::Null;
    assert!(validate_session(&submit, Direction::Inbound).is_err());
    submit.as_object_mut().unwrap().remove("expectedRelease");
    assert!(validate_session(&submit, Direction::Inbound).is_err());
    submit["targetKind"] = json!("flutter");
    assert!(validate_session(&submit, Direction::Inbound).is_err());

    for response_type in [
        "daemon.update.submit.response",
        "daemon.update.status.response",
    ] {
        for phase in [
            "admitted",
            "draining",
            "preparation",
            "waitingForParent",
            "waitingForAuthorization",
            "installing",
            "starting",
            "checking",
            "committed",
            "failed",
            "rolledBack",
        ] {
            let terminal = matches!(phase, "committed" | "failed" | "rolledBack");
            let outcome = match phase {
                "committed" => json!("committed"),
                "failed" => json!("failed"),
                "rolledBack" => json!("rolled_back"),
                _ => Value::Null,
            };
            let mut response = json!({"type":response_type,"payload":{"requestId":"status",
                "operation":{"operationId":"op","serverId":"host","targetKind":"app",
                    "phase":phase,"terminal":terminal,"accepted":true,"outcome":outcome,
                    "candidate":{"version":"2.0.0","sourceSha":"abc"},
                    "message":null,"error":null,"recoveryRequired":false,
                    "actionRequired":if phase == "waitingForAuthorization" {json!("osAuthorization")} else {Value::Null}}}});
            let parsed = SessionMessage::parse(response.clone(), Direction::Outbound).unwrap();
            let bytes = encode_envelope(&parsed.into_envelope(), Direction::Outbound).unwrap();
            assert!(
                parse_envelope(&bytes, Direction::Outbound).is_ok(),
                "{phase}"
            );
            response["payload"]["operation"]["currentRoot"] = json!("/private/app");
            assert!(validate_session(&response, Direction::Outbound).is_err());
            response["payload"]["operation"]
                .as_object_mut()
                .unwrap()
                .remove("currentRoot");
            response["payload"]["operation"]["candidate"]["path"] = json!("/private/app");
            assert!(validate_session(&response, Direction::Outbound).is_err());
        }
    }
}

#[test]
fn desktop_app_check_has_bounded_owner_without_runtime_paths() {
    let mut response = json!({"type":"daemon.update.check.response","payload":{
        "requestId":"check","serverId":"host","targetKind":"app",
        "current":{"version":"1.0.0","sourceSha":"abc"},
        "latest":{"version":"2.0.0","manifestSha512":"A".repeat(88)},
        "supported":true,"updateAvailable":true,"owner":{"kind":"desktopApp"},
        "supportError":null,"checkError":null}});
    let parsed = SessionMessage::parse(response.clone(), Direction::Outbound).unwrap();
    let bytes = encode_envelope(&parsed.into_envelope(), Direction::Outbound).unwrap();
    assert!(parse_envelope(&bytes, Direction::Outbound).is_ok());
    response["payload"]["owner"]["path"] = json!("/private/app");
    assert!(validate_session(&response, Direction::Outbound).is_err());
    response["payload"]["owner"] = Value::Null;
    response["payload"]["supported"] = json!(false);
    response["payload"]["latest"] = Value::Null;
    response["payload"]["current"] = Value::Null;
    response["payload"]["supportError"] = json!("Owning app unavailable");
    assert!(validate_session(&response, Direction::Outbound).is_ok());
    let parsed = SessionMessage::parse(response, Direction::Outbound).unwrap();
    let bytes = encode_envelope(&parsed.into_envelope(), Direction::Outbound).unwrap();
    assert!(parse_envelope(&bytes, Direction::Outbound).is_ok());
}

fn component_identity(index: usize) -> Value {
    json!({"version":format!("1.0.{index}"),"sourceSha":format!("{index:040x}"),
        "inputHash":format!("{index:064x}"),"abiVersion":1})
}

fn component_identities() -> Value {
    let mut identities = json!({});
    for (index, id) in ["app", "daemon", "tailnet", "update-helper"]
        .iter()
        .enumerate()
    {
        identities[*id] = component_identity(index);
    }
    identities
}

#[test]
fn desktop_component_submit_roundtrips_exact_selection_and_pinned_collection() {
    let request = json!({"type":"daemon.update.submit.request","requestId":"submit",
        "operationId":"0f8b6c5e-2a71-4c5b-9a43-7f2a1d0c9e11","source":"release",
        "targetKind":"app","selectedComponents":["daemon","update-helper"],
        "forceRunning":false,"idleTimeoutMs":300_000,
        "expectedRelease":{"version":"2.0.0","manifestSha512":"A".repeat(88)}});
    let parsed = SessionMessage::parse(request.clone(), Direction::Inbound).unwrap();
    let bytes = encode_envelope(&parsed.into_envelope(), Direction::Inbound).unwrap();
    assert!(parse_envelope(&bytes, Direction::Inbound).is_ok());
    for selection in [
        json!([]),
        json!(["daemon", "daemon"]),
        json!(["desktop-host"]),
        json!(["app", "daemon", "tailnet", "update-helper", "daemon"]),
        json!(null),
        json!([{"id":"daemon","path":"/private/runtime"}]),
    ] {
        let mut invalid = request.clone();
        invalid["selectedComponents"] = selection;
        assert!(validate_session(&invalid, Direction::Inbound).is_err());
    }
    let mut all_changed = request;
    all_changed
        .as_object_mut()
        .unwrap()
        .remove("selectedComponents");
    assert!(validate_session(&all_changed, Direction::Inbound).is_ok());
}

#[test]
fn desktop_component_check_roundtrips_independent_identities_dependency_and_atomic_plan() {
    let identities = component_identities();
    let response = json!({"type":"daemon.update.check.response","payload":{
        "requestId":"check","serverId":"host","targetKind":"app",
        "current":{"version":"1.0.0","sourceSha":"0".repeat(40)},
        "latest":{"version":"2.0.0","manifestSha512":"A".repeat(88)},
        "supported":true,"updateAvailable":true,"owner":{"kind":"desktopApp"},
        "supportError":null,"checkError":null,"components":identities,
        "componentRequirements":{"app":{"tailnet":1},"daemon":{},"tailnet":{},"update-helper":{}},
        "availableComponents":[{"id":"tailnet","current":identities["tailnet"],
            "target":component_identity(9),"downloadSize":1024,"requires":{},
            "artifactSha256":"a".repeat(64),"activationOnly":false}],
        "restartGroup":"gui","atomicGroups":[["app","tailnet"]] }});
    let parsed = SessionMessage::parse(response.clone(), Direction::Outbound).unwrap();
    let bytes = encode_envelope(&parsed.into_envelope(), Direction::Outbound).unwrap();
    assert!(parse_envelope(&bytes, Direction::Outbound).is_ok());
    for (pointer, value) in [
        ("/payload/components/app/sourceSha", json!("short")),
        ("/payload/components/daemon/inputHash", json!("short")),
        (
            "/payload/availableComponents/0/requires",
            json!({"tailnet":0}),
        ),
        (
            "/payload/availableComponents/0/target/abiVersion",
            json!(-1),
        ),
        ("/payload/restartGroup", json!("installer")),
    ] {
        let mut invalid = response.clone();
        *invalid
            .pointer_mut(pointer)
            .unwrap_or_else(|| panic!("missing {pointer}")) = value;
        assert!(
            validate_session(&invalid, Direction::Outbound).is_err(),
            "{pointer}"
        );
    }
    for parent in [
        "/payload",
        "/payload/current",
        "/payload/components/app",
        "/payload/availableComponents/0",
        "/payload/availableComponents/0/target",
    ] {
        let mut invalid = response.clone();
        invalid.pointer_mut(parent).unwrap()["path"] = json!("/private/runtime");
        assert!(
            validate_session(&invalid, Direction::Outbound).is_err(),
            "{parent}"
        );
    }
    let mut no_change = response;
    no_change["payload"]["updateAvailable"] = json!(false);
    no_change["payload"]["availableComponents"] = json!([]);
    no_change["payload"]["restartGroup"] = json!("none");
    assert!(validate_session(&no_change, Direction::Outbound).is_ok());
}

#[test]
fn desktop_component_operation_roundtrips_restart_groups_and_observed_selection_without_paths() {
    for (selected, restart) in [
        (vec!["update-helper"], "none"),
        (vec!["daemon"], "daemon"),
        (vec!["app"], "gui"),
        (vec!["tailnet"], "gui"),
        (vec![], "none"),
    ] {
        for kind in [
            "daemon.update.submit.response",
            "daemon.update.status.response",
        ] {
            let response = json!({"type":kind,"payload":{"requestId":"status",
                "operation":{"operationId":"op","serverId":"host","targetKind":"app",
                    "phase":"committed","terminal":true,"accepted":true,"outcome":"committed",
                    "candidate":{"version":"2.0.0","sourceSha":"a".repeat(40)},
                    "expectedRelease":{"version":"2.0.0","manifestSha512":"A".repeat(88)},
                    "selectedComponents":selected,"targetComponents":component_identities(),
                    "observedComponents":component_identities(),"restartGroup":restart,
                    "message":null,"error":null,"recoveryRequired":false,"actionRequired":null}}});
            let parsed = SessionMessage::parse(response.clone(), Direction::Outbound).unwrap();
            let bytes = encode_envelope(&parsed.into_envelope(), Direction::Outbound).unwrap();
            assert!(
                parse_envelope(&bytes, Direction::Outbound).is_ok(),
                "{restart}"
            );
            for parent in [
                "/payload/operation",
                "/payload/operation/targetComponents/app",
                "/payload/operation/observedComponents/daemon",
                "/payload/operation/expectedRelease",
            ] {
                let mut invalid = response.clone();
                invalid.pointer_mut(parent).unwrap()["ownerToken"] = json!("a".repeat(64));
                assert!(
                    validate_session(&invalid, Direction::Outbound).is_err(),
                    "{parent}"
                );
            }
            let mut waiting = response;
            waiting["payload"]["operation"]["terminal"] = json!(false);
            waiting["payload"]["operation"]["phase"] = json!("waitingForAuthorization");
            waiting["payload"]["operation"]["outcome"] = Value::Null;
            waiting["payload"]["operation"]["observedComponents"] = Value::Null;
            waiting["payload"]["operation"]["actionRequired"] = json!("osAuthorization");
            assert!(validate_session(&waiting, Direction::Outbound).is_ok());
            waiting["payload"]["operation"]["selectedComponents"] = Value::Null;
            let parsed = SessionMessage::parse(waiting, Direction::Outbound).unwrap();
            let bytes = encode_envelope(&parsed.into_envelope(), Direction::Outbound).unwrap();
            assert!(parse_envelope(&bytes, Direction::Outbound).is_ok());
        }
    }
}

const DESKTOP_UPDATE_ID: &str = "0f8b6c5e-2a71-4c5b-9a43-7f2a1d0c9e11";

fn desktop_update_pin() -> Value {
    json!({"version":"2.0.0-rc.1","manifestSha512":format!("{}==", "A".repeat(86))})
}

fn assert_update_roundtrip(message: &Value, direction: Direction, request_id: Option<&str>) {
    let parsed = SessionMessage::parse(message.clone(), direction).unwrap();
    assert_eq!(parsed.request_id(), request_id);
    let bytes = encode_envelope(&parsed.into_envelope(), direction).unwrap();
    let Envelope::Session { message: decoded } = parse_envelope(&bytes, direction).unwrap() else {
        panic!("not a session envelope");
    };
    assert_eq!(&decoded.into_value(), message);
}

fn assert_update_rejected(message: &Value, direction: Direction) {
    assert!(validate_session(message, direction).is_err(), "{message}");
    let bytes = serde_json::to_vec(&json!({"type":"session","message":message})).unwrap();
    assert!(parse_envelope(&bytes, direction).is_err(), "{message}");
}

#[test]
fn remote_desktop_app_update_accepts_only_explicit_pinned_app_component_requests() {
    let check = json!({"type":"desktop.app.update.check.request","requestId":"check"});
    let status = json!({"type":"desktop.app.update.status.request","requestId":"status",
        "operationId":DESKTOP_UPDATE_ID});
    let submit = json!({"type":"desktop.app.update.submit.request","requestId":"submit",
        "operationId":DESKTOP_UPDATE_ID,"expectedRelease":desktop_update_pin(),
        "selectedComponents":["app","tailnet","update-helper"]});
    for (request, id) in [(&check, "check"), (&status, "status"), (&submit, "submit")] {
        assert_update_roundtrip(request, Direction::Inbound, Some(id));
        let mut invalid = request.clone();
        invalid["path"] = json!("/private/install");
        assert_update_rejected(&invalid, Direction::Inbound);
        invalid.as_object_mut().unwrap().remove("path");
        invalid.as_object_mut().unwrap().remove("requestId");
        assert_update_rejected(&invalid, Direction::Inbound);
    }
    for key in ["operationId", "expectedRelease", "selectedComponents"] {
        let mut invalid = submit.clone();
        invalid.as_object_mut().unwrap().remove(key);
        assert_update_rejected(&invalid, Direction::Inbound);
    }
    for key in ["source", "targetKind", "channel", "url", "forceRunning"] {
        let mut invalid = submit.clone();
        invalid[key] = json!("unauthorized");
        assert_update_rejected(&invalid, Direction::Inbound);
    }
    for selection in [
        Value::Null,
        json!([]),
        json!(["daemon"]),
        json!(["app", "daemon"]),
        json!(["tailnet", "tailnet"]),
        json!(["unknown"]),
        json!([{"id":"app","path":"/private/install"}]),
    ] {
        let mut invalid = submit.clone();
        invalid["selectedComponents"] = selection;
        assert_update_rejected(&invalid, Direction::Inbound);
    }
    for id in [
        "../operation",
        "00000000-0000-0000-0000-000000000000",
        "0F8B6C5E-2A71-4C5B-9A43-7F2A1D0C9E11",
    ] {
        for request in [&status, &submit] {
            let mut invalid = request.clone();
            invalid["operationId"] = json!(id);
            assert_update_rejected(&invalid, Direction::Inbound);
        }
    }
    for pin in [
        Value::Null,
        json!({"version":"2.0.0","manifestSha512":"short"}),
        json!({"version":"2.0.0","manifestSha512":"A".repeat(88)}),
        json!({"version":"2.0.0","manifestSha512":format!("{}B==", "A".repeat(85))}),
        json!({"version":"../../release","manifestSha512":desktop_update_pin()["manifestSha512"]}),
        json!({"version":"2.0.0","manifestSha512":desktop_update_pin()["manifestSha512"],"url":"https://example.invalid"}),
    ] {
        let mut invalid = submit.clone();
        invalid["expectedRelease"] = pin;
        assert_update_rejected(&invalid, Direction::Inbound);
    }
}

#[test]
fn remote_desktop_app_check_reports_component_inventory_and_rate_limit() {
    let latest = desktop_update_pin();
    let check = json!({"type":"desktop.app.update.check.response","payload":{"requestId":"check","check":{
        "targetKind":"app","current":{"version":"1.0.0","sourceSha":""},"latest":latest,
        "supported":true,"updateAvailable":true,"owner":{"kind":"desktopApp"},
        "supportError":null,"checkError":null,"components":{"app":component_identity(0)},
        "componentRequirements":{"app":{"tailnet":1}},
        "availableComponents":[{"id":"app","current":component_identity(0),
            "target":component_identity(1),"downloadSize":1024,"artifactSha256":"a".repeat(64),
            "requires":{"tailnet":1},"activationOnly":false}],
        "restartGroup":"gui","atomicGroups":[["app","tailnet"]]
    }}});
    assert_update_roundtrip(&check, Direction::Outbound, Some("check"));
    for parent in [
        "/payload",
        "/payload/check",
        "/payload/check/owner",
        "/payload/check/latest",
        "/payload/check/availableComponents/0",
        "/payload/check/availableComponents/0/target",
    ] {
        let mut invalid = check.clone();
        invalid.pointer_mut(parent).unwrap()["path"] = json!("/private/install");
        assert_update_rejected(&invalid, Direction::Outbound);
    }
    let mut invalid = check;
    invalid["payload"]["check"]["latest"] = Value::Null;
    assert_update_rejected(&invalid, Direction::Outbound);
    let rate_limit = json!({"type":"desktop.app.update.check.response","payload":{"requestId":"check","check":{
        "targetKind":"app","updateAvailable":false,"latest":null,
        "checkError":"GitHub rate limit","errorCode":"github_rate_limited","retryAt":"2026-11-18T16:37:00Z"
    }}});
    assert_update_roundtrip(&rate_limit, Direction::Outbound, Some("check"));
    let mut invalid = rate_limit;
    invalid["payload"]["check"]["retryAt"] = json!("tomorrow");
    assert_update_rejected(&invalid, Direction::Outbound);
}

#[test]
fn remote_desktop_app_update_reports_journal_progress_without_private_fields() {
    let admitted = json!({"type":"desktop.app.update.submit.response","payload":{"requestId":"submit",
        "operation":{"operationId":DESKTOP_UPDATE_ID,"targetKind":"app","phase":"preparation",
            "terminal":false,"accepted":true,"outcome":null,"candidate":null,"message":null,
            "error":null,"recoveryRequired":false,"actionRequired":null,"expectedRelease":desktop_update_pin(),
            "selectedComponents":["app"],"targetComponents":{},"observedComponents":null,"restartGroup":"none"}
    }});
    assert_update_roundtrip(&admitted, Direction::Outbound, Some("submit"));
    let mut invalid = admitted.clone();
    invalid["payload"]["operation"]["selectedComponents"] = Value::Null;
    assert_update_rejected(&invalid, Direction::Outbound);
    let mut status = admitted;
    status["type"] = json!("desktop.app.update.status.response");
    status["payload"]["requestId"] = json!("status");
    status["payload"]["operation"]["candidate"] =
        json!({"version":"2.0.0","sourceSha":"a".repeat(40)});
    status["payload"]["operation"]["targetComponents"] = json!({"app":component_identity(1)});
    status["payload"]["operation"]["restartGroup"] = json!("gui");
    for phase in [
        "waitingForAuthorization",
        "activating",
        "rollingBack",
        "committed",
    ] {
        let op = &mut status["payload"]["operation"];
        op["phase"] = json!(phase);
        op["actionRequired"] =
            json!((phase == "waitingForAuthorization").then_some("osAuthorization"));
        if phase == "committed" {
            op["terminal"] = json!(true);
            op["outcome"] = json!("committed");
            op["observedComponents"] = op["targetComponents"].clone();
        }
        assert_update_roundtrip(&status, Direction::Outbound, Some("status"));
    }
    for (parent, field) in [
        ("/payload/operation", "ownerSession"),
        ("/payload/operation/candidate", "path"),
        ("/payload/operation/targetComponents/app", "downloadUrl"),
    ] {
        let mut invalid = status.clone();
        invalid.pointer_mut(parent).unwrap()[field] = json!("private");
        assert_update_rejected(&invalid, Direction::Outbound);
    }
    status["payload"]["operation"]["terminal"] = json!(false);
    assert_update_rejected(&status, Direction::Outbound);
}

#[test]
fn remote_desktop_app_update_leaves_feature_negotiation_and_legacy_requests_compatible() {
    for features in [json!({}), json!({"remoteDesktopAppUpdates":true})] {
        let info = json!({"type":"status","payload":{"status":"server_info","features":features}});
        assert_update_roundtrip(&info, Direction::Outbound, None);
    }
    let legacy_submit = json!({"type":"daemon.update.submit.request","requestId":"legacy",
        "operationId":"legacy","expectedRelease":null});
    assert_update_roundtrip(&legacy_submit, Direction::Inbound, Some("legacy"));
    let unavailable = json!({"type":"rpc_error","payload":{"requestId":"check",
        "requestType":"desktop.app.update.check.request","code":"desktop_app_unavailable",
        "error":"The desktop app is unavailable on the target host."}});
    assert_update_roundtrip(&unavailable, Direction::Outbound, Some("check"));
}

#[test]
fn terminal_ansi_snapshots_are_optional_and_keep_the_snapshot_envelope() {
    let mut request = json!({"type":"subscribe_terminal_request","terminalId":"t","requestId":"r"});
    for (preference, valid) in [
        (None, true),
        (Some(json!(true)), true),
        (Some(json!(false)), true),
        (Some(json!("true")), false),
    ] {
        if let Some(value) = preference {
            request["preferAnsiSnapshot"] = value;
        }
        assert_eq!(
            validate_session(&request, Direction::Inbound).is_ok(),
            valid
        );
        let ws = serde_json::to_vec(&json!({"type":"session","message":request})).unwrap();
        assert_eq!(parse_envelope(&ws, Direction::Inbound).is_ok(), valid);
    }

    let mut state = json!({"rows":1,"cols":2,"grid":[[{"char":"x"}]],"scrollback":[],
        "cursor":{"row":0,"col":1}});
    for ansi in [None, Some("x\x1b[1;2H\x1b[?2004h")] {
        if let Some(text) = ansi {
            state["grid"] = json!([]);
            state["ansi"] = json!(text);
        }
        let bytes = encode_terminal_snapshot(&state).unwrap();
        assert_eq!(decode_terminal_snapshot(&bytes).unwrap(), state);
    }
    state["ansi"] = json!(false);
    assert!(validate_terminal_snapshot(&state).is_err());
}

#[test]
fn terminal_wire_bytes_and_borrowed_demultiplexing() {
    let bytes = encode_terminal_frame(TerminalOpcode::Input, 255, b"\x1b[A");
    assert_eq!(bytes, [2, 255, 27, 91, 65]);
    let BinaryFrame::Terminal(frame) = decode_binary_frame(&bytes).unwrap() else {
        panic!("terminal frame")
    };
    assert_eq!(frame.payload.as_ptr(), bytes[2..].as_ptr());
    assert_eq!(frame.slot, 255);
    for bytes in [&[][..], &[1], &[0, 0], &[6, 0]] {
        assert!(decode_binary_frame(bytes).is_err());
    }
    let resize = TerminalResize {
        rows: 24,
        cols: 80,
        intent: Some(ResizeIntent::Claim),
    };
    assert_eq!(
        decode_terminal_resize(&encode_terminal_resize(&resize).unwrap()).unwrap(),
        resize
    );
    for body in [
        br#"{"rows":0,"cols":80}"#.as_slice(),
        br#"{"rows":1.5,"cols":80}"#.as_slice(),
        br#"{"rows":24,"cols":80,"intent":"force"}"#.as_slice(),
    ] {
        assert!(decode_terminal_resize(body).is_err());
    }
}

#[test]
fn file_frames_use_utf8_byte_lengths_and_network_order_metadata() {
    let chunk = FileTransferFrame::Chunk {
        request_id: "é",
        payload: b"\x00\xff",
    };
    let bytes = encode_file_transfer_frame(&chunk).unwrap();
    assert_eq!(bytes, [0x11, 2, 0xc3, 0xa9, 0, 255]);
    assert_eq!(decode_file_transfer_frame(&bytes).unwrap(), chunk);
    let metadata = FileBeginMetadata {
        mime: "text/plain".into(),
        size: 2,
        encoding: FileEncoding::Utf8,
        modified_at: "2026-01-01T00:00:00Z".into(),
        revision: Some("r1".into()),
        file_name: Some("é.txt".into()),
    };
    let begin = FileTransferFrame::Begin {
        request_id: "r",
        metadata,
    };
    let bytes = encode_file_transfer_frame(&begin).unwrap();
    assert_eq!(
        usize::from(u16::from_be_bytes([bytes[3], bytes[4]])),
        bytes.len() - 5
    );
    assert_eq!(decode_file_transfer_frame(&bytes).unwrap(), begin);
    for end in 0..bytes.len() {
        assert!(
            decode_file_transfer_frame(&bytes[..end]).is_err(),
            "prefix {end}"
        );
    }
    let mut extra = bytes;
    extra.push(0);
    assert!(decode_file_transfer_frame(&extra).is_err());
    for malformed in [
        &[0x11, 0][..],
        &[0x11, 2, b'a'],
        &[0x11, 1, 255],
        &[0x12, 1, b'a', 0],
    ] {
        assert!(decode_file_transfer_frame(malformed).is_err());
    }
    assert!(
        encode_file_transfer_frame(&FileTransferFrame::End {
            request_id: &"x".repeat(256)
        })
        .is_err()
    );
}

#[test]
fn routed_frames_have_exact_lengths_and_preserve_nested_payloads() {
    let nested = encode_terminal_frame(TerminalOpcode::Output, 7, b"hello");
    let bytes = encode_host_route_frame("é", &nested).unwrap();
    assert_eq!(&bytes[..5], &[0x30, 0, 2, 0xc3, 0xa9]);
    let frame = decode_host_route_frame(&bytes).unwrap();
    assert_eq!(frame.route_id, "é");
    assert_eq!(frame.payload, nested);
    assert!(matches!(
        decode_binary_frame(frame.payload).unwrap(),
        BinaryFrame::Terminal(_)
    ));
    assert!(encode_host_route_frame(&"é".repeat(128), &[]).is_ok());
    assert!(encode_host_route_frame(&"é".repeat(129), &[]).is_err());
    for malformed in [
        &[0x30, 0][..],
        &[0x30, 0, 0],
        &[0x30, 0, 2, b'a'],
        &[0x30, 0, 1, 255],
        &[0x30, 1, 1],
    ] {
        assert!(decode_host_route_frame(malformed).is_err());
    }
}

#[test]
#[ignore = "run alone in a fresh process for cold validator timing"]
fn perf_wire_startup_and_session_frames() {
    let start = std::time::Instant::now();
    assert_eq!(
        parse_envelope(br#"{"type":"pong"}"#, Direction::Outbound).unwrap(),
        Envelope::Pong
    );
    eprintln!("wire first pong: {:?}", start.elapsed());

    let data = br#"{"type":"session","message":{"type":"terminal_stream_exit","payload":{"terminalId":"t"}}}"#;
    let first_session = std::time::Instant::now();
    let first = parse_envelope(data, Direction::Outbound).unwrap();
    eprintln!(
        "wire first session after pong: {:?}",
        first_session.elapsed()
    );
    let start = std::time::Instant::now();
    for _ in 0..128 {
        assert_eq!(
            parse_envelope(std::hint::black_box(data), Direction::Outbound).unwrap(),
            first
        );
    }
    eprintln!("wire 128 warm frames: {:?}", start.elapsed());
}

#[test]
fn every_declared_session_type_matches_the_checked_in_union() {
    for (direction, document) in [
        (Direction::Inbound, SESSION_INBOUND_SCHEMA),
        (Direction::Outbound, SESSION_OUTBOUND_SCHEMA),
    ] {
        let schema: Value = serde_json::from_str(document).unwrap();
        let reference = jsonschema::options()
            .should_validate_formats(true)
            .should_ignore_unknown_formats(true)
            .offline()
            .build(&schema)
            .unwrap();
        for branch in schema["oneOf"].as_array().unwrap() {
            let kind = branch["properties"]["type"]["const"].as_str().unwrap();
            let message = json!({"type":kind});
            let result = validate_session(&message, direction);
            assert_ne!(
                result,
                Err(psess_protocol::ProtocolError::UnknownMessage),
                "{kind}"
            );
            assert_eq!(result.is_ok(), reference.is_valid(&message), "{kind}");
        }
    }
}

#[test]
fn control_envelopes_match_their_schema_in_both_directions() {
    for (direction, schema, tag, other) in [
        (Direction::Inbound, WS_INBOUND_SCHEMA, "ping", "pong"),
        (Direction::Outbound, WS_OUTBOUND_SCHEMA, "pong", "ping"),
    ] {
        let document: Value = serde_json::from_str(schema).unwrap();
        let branch = document["oneOf"]
            .as_array()
            .unwrap()
            .iter()
            .find(|branch| branch["properties"]["type"]["const"] == tag)
            .unwrap();
        let reference = jsonschema::options().offline().build(branch).unwrap();
        for value in [
            json!({"type":tag}),
            json!({"type":tag,"extension":[1,2]}),
            json!({"type":other}),
            json!({"type":[tag]}),
            json!([tag]),
            json!({}),
        ] {
            let bytes = serde_json::to_vec(&value).unwrap();
            assert_eq!(
                parse_envelope(&bytes, direction).is_ok(),
                reference.is_valid(&value)
            );
        }
    }
}

#[test]
fn indexed_session_envelopes_preserve_structural_errors() {
    let schema: Value = serde_json::from_str(WS_OUTBOUND_SCHEMA).unwrap();
    let wrapper = schema["oneOf"]
        .as_array()
        .unwrap()
        .iter()
        .find(|branch| branch["properties"]["type"]["const"] == "session")
        .unwrap();
    let reference = jsonschema::options()
        .should_validate_formats(true)
        .should_ignore_unknown_formats(true)
        .offline()
        .build(wrapper)
        .unwrap();
    for message in [
        json!(null),
        json!({"type":"not_a_message"}),
        json!({"type":"terminal_stream_exit","payload":{"terminalId":"t","exitCode":"invalid"}}),
    ] {
        let envelope = json!({"type":"session","message":message});
        let error = reference.validate(&envelope).unwrap_err();
        assert_eq!(
            parse_envelope(&serde_json::to_vec(&envelope).unwrap(), Direction::Outbound)
                .unwrap_err(),
            psess_protocol::ProtocolError::Schema(error.instance_path().to_string())
        );
    }
}

#[test]
fn full_schema_catalog_retains_extensions_and_rejects_nested_errors() {
    assert!(message_types(Direction::Inbound).count() > 200);
    assert!(message_types(Direction::Outbound).count() > 200);
    let raw = json!({"type":"fetch_agent_timeline_request","agentId":"a","requestId":"r","cursor":{"epoch":"e","seq":3},"projection":"canonical","limit":0,"observationOnly":true,"futureField":{"nested":true}});
    let message = SessionMessage::parse(raw.clone(), Direction::Inbound).unwrap();
    assert_eq!(message.request_id(), Some("r"));
    assert_eq!(message.clone().into_value(), raw);
    let envelope = message.into_envelope();
    let bytes = encode_envelope(&envelope, Direction::Inbound).unwrap();
    assert_eq!(
        parse_envelope(&bytes, Direction::Inbound).unwrap(),
        envelope
    );
    let mut invalid_observation = raw.clone();
    invalid_observation["observationOnly"] = json!("true");
    assert!(validate_session(&invalid_observation, Direction::Inbound).is_err());
    let mut invalid = raw;
    invalid["cursor"]["seq"] = json!(-1);
    assert!(validate_session(&invalid, Direction::Inbound).is_err());
    invalid["cursor"]["seq"] = json!(MAX_SAFE_INTEGER + 1);
    assert!(validate_session(&invalid, Direction::Inbound).is_err());
    assert!(validate_session(&json!({"type":"plugin.list.request"}), Direction::Inbound).is_err());
    assert!(
        parse_envelope(
            br#"{"type":"session","message":{"type":"unknown"}}"#,
            Direction::Inbound
        )
        .is_err()
    );
    assert!(parse_envelope(br#"{"type":"pong"}"#, Direction::Inbound).is_err());
    assert!(parse_envelope(br#"{"type":"pong"}"#, Direction::Outbound).is_ok());
}

#[test]
fn lazy_tool_details_negotiation_is_optional_and_boolean() {
    let mut hello =
        json!({"type":"hello","clientId":"c","clientType":"mobile","protocolVersion":1});
    let mut info = json!({"type":"status","payload":{"status":"server_info","features":{}}});
    for (value, valid) in [
        (None, true),
        (Some(json!(true)), true),
        (Some(json!(false)), true),
        (Some(json!("true")), false),
    ] {
        if let Some(value) = value {
            hello["capabilities"] = json!({"lazy_tool_details":value});
            info["payload"]["features"]["lazyToolDetails"] = value;
        }
        let bytes = serde_json::to_vec(&hello).unwrap();
        assert_eq!(parse_envelope(&bytes, Direction::Inbound).is_ok(), valid);
        if valid {
            assert_update_roundtrip(&info, Direction::Outbound, None);
        } else {
            assert_update_rejected(&info, Direction::Outbound);
        }
    }
}

#[test]
fn timeline_tool_detail_preserves_scope_and_rejects_invalid_anchors() {
    let mut request = json!({"type":"agent.timeline.tool_detail.request","agentId":"a",
        "requestId":"r","epoch":"e","seq":1,"callId":"c"});
    assert_update_roundtrip(&request, Direction::Inbound, Some("r"));
    request["subagentId"] = json!("child");
    assert_update_roundtrip(&request, Direction::Inbound, Some("r"));
    for (field, value) in [
        ("seq", json!(0)),
        ("seq", json!(1.5)),
        ("seq", json!(MAX_SAFE_INTEGER + 1)),
        ("subagentId", Value::Null),
        ("epoch", json!("")),
        ("callId", json!("")),
    ] {
        let mut invalid = request.clone();
        invalid[field] = value;
        assert_update_rejected(&invalid, Direction::Inbound);
    }

    let mut response = json!({"type":"agent.timeline.tool_detail.response","payload":{
        "agentId":"a","subagentId":"child","requestId":"r","epoch":"e","seq":1,"callId":"c",
        "item":{"type":"tool_call","name":"Shell","callId":"c","status":"completed",
            "detail":{"type":"shell","command":"pwd","output":"/repo"},"error":null},
        "error":null
    }});
    assert_update_roundtrip(&response, Direction::Outbound, Some("r"));
    response["payload"]["item"] = Value::Null;
    response["payload"]["error"] = json!("Stale epoch");
    assert_update_roundtrip(&response, Direction::Outbound, Some("r"));
    response["payload"]["item"] = json!([]);
    assert_update_rejected(&response, Direction::Outbound);
}

#[test]
fn task_snapshot_is_optional_and_retains_empty_and_active_lists() {
    let mut page = json!({"type":"fetch_agent_timeline_response","payload":{
        "requestId":"r","agentId":"a","agent":null,"direction":"tail","projection":"projected",
        "epoch":"e","reset":false,"staleCursor":false,"gap":false,
        "window":{"minSeq":1,"maxSeq":20,"nextSeq":21},"startCursor":null,"endCursor":null,
        "hasOlder":true,"hasNewer":false,"entries":[],"error":null
    }});
    assert_update_roundtrip(&page, Direction::Outbound, Some("r"));
    page["payload"]["latestTodo"] = json!({"seqEnd":2,"item":{"type":"todo","items":[]}});
    assert_update_roundtrip(&page, Direction::Outbound, Some("r"));
    page["payload"]["latestTodo"]["item"]["items"] =
        json!([{"text":"ship","completed":false,"status":"in_progress"}]);
    assert_update_roundtrip(&page, Direction::Outbound, Some("r"));
    page["payload"]["latestTodo"]["item"]["items"][0]["completed"] = json!("no");
    assert_update_rejected(&page, Direction::Outbound);
}

#[test]
fn terminal_and_listing_metadata_remain_optional_and_lossless() {
    let old_exit = json!({"type":"terminal_stream_exit","payload":{"terminalId":"t"}});
    let mut new_exit = old_exit.clone();
    new_exit["payload"]["exitCode"] = json!(7);
    let old_listing = json!({"type":"file_explorer_response","payload":{
        "cwd":"/work","path":".","mode":"list","directory":{"path":".","entries":[]},
        "file":null,"error":null,"requestId":"r"
    }});
    let mut new_listing = old_listing.clone();
    new_listing["payload"]["directory"]["absolutePath"] = json!("/work");
    for value in [old_exit, new_exit.clone(), old_listing, new_listing.clone()] {
        let message = SessionMessage::parse(value.clone(), Direction::Outbound).unwrap();
        assert_eq!(message.clone().into_value(), value);
        let envelope = message.into_envelope();
        let bytes = encode_envelope(&envelope, Direction::Outbound).unwrap();
        assert_eq!(
            parse_envelope(&bytes, Direction::Outbound).unwrap(),
            envelope
        );
    }
    new_exit["payload"]["exitCode"] = json!("7");
    assert!(validate_session(&new_exit, Direction::Outbound).is_err());
    new_listing["payload"]["directory"]["absolutePath"] = json!(false);
    assert!(validate_session(&new_listing, Direction::Outbound).is_err());
    let mut snapshot =
        json!({"rows":1,"cols":1,"grid":[[]],"scrollback":[],"cursor":{"row":0,"col":0}});
    assert!(validate_terminal_snapshot(&snapshot).is_ok());
    snapshot["alternateScreen"] = json!(true);
    assert!(validate_terminal_snapshot(&snapshot).is_ok());
    snapshot["alternateScreen"] = json!("true");
    assert!(validate_terminal_snapshot(&snapshot).is_err());
}

#[test]
fn native_plugin_review_targets_are_complete_and_npm_writes_are_rejected() {
    let identity = json!({"kind":"cargo","crateName":"psess-demo","pluginPath":""});
    let target = json!({"kind":"cargo","version":"1.2.3","checksum":"a".repeat(64),"resolved":"https://static.crates.io/crates/psess-demo/psess-demo-1.2.3.crate"});
    let mut message = json!({"type":"plugin.source.update.apply.request","requestId":"r","proposals":[{"id":"demo","expected":{"identity":identity,"installationRoot":"/plugins/demo","revision":"1.2.2","artifact":target.clone()},"target":target}]});
    validate_session(&message, Direction::Inbound).unwrap();
    message["proposals"][0]["target"]["checksum"] = json!("bad");
    assert!(validate_session(&message, Direction::Inbound).is_err());
    message["proposals"][0]["target"] = json!({"kind":"release","version":"1.2.3","url":"https://example.test/plugin.tar.gz","sha256":"b".repeat(64),"format":"tar.gz"});
    validate_session(&message, Direction::Inbound).unwrap();
    message["proposals"][0]["target"]["url"] = json!("http://example.test/insecure");
    assert!(validate_session(&message, Direction::Inbound).is_err());
    let npm = json!({"type":"plugin.source.update.preview.request","requestId":"r","target":{"kind":"npm","version":"1.0"}});
    assert!(validate_session(&npm, Direction::Inbound).is_err());
}

#[test]
fn snapshot_metadata_is_deduplicated_and_plugins_remain_open() {
    let entries = vec![
        json!({"provider":"custom-plugin","extension":true,"models":[{"id":"a","provider":"custom-plugin","thinkingOptions":[{"id":"deep","label":"Deep"}],"defaultThinkingOptionId":"deep"},{"id":"b","provider":"custom-plugin","thinkingOptions":[{"id":"deep","label":"Deep"}],"defaultThinkingOptionId":"deep"}]}),
    ];
    let compact = compact_provider_snapshot(entries.clone()).unwrap();
    assert_eq!(compact.thinking_sets.len(), 1);
    assert_eq!(compact.entries[0]["models"][1]["thinkingSet"], 0);
    assert_eq!(expand_provider_snapshot(compact).unwrap(), entries);
    assert!(
        expand_provider_snapshot(CompactProviderSnapshot {
            entries: vec![json!({"provider":"p","models":[{"thinkingSet":1}]})],
            thinking_sets: vec![]
        })
        .is_err()
    );
    assert!(is_builtin_provider("claude"));
    assert!(!is_builtin_provider("arbitrary-plugin"));
    assert!(!definitions().builtins.is_empty());
}

#[test]
fn cursor_epochs_and_subscription_keys_never_alias() {
    let a = TimelineCursor::new("one", 2).unwrap();
    let b = TimelineCursor::new("two", 2).unwrap();
    assert_eq!(a.compare(&b), None);
    assert_eq!(
        a.compare(&TimelineCursor::new("one", 3).unwrap()),
        Some(std::cmp::Ordering::Less)
    );
    assert!(TimelineCursor::parse(json!({"epoch":"e","seq":-1})).is_err());
    assert!(
        serde_json::from_value::<TimelineCursor>(json!({"epoch":"e","seq":9007199254740992_u64}))
            .is_err()
    );
    assert_eq!(
        timeline_item_identity(&json!({"type":"plugin","pluginId":"demo","id":"x"})),
        Some("demo/x".into())
    );
    assert_eq!(terminal_subscription_key("/repo", Some("w")), "w::/repo");
    assert_eq!(terminal_subscription_key("/repo", None), "/repo");
}

#[test]
fn direct_urls_preserve_ipv6_and_tls() {
    assert_eq!(normalize_host_port(" [::1]:06767 ").unwrap(), "[::1]:6767");
    assert_eq!(
        normalize_loopback_to_localhost("[::1]:6767").unwrap(),
        "localhost:6767"
    );
    let url = build_daemon_websocket_url("[::1]:6767", true).unwrap();
    assert_eq!(url.as_str(), "wss://[::1]:6767/ws");
    assert_eq!(
        extract_host_port_from_websocket_url("wss://[::1]/ws/").unwrap(),
        "[::1]:443"
    );
    assert_eq!(
        parse_direct_websocket_url("WSS://host/custom?role=viewer&mode=preview")
            .unwrap()
            .as_str(),
        "wss://host/custom?role=viewer&mode=preview"
    );
}

#[test]
fn direct_parsers_reject_routing_metadata_before_extracting_the_endpoint() {
    for suffix in [
        "?serverId=",
        "?role=client",
        "?mode=x&ro%6Ce=Se%72ver",
        "?role=viewer&%53erver%49d=old",
        "#oFfEr=secret",
        "#CONNECT=secret",
    ] {
        let url = format!("ws://host/ws{suffix}");
        assert!(parse_direct_websocket_url(&url).is_err());
        assert!(extract_host_port_from_websocket_url(&url).is_err());
        assert!(parse_connection_uri(&format!("tcp://host:6767{suffix}")).is_err());
    }
    assert!(parse_connection_uri("ReLaY://host:443/id?key=x").is_err());
    assert!(build_daemon_websocket_url("relay://host:443", true).is_err());
}

#[test]
fn connection_storage_does_not_leak_passwords() {
    let parts = parse_connection_uri("tcp://localhost:6767?ssl=true&password=private").unwrap();
    assert!(
        !serialize_connection_uri(&parts, false)
            .unwrap()
            .contains("private")
    );
    assert_eq!(
        parse_connection_uri(&serialize_connection_uri(&parts, true).unwrap()).unwrap(),
        parts
    );
    assert!(!format!("{parts:?}").contains("private"));
}

#[test]
fn errors_remain_redacted_and_helpers_follow_wire_conventions() {
    let error = validate_session(
        &json!({"type":"plugin.list.request","requestId":{"secret":"private"}}),
        Direction::Inbound,
    )
    .unwrap_err();
    assert!(!error.to_string().contains("private"));
    assert_eq!(error_message(&Value::Null), "null");
    assert_eq!(
        error_message(&json!({"message":"failure"})),
        "[object Object]"
    );
    assert!(validate_branch_slug("feature/add-api").is_ok());
    assert!(validate_branch_slug("Bad Branch").is_err());
}

#[test]
fn browser_cross_field_refinements_survive_schema_migration() {
    let mut message = json!({"type":"browser.automation.execute.request","requestId":"r","command":{"command":"wait","args":{"browserId":"00000000-0000-4000-8000-000000000001","text":"ready"}}});
    assert!(validate_session(&message, Direction::Outbound).is_ok());
    message["command"]["args"]["url"] = json!("https://example.test");
    assert!(validate_session(&message, Direction::Outbound).is_err());
    message["command"] = json!({"command":"navigate","args":{"browserId":"00000000-0000-4000-8000-000000000001","url":"https://example.test"}});
    assert!(validate_session(&message, Direction::Outbound).is_ok());
    message["command"]["args"]["url"] = json!("file:///private");
    assert!(validate_session(&message, Direction::Outbound).is_err());
}

#[test]
fn selected_commit_rpc_validates_session_and_websocket_boundaries() {
    let request = json!({
        "type":"checkout.commit_selected.request", "cwd":"/repo",
        "paths":["name with spaces.txt", ":(glob)*"], "message":"Summary\n\nBody",
        "requestId":"selected-1",
    });
    let assert_valid = |message: Value, direction| {
        validate_session(&message, direction).unwrap();
        let envelope = json!({"type":"session","message":message});
        parse_envelope(&serde_json::to_vec(&envelope).unwrap(), direction).unwrap();
    };
    assert_valid(request.clone(), Direction::Inbound);
    for (field, value) in [
        ("paths", json!([])),
        ("paths", json!([""])),
        ("paths", json!([4])),
        ("message", json!("")),
        ("message", json!(" \n\t")),
        ("message", Value::Null),
    ] {
        let mut invalid = request.clone();
        invalid[field] = value;
        assert!(validate_session(&invalid, Direction::Inbound).is_err());
        assert!(
            parse_envelope(
                &serde_json::to_vec(&json!({"type":"session","message":invalid})).unwrap(),
                Direction::Inbound,
            )
            .is_err()
        );
    }
    let success = json!({
        "type":"checkout.commit_selected.response",
        "payload":{"cwd":"/repo","success":true,"error":null,"commitSha":"abc123","requestId":"selected-1"},
    });
    assert_valid(success.clone(), Direction::Outbound);
    let mut missing_sha = success;
    missing_sha["payload"]
        .as_object_mut()
        .unwrap()
        .remove("commitSha");
    assert!(validate_session(&missing_sha, Direction::Outbound).is_err());
    assert_valid(
        json!({
            "type":"checkout.commit_selected.response",
            "payload":{"cwd":"/repo","success":false,"error":{"code":"UNKNOWN","message":"Select at least one changed file"},"requestId":"selected-1"},
        }),
        Direction::Outbound,
    );
    // The new operation does not narrow the legacy message/generation contract.
    assert_valid(
        json!({
            "type":"checkout_commit_request","cwd":"/repo","requestId":"legacy",
        }),
        Direction::Inbound,
    );
}

#[test]
fn peer_terminal_requests_preserve_exact_actions_and_require_explicit_reviews() {
    let actions = [
        json!({"kind":"create_terminal","cwd":"/work/a\nb","name":"dev"}),
        json!({"kind":"send_terminal_keys","terminalId":"t","keys":"echo hi\r","literal":true}),
        json!({"kind":"send_terminal_keys","terminalId":"t","keys":" "}),
        json!({"kind":"kill_terminal","terminalId":"t"}),
        json!({"kind":"run_command","cwd":"/work","command":"printf '%s\\n' a\nprintf b\n"}),
        json!({"kind":"run_command","cwd":"/work","command":"true","timeoutSeconds":120}),
    ];
    for action in actions {
        let message = json!({"type":"terminal.peer.perform.request","requestId":"r","action":action,"extension":42});
        assert_update_roundtrip(&message, Direction::Inbound, Some("r"));
        assert_update_rejected(&message, Direction::Outbound);
    }
    for action in [
        Value::Null,
        json!({"kind":"run_command","cwd":"/work"}),
        json!({"kind":"run_command","cwd":"/work","command":"\n \t"}),
        json!({"kind":"run_command","cwd":"/work","command":"x".repeat(32769)}),
        json!({"kind":"run_command","cwd":"/work","command":"true","timeoutSeconds":121}),
        json!({"kind":"run_command","cwd":"/work","command":"true","timeoutSeconds":1.5}),
        json!({"kind":"run_command","cwd":"/work","command":"true","timeoutSeconds":0}),
        json!({"kind":"run_command","cwd":"/work","command":"true","timeoutSeconds":null}),
        json!({"kind":"create_terminal","cwd":" "}),
        json!({"kind":"create_terminal","cwd":"x".repeat(4097)}),
        json!({"kind":"create_terminal","cwd":"/work","name":null}),
        json!({"kind":"send_terminal_keys","terminalId":"t","keys":""}),
        json!({"kind":"send_terminal_keys","terminalId":"t","keys":"x".repeat(16385)}),
        json!({"kind":"send_terminal_keys","terminalId":"t","keys":["Enter"]}),
        json!({"kind":"kill_terminal","terminalId":"t","keys":"Enter"}),
        json!({"kind":"kill_terminal","terminalId":"t","additionalAction":{}}),
    ] {
        assert_update_rejected(
            &json!({"type":"terminal.peer.perform.request","requestId":"r","action":action}),
            Direction::Inbound,
        );
    }
    for request in [
        json!({"type":"terminal.peer.review.request","requestId":"r"}),
        json!({"type":"terminal.peer.review.request","requestId":"r","id":"pending","decision":"approve"}),
        json!({"type":"terminal.peer.review.request","requestId":"r","id":"pending","decision":"deny"}),
    ] {
        assert_update_roundtrip(&request, Direction::Inbound, Some("r"));
    }
    for request in [
        json!({"type":"terminal.peer.review.request","requestId":"r","id":"pending"}),
        json!({"type":"terminal.peer.review.request","requestId":"r","decision":"approve"}),
        json!({"type":"terminal.peer.review.request","requestId":"r","id":"pending","decision":"yes"}),
        json!({"type":"terminal.peer.review.request","requestId":"r","id":null,"decision":null}),
        json!({"type":"terminal.peer.review.request","requestId":"r","id":"","decision":"deny"}),
        json!({"type":"terminal.peer.review.request","requestId":"x".repeat(129)}),
        json!({"type":"terminal.peer.review.request","requestId":"\n"}),
        json!({"type":"terminal.peer.review.request"}),
    ] {
        assert_update_rejected(&request, Direction::Inbound);
    }
}

#[test]
fn peer_terminal_responses_require_exact_outcome_and_review_result_shapes() {
    const PERFORM: &str = "terminal.peer.perform.response";
    const REVIEW: &str = "terminal.peer.review.response";
    let action = json!({"kind":"run_command","cwd":"/work","command":"printf hi\nprintf there"});
    let entry = json!({"id":"pending","source":"peer","action":action});
    for (kind, result, error) in [
        (PERFORM, json!({"exitCode":0,"stdout":"hi\n"}), Value::Null),
        (
            PERFORM,
            Value::Null,
            json!("Denied by destination operator"),
        ),
        (REVIEW, json!({"pending":[entry.clone()]}), Value::Null),
        (REVIEW, json!({"pending":[]}), Value::Null),
        (REVIEW, json!({"accepted":true}), Value::Null),
        (REVIEW, Value::Null, json!("Review expired")),
    ] {
        let message =
            json!({"type":kind,"payload":{"requestId":"r","result":result,"error":error}});
        assert_update_roundtrip(&message, Direction::Outbound, Some("r"));
        assert_update_rejected(&message, Direction::Inbound);
    }
    for kind in [PERFORM, REVIEW] {
        for payload in [
            json!({"requestId":"r","result":{},"error":"Both present"}),
            json!({"requestId":"r","result":null,"error":null}),
            json!({"requestId":"r","result":null,"error":""}),
            json!({"requestId":"r","result":null,"error":{"message":"Wrong type"}}),
            json!({"requestId":"r","result":null}),
            json!({"requestId":"r","error":"No result field"}),
            json!({"result":null,"error":"No request ID"}),
        ] {
            assert_update_rejected(&json!({"type":kind,"payload":payload}), Direction::Outbound);
        }
    }
    for result in [
        json!({}),
        json!({"accepted":false}),
        json!({"accepted":true,"pending":[]}),
        json!({"pending":[{"id":"pending","source":"peer"}]}),
        json!({"pending":[{"id":"pending","action":action}]}),
        json!({"pending":[{"id":"pending","source":"peer","action":{"kind":"run_command","cwd":"/work","command":"true","unreviewed":true}}]}),
        json!({"pending":vec![entry; 33]}),
    ] {
        assert_update_rejected(
            &json!({"type":REVIEW,"payload":{"requestId":"r","result":result,"error":null}}),
            Direction::Outbound,
        );
    }
}

#[test]
fn peer_terminal_review_capability_is_optional_and_legacy_terminal_rpcs_still_validate() {
    for features in [
        json!({"workspaceTerminals":true}),
        json!({"workspaceTerminals":true,"peerTerminalReview":true}),
    ] {
        assert_update_roundtrip(
            &json!({"type":"status","payload":{"status":"server_info","features":features}}),
            Direction::Outbound,
            None,
        );
    }
    for request in [
        json!({"type":"list_terminals_request","requestId":"r"}),
        json!({"type":"capture_terminal_request","requestId":"r","terminalId":"t"}),
        json!({"type":"create_terminal_request","requestId":"r","cwd":"/work"}),
        json!({"type":"kill_terminal_request","requestId":"r","terminalId":"t"}),
    ] {
        assert_update_roundtrip(&request, Direction::Inbound, Some("r"));
    }
}

#[test]
fn reported_host_os_is_optional_and_scoped_to_host_identity() {
    let server_info = json!({"type":"status","payload":{"status":"server_info","serverId":"self"}});
    let row = json!({
        "registrationId":"saved","serverId":"peer","label":"Peer",
        "source":{"id":"peer","key":"key"},"metadata":{},"enabled":true,
        "status":"online","targetDescription":"peer","lastOnlineAt":null,
        "nextRetryAt":null,"error":null
    });
    let directory = json!({"self":{"serverId":"self","label":"Here"},"hosts":[row]});
    let list =
        json!({"type":"hosts.list.response","payload":{"requestId":"r","directory":directory}});
    let changed =
        json!({"type":"hosts.changed","payload":{"subscriptionId":"s","directory":directory}});
    let add = json!({"type":"hosts.add.response","payload":{"requestId":"r","host":row}});
    let update = json!({"type":"hosts.update.response","payload":{"requestId":"r","host":row}});
    let cases = [
        (&server_info, "/payload", None, false),
        (&list, "/payload/directory/self", Some("r"), false),
        (&changed, "/payload/directory/self", None, false),
        (&list, "/payload/directory/hosts/0", Some("r"), true),
        (&changed, "/payload/directory/hosts/0", None, true),
        (&add, "/payload/host", Some("r"), true),
        (&update, "/payload/host", Some("r"), true),
    ];
    for (legacy, path, request_id, nullable) in cases {
        assert_update_roundtrip(legacy, Direction::Outbound, request_id);
        let mut message = legacy.clone();
        for os in ["linux", "macos", "windows", "new_os-2"] {
            message.pointer_mut(path).unwrap()["os"] = json!(os);
            assert_update_roundtrip(&message, Direction::Outbound, request_id);
        }
        message.pointer_mut(path).unwrap()["os"] = Value::Null;
        if nullable {
            assert_update_roundtrip(&message, Direction::Outbound, request_id);
        } else {
            assert_update_rejected(&message, Direction::Outbound);
        }
        for bad in [
            json!(""),
            json!("Windows"),
            json!(" linux"),
            json!("1linux"),
            json!("a/b"),
            json!("linux\n"),
            json!("a".repeat(33)),
            json!(false),
        ] {
            message.pointer_mut(path).unwrap()["os"] = bad;
            assert_update_rejected(&message, Direction::Outbound);
        }
    }
    let unrelated_extension =
        json!({"type":"status","payload":{"status":"future","os":{"retained":true}}});
    assert_update_roundtrip(&unrelated_extension, Direction::Outbound, None);
}

#[test]
fn retired_worktree_requests_and_refusals_remain_wire_compatible() {
    let request = json!({
        "type":"create_paseo_worktree_request","requestId":"old-client",
        "cwd":"/existing/repo","action":"branch-off","worktreeSlug":"feature","refName":"main"
    });
    assert_eq!(
        SessionMessage::parse(request.clone(), Direction::Inbound)
            .unwrap()
            .into_value(),
        request
    );
    for response in [
        json!({"type":"create_paseo_worktree_response","payload":{
            "requestId":"old-client","workspace":null,"setupTerminalId":null,
            "errorCode":"unsupported","error":"Managed worktrees are no longer supported"
        }}),
        json!({"type":"paseo_worktree_archive_response","payload":{
            "requestId":"old-client","success":false,"removedAgents":[],
            "error":{"code":"UNKNOWN","message":"Managed worktrees are no longer supported"}
        }}),
        json!({"type":"paseo_worktree_list_response","payload":{
            "requestId":"old-client","worktrees":[],
            "error":{"code":"UNKNOWN","message":"Managed worktrees are no longer supported"}
        }}),
    ] {
        assert_eq!(
            SessionMessage::parse(response.clone(), Direction::Outbound)
                .unwrap()
                .into_value(),
            response
        );
    }
}
