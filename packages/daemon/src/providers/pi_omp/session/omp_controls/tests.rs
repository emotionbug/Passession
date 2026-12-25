use super::*;
use crate::providers::api::{AgentSession, EventSink, LaunchContext, ProviderSpec};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use std::{
    collections::BTreeMap,
    io::{self, BufRead},
    path::Path,
    time::Duration,
};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

const FIXTURE_FILTER: &str = "omp_controls::tests::fake_native_omp";
const MODEL_SWITCH_FIXTURE: &str = "--psess-model-switch-fixture";
const CLEAR_REFUSED_FIXTURE: &str = "--psess-clear-refused-fixture";
const LOCAL_HANDOFF_FIXTURE: &str = "--psess-local-handoff-fixture";
const INTERRUPT_FIXTURE: &str = "--psess-interrupt-fixture";
const PAUSE_FIXTURE: &str = "--psess-pause-fixture";
const DEFERRED_PICKER: &str = "--psess-deferred-picker";

#[test]
#[ignore = "subprocess protocol fixture"]
fn fake_native_omp() {
    let Some(root) = std::env::var_os("PSESS_FAKE_OMP_ROOT").map(std::path::PathBuf::from) else {
        return;
    };
    let args = std::env::var("PSESS_FAKE_OMP_ARGS").unwrap();
    let arg = |flag| args.lines().skip_while(|part| *part != flag).nth(1);
    let secondary = arg("--session").is_some();
    let owner = root.join("exclusive-owner");
    let exclusive = args
        .lines()
        .any(|arg| arg == "--psess-exclusive-session-fixture");
    if exclusive {
        if arg("--approval-mode") == Some("write") && root.join("reject-write").exists() {
            return;
        }
        std::fs::File::create_new(&owner).expect("OMP writer already owns the session");
    }
    if args.lines().any(|arg| {
        matches!(arg, "--no-ui" | "--no-extensions" | "--trusted-extension")
            || arg.starts_with("--trusted-extension=")
    }) {
        assert!(
            arg("--extension").is_none(),
            "must not inject the account extension"
        );
    }
    let bridge = arg("--extension")
        .and_then(|path| {
            let source = std::fs::read_to_string(path).unwrap();
            source
                .lines()
                .find_map(|line| line.strip_prefix("const command = \"")?.strip_suffix("\";"))
                .map(str::to_owned)
        })
        .filter(|_| std::env::var_os("PSESS_FAKE_OMP_NO_ACCOUNTS").is_none());
    let model_switch = args.lines().any(|arg| arg == MODEL_SWITCH_FIXTURE);
    let session_controls = args.lines().any(|arg| arg == "--psess-session-controls");
    let pause_fixture = args.lines().any(|arg| arg == PAUSE_FIXTURE);
    let deferred_picker = args.lines().any(|arg| arg == DEFERRED_PICKER);
    let catalog_bridge = model_switch.then(|| std::env::var(launch::CATALOG_COMMAND_ENV).unwrap());
    let mut cached_model_loaded = false;
    let mut absent_model_requests = 0;
    let mut file = root.join("source.jsonl");
    let header = arg("--session")
        .filter(|path| Path::new(path) == file.as_path())
        .and_then(|_| std::fs::read_to_string(&file).ok())
        .and_then(|text| serde_json::from_str::<Value>(text.lines().next()?).ok());
    let mut native_id = header
        .as_ref()
        .and_then(|h| h["id"].as_str())
        .unwrap_or("source");
    if let Some(source) = arg("--fork") {
        assert!(
            !secondary,
            "resuming a leased source creates a continuation"
        );
        assert_eq!(Path::new(source), file);
        assert_eq!(arg("--session-id"), None);
        let stage = Path::new(arg("--session-dir").unwrap());
        native_id = "whole";
        file = stage.join("whole.jsonl");
        let header = json!({"type":"session","cwd":root,"id":native_id,
            "parentSession":"source","forkTrigger":"fork"});
        std::fs::write(&file, format!("{header}\n")).unwrap();
        std::fs::create_dir(file.with_extension("")).unwrap();
        std::fs::write(file.with_extension("").join("1.log"), "whole spill").unwrap();
    }
    let mut provider = if model_switch { "kiro-http" } else { "kiro" };
    let mut level = arg("--thinking").unwrap_or_else(|| {
        if secondary && root.join("selector-auto").exists() {
            "auto"
        } else {
            "low"
        }
    });
    let mut controls =
        json!({"precise_mode":false,"wait_watchdog":false,"preset":"Work","cancelCompaction":true});
    if session_controls && bridge.is_some() {
        let initial: Value =
            serde_json::from_str(&std::env::var("PSESS_OMP_INITIAL_CONTROLS").unwrap()).unwrap();
        for id in ["precise_mode", "wait_watchdog"] {
            controls[id] = initial[id].clone();
        }
        let overlay: Value =
            serde_json::from_slice(&std::fs::read(arg("--config").unwrap()).unwrap()).unwrap();
        controls["text_tool_calls"] =
            json!(overlay["tools"]["textToolCalls"].as_bool().unwrap_or(true));
        controls["pasteFiles"] = json!(true);
        controls["pasteAutoFileThreshold"] = json!(2);
    }
    if pause_fixture {
        controls["paused"] = json!(false);
    }
    let mut queued_compaction = true;
    let mut context_tokens = None::<u32>;
    let mut previous_prompt = Value::Null;
    let mut queue_prompt = false;
    let mut pending_steer_ack = None;
    let mut pending_steer = std::collections::VecDeque::new();
    let mut workers = std::collections::BTreeSet::new();
    let interrupt_fixture = args.lines().any(|arg| arg == INTERRUPT_FIXTURE);
    let mut old_child = interrupt_fixture;
    let mut finishing_child = false;
    let mut replacement = false;
    let mut redirected = false;
    let mut cancelled_jobs = false;
    let mut abort_count = 0;
    let mut fanout = false;
    let mut finish_fanout = false;
    let mut canceled_workers = Vec::new();
    let mut pending_question = false;
    let mut retrying = false;
    let mut compacting = false;
    let mut fast = false;
    let modern_controls = args.lines().any(|arg| arg == "--psess-modern-controls");
    let mut planning = false;
    let removed_model = secondary && root.join("kiro-removed").is_file();
    if removed_model {
        assert_eq!(arg("--session").map(Path::new), Some(file.as_path()));
        if let Some(requested) = arg("--model") {
            if requested != "replacement/one" {
                eprintln!("Unknown replacement model");
                return;
            }
        } else if !std::fs::read_to_string(&file)
            .unwrap()
            .contains("\"model\":\"replacement/one\"")
        {
            println!(
                "{}",
                json!({"type":"notice","level":"error","source":"session-model-restore",
                "message":"Could not restore model kiro/one"})
            );
            return;
        }
        provider = "replacement";
    }
    if let Some(path) = arg("--session").filter(|path| path.ends_with("imported-fork.jsonl")) {
        assert_eq!(arg("--approval-mode"), Some("always-ask"));
        assert_eq!(arg("--thinking"), None);
        native_id = "imported-fork";
        file = path.into();
        provider = "initial";
        level = "high";
    }
    let mut account = Some(22);
    let mut signed_out = false;
    let mut models_changed = false;
    let mut login = None;
    let mut bash = None;
    let mut btw = None;
    // Simulate replacing a 19.8.3 process with a pre-19.8.3 binary on resume.
    let local_handoff_rpc = !secondary && args.lines().any(|arg| arg == LOCAL_HANDOFF_FIXTURE);
    let mut removed = false;
    let mut promoted = false;
    let mut todo_phases = json!([]);
    let mut is_settled = Some(true);
    let mut terminal_polls = None;
    let mut fixture_usage = None;
    let notice =
        |id, text| json!({"type":"extension_ui_request","method":"notify","id":id,"message":text});
    let respond = |q: &Value, data: Value| {
        println!(
            "{}",
            json!({"type":"response","command":q["type"],"id":q["id"],"success":true,"data":data})
        )
    };
    let error = |q: &Value, message: &str| {
        println!(
            "{}",
            json!({"type":"response","command":q["type"],"id":q["id"],"success":false,"error":message})
        )
    };
    let command_list = || {
        let mut commands = vec![
            json!({"name":"todo","source":"builtin"}),
            json!({"name":"switch","source":"builtin"}),
            json!({"name":"move","source":"builtin","aliases":["relocate"]}),
            json!({"name":"mcp","source":"builtin"}),
            json!({"name":"cd","source":"builtin"}),
            json!({"name":"wt","source":"builtin"}),
            json!({"name":"worktree","source":"builtin"}),
            json!({"name":"add-dir","source":"builtin"}),
            json!({"name":"kiro-accounts","source":"extension"}),
            json!({"name":"session","source":"builtin"}),
        ];
        if modern_controls {
            commands.push(json!({"name":"plan","source":"builtin"}));
        }
        if pause_fixture {
            commands.push(json!({"name":"pause","source":"builtin"}));
            commands.push(json!({"name":"resume","source":"builtin","input":{"hint":"[session]"}}));
        }
        if root.join("new-builtin").exists() {
            commands.push(json!({"name":"future","aliases":["ft"],"source":"builtin"}));
        }
        if root.join("reload-supported").exists() {
            commands.push(
                json!({"name":"reload","source":"builtin","aliases":["refresh"],
                "input":{"hint":"[tree] [keep]"}}),
            );
        } else if session_controls {
            commands.push(json!({"name":"refresh","source":"builtin"}));
            commands.push(json!({"name":"reload-plugins","source":"builtin"}));
        } else {
            commands.push(json!({"name":"reload","source":"extension"}));
        }
        if !args.lines().any(|arg| arg == "--psess-no-compact") {
            commands.push(json!({"name":"compact","source":"builtin"}));
        }
        if let Some(bridge) = &bridge {
            commands.push(json!({"name":bridge,"source":"extension"}));
        }
        if let Some(catalog_bridge) = &catalog_bridge {
            commands.push(json!({"name":catalog_bridge,"source":"extension"}));
        }
        commands
    };
    let account_result = |provider: &str, account: Option<u64>, signed_out: bool| {
        let accounts = match provider {
            "kiro" if !signed_out => {
                json!([{"id":11,"label":"First account"},{"id":22,"label":"Second account"}])
            }
            "openai-codex" => json!([{"id":31,"label":"Codex account"}]),
            _ => json!([]),
        };
        let mut result = json!({"explicit":account,"accounts":accounts});
        if session_controls {
            result["usage"] = json!({"active":account,"totalTokens":20,"models":[]});
        }
        result
    };
    let startup_account = json!({"requestId":bridge,"sessionId":native_id,"provider":provider,
        "result":account_result(provider, account, signed_out)});
    let release_account = || {
        println!(
            "{}",
            notice(
                "accounts",
                format!("PSESS_COMMAND_RESULT {startup_account}")
            )
        );
    };
    if let Some(key) = &bridge {
        let mut registration =
            json!({"requestId":key,"sessionId":native_id,"provider":provider,"controls":{}});
        if session_controls {
            registration["controls"] = controls.clone();
        }
        if pause_fixture {
            registration["controls"]["paused"] = json!(false);
        }
        println!(
            "{}",
            notice("registered", format!("PSESS_COMMAND_RESULT {registration}"))
        );
        if !deferred_picker {
            release_account();
        }
    }
    println!("{}", json!({"type":"ready"}));
    let child_stream = args.lines().any(|s| s == "--psess-child-stream");
    if child_stream && !secondary {
        println!(
            "{}",
            json!({"type":"psess_omp_child","key":bridge,"ready":true})
        );
    }
    let mut child_level = Value::Null;
    let job_token = uuid::Uuid::new_v4();
    let inventory = |jobs: Value| {
        println!(
            "{}",
            json!({"type":"extension_ui_request","method":"setStatus","id":"inventory",
                "statusKey":bridge,"statusText":jobs.to_string()})
        );
    };
    if args.lines().any(|arg| arg == "--psess-background-fixture") {
        let jobs = json!({"running":[{"jobId":"tests","token":job_token,"type":"bash","description":"Run tests",
            "command":"cargo test","status":"running","startedAtMs":1777777777000i64}],"recent":[]});
        inventory(jobs.clone());
        inventory(jobs);
    }
    if args
        .lines()
        .any(|arg| arg == "--psess-extension-ui-fixture")
    {
        let (key, text) = if arg("--approval-mode") == Some("always-ask") {
            ("fresh", "new process")
        } else {
            ("old", "previous process")
        };
        println!(
            "{}",
            json!({"type":"extension_ui_request","method":"setStatus","id":"startup",
                "statusKey":key,"statusText":text})
        );
    }
    for line in io::stdin().lock().lines() {
        let q: Value = serde_json::from_str(&line.unwrap()).unwrap();
        let native_command = q["type"].as_str().unwrap();
        match native_command {
            "get_state" => {
                let steering = if removed {
                    json!(["claimed", "same", "same"])
                } else {
                    json!(["claimed", "same", "same", "unique"])
                };
                let follow_up = if promoted {
                    json!(["other"])
                } else {
                    json!(["other", "promote me"])
                };
                let effective = if level == "auto" { "high" } else { level };
                let mut state = json!({"sessionId":native_id,"sessionFile":file,"model":{"provider":provider,"id":"one","reasoning":true},"isStreaming":false,"isCompacting":false,"thinkingLevel":effective,
                    "configuredThinkingLevel":level,"thinkingLevels":["off","auto","low","high","persistent","deep-next"],
                    "steeringMode":"all","followUpMode":"one-at-a-time","queuedMessages":{"steering":steering,"followUp":follow_up,"liveSteered":1},"todoPhases":todo_phases});
                if let Some(settled) = is_settled {
                    state["isSettled"] = json!(settled);
                }
                if local_handoff_rpc {
                    state["planModeEnabled"] = json!(false);
                }
                if let Some(polls) = terminal_polls.as_mut() {
                    *polls += 1;
                    if *polls == 2 {
                        println!("{}", notice("terminal-poll", "Still unsettled".into()));
                    }
                }
                if modern_controls {
                    state["fastModeEnabled"] = json!(false);
                    state["fastModeActive"] = json!(true);
                    state["fastModeSupported"] = json!(false);
                    state["planModeEnabled"] = json!(planning);
                }
                if native_id == "imported-fork" {
                    state["fastModeEnabled"] = json!(fast);
                    state["fastModeActive"] = json!(fast);
                }
                respond(&q, state);
            }
            "get_session_stats" if context_tokens.is_some() => {
                respond(
                    &q,
                    json!({"tokens":{"input":42000},"cost":0.25,
                    "contextUsage":{"tokens":context_tokens,"contextWindow":100000}}),
                );
            }
            "get_session_stats" if fixture_usage.is_some() => {
                let input = fixture_usage.as_mut().unwrap();
                *input += 1;
                respond(&q, json!({"tokens":{"input":input,"output":2}}));
            }
            "set_event_filter" => respond(&q, json!({"messageUpdates":"delta"})),
            "get_available_commands" if deferred_picker => {
                panic!("session startup must not request a command catalog")
            }
            "get_available_commands" if root.join("catalog-unavailable").exists() => {
                error(&q, "Command catalog temporarily unavailable")
            }
            "get_available_commands" => respond(&q, json!({"commands":command_list()})),
            "get_available_models" => {
                let mut models = vec![json!({"provider":provider,"id":"one","name":"One"})];
                if native_id == "imported-fork" {
                    models.push(json!({"provider":"kiro","id":"one","name":"Inherited"}));
                }
                if model_switch && provider != "kiro-existing-team" {
                    models.push(
                        json!({"provider":"kiro-existing-team","id":"one","name":"Existing pin"}),
                    );
                }
                if models_changed {
                    models.push(
                        json!({"provider":"kiro-work-team","id":"two","name":"Pinned model"}),
                    );
                }
                respond(&q, json!({"models":models}));
            }
            "set_model" if removed_model => {
                assert_eq!(q["provider"], "replacement");
                assert_eq!(q["modelId"], "one");
                use std::io::Write;
                let mut saved = std::fs::OpenOptions::new()
                    .append(true)
                    .open(&file)
                    .unwrap();
                writeln!(
                    saved,
                    "{}",
                    json!({"type":"model_change","id":"choice","parentId":"question",
                    "model":"replacement/one","role":"default"})
                )
                .unwrap();
                respond(&q, json!({"provider":provider,"id":"one"}));
            }
            "set_model" if native_id == "imported-fork" => {
                assert_eq!(q["provider"], "kiro");
                assert_eq!(q["modelId"], "one");
                provider = "kiro";
                respond(&q, Value::Null);
            }
            "set_model" if model_switch => {
                assert_eq!(q["modelId"], "one");
                match q["provider"].as_str().unwrap() {
                    "kiro-existing-team" => provider = "kiro-existing-team",
                    "kiro-ignored-team" => {}
                    "kiro-work-team" if cached_model_loaded => provider = "kiro-work-team",
                    "kiro-work-team" => {
                        error(&q, "Model not found: kiro-work-team/one");
                        continue;
                    }
                    "kiro-absent-team" => {
                        absent_model_requests += 1;
                        assert_eq!(
                            absent_model_requests, 1,
                            "unsupported refresh must not retry"
                        );
                        error(&q, "Model not found: kiro-absent-team/one");
                        continue;
                    }
                    "kiro-denied-team" => {
                        error(&q, "No API key for kiro-denied-team/one");
                        continue;
                    }
                    _ => panic!("unexpected model switch: {q}"),
                }
                respond(&q, json!({"provider":provider,"id":"one"}));
            }
            "set_fast_mode" if native_id == "imported-fork" => {
                assert_eq!(q["enabled"], true);
                fast = true;
                respond(&q, json!({"enabled":fast,"active":fast}));
            }
            "get_login_providers" => respond(
                &q,
                json!({"providers":[{"id":"kiro","name":"Kiro","available":true}]}),
            ),
            "get_logout_accounts" => {
                assert_eq!(q["providerId"], "kiro");
                respond(
                    &q,
                    json!({"accounts":[{"credentialId":22,"type":"oauth","label":"Second account","active":true}]}),
                );
            }
            "login" if q["providerId"] == "kiro" => {
                println!(
                    "{}",
                    json!({"type":"extension_ui_request","method":"open_url","id":"open","url":"https://example.invalid/login"})
                );
                println!(
                    "{}",
                    json!({"type":"extension_ui_request","method":"input","id":"paste","title":"Paste redirect URL","placeholder":"URL"})
                );
                login = Some(q);
            }
            "login" => error(
                &q,
                "This provider requires a secret input unsupported in RPC mode",
            ),
            "fixture_permission" => {
                pending_question = true;
                println!(
                    "{}",
                    json!({"type":"extension_ui_request","method":"confirm",
                    "id":"old-approval","title":"Run old tool?"})
                );
                respond(&q, Value::Null);
            }
            "extension_ui_response" if q["id"] == "stale-question" => {
                assert_eq!(q["cancelled"], true);
                println!("{}", notice("stale", "Late dialog declined".into()));
            }
            "extension_ui_response" if deferred_picker && q["id"] == "old-approval" => {
                assert!(pending_question && queue_prompt);
                assert_eq!(q["cancelled"], true);
                pending_question = false;
                release_account();
            }
            "extension_ui_response" if q["id"] == "old-approval" => {
                assert!(pending_question && redirected);
                assert_eq!(q["cancelled"], true);
                pending_question = false;
                println!("{}", notice("denied", "Previous request declined".into()));
            }
            "fixture_retry" => {
                retrying = true;
                println!(
                    "{}",
                    json!({"type":"auto_retry_start","attempt":1,"maxAttempts":3,
                    "delayMs":30000,"errorMessage":"Rate limit"})
                );
                respond(&q, Value::Null);
            }
            "extension_ui_response" => {
                assert_eq!(q["id"], "paste");
                assert_eq!(q["value"], "fixture-auth-code");
                models_changed = true;
                respond(&login.take().unwrap(), json!({"providerId":"kiro"}));
            }
            "logout" => {
                assert_eq!(q["credentialId"], 22);
                account = None;
                signed_out = true;
                models_changed = false;
                respond(&q, json!({}));
            }
            "prompt"
                if modern_controls
                    && matches!(q["message"].as_str(), Some("/plan on" | "/plan off")) =>
            {
                if !root.join("plan-refused").exists() {
                    planning = q["message"] == "/plan on";
                }
                respond(&q, json!({"agentInvoked":false}));
            }
            "prompt"
                if q["message"] == "queue fixture"
                    || q["message"]
                        .as_str()
                        .is_some_and(|m| m.starts_with("queue fixture\n\n")) =>
            {
                if deferred_picker {
                    assert!(secondary);
                    assert_eq!(controls["wait_watchdog"], false);
                    assert_eq!(controls["precise_mode"], true);
                }
                queue_prompt = true;
                respond(&q, json!({"agentInvoked":true}));
                println!("{}", json!({"type":"agent_start"}));
                println!(
                    "{}",
                    json!({"type":"message_end","message":{
                    "role":"user","content":q["message"],"timestamp":42}})
                );
            }
            "steer" if interrupt_fixture && q["message"] == "redirect" => {
                assert!(old_child && !cancelled_jobs);
                redirected = true;
                if pending_question {
                    println!(
                        "{}",
                        json!({"type":"extension_ui_request","method":"input",
                        "id":"new-question","title":"New instructions?"})
                    );
                }
                println!("{}", json!({"type":"agent_start"}));
                println!("{}", json!({"type":"turn_start"}));
                println!(
                    "{}",
                    json!({"type":"message_end","message":{"role":"user","content":"redirect","steering":true}})
                );
                println!(
                    "{}",
                    json!({"type":"subagent_lifecycle","payload":{
                    "id":"next","parentToolCallId":"new-call","status":"started"}})
                );
                respond(&q, Value::Null);
            }
            "steer" if (queue_prompt || interrupt_fixture) && q["message"] == "refuse" => {
                error(&q, "Rejected by the native input handler");
            }
            "steer" if queue_prompt && q["message"] == "finish before ack" => {
                println!(
                    "{}",
                    json!({"type":"message_end","message":{
                    "role":"user","content":q["message"],"steering":true}})
                );
                println!(
                    "{}",
                    json!({"type":"agent_end","isTerminal":true,"messages":[]})
                );
                println!("{}", notice("finished", "Terminal frame sent".into()));
                queue_prompt = false;
                pending_steer_ack = Some(q);
            }
            "fixture_ack_finished_steer" => {
                respond(&pending_steer_ack.take().unwrap(), Value::Null);
                respond(&q, Value::Null);
            }
            "steer" if queue_prompt => {
                pending_steer.push_back(q["message"].clone());
                println!(
                    "{}",
                    json!({"type":"queue_update","steering":pending_steer})
                );
                respond(&q, Value::Null);
            }
            "fixture_read_steer" => {
                let text = pending_steer.pop_front().unwrap();
                println!(
                    "{}",
                    json!({"type":"message_end","message":{"role":"user","content":text,"steering":true}})
                );
                println!(
                    "{}",
                    json!({"type":"queue_update","steering":pending_steer})
                );
                respond(&q, Value::Null);
            }
            "abort_and_restore_queue" => {
                assert!(bash.is_none(), "do not abort an unrelated idle shell");
                abort_count += 1;
                if args.lines().any(|arg| arg == "--psess-stale-stop") {
                    respond(
                        &json!({"id":"expired","type":"abort_and_restore_queue"}),
                        Value::Null,
                    );
                    respond(&json!({"id":q["id"],"type":"steer"}), Value::Null);
                    let text = pending_steer.pop_front().unwrap();
                    println!(
                        "{}",
                        json!({"type":"message_end","message":{
                        "role":"user","content":text,"steering":true}})
                    );
                }
                if std::mem::take(&mut compacting) {
                    println!(
                        "{}",
                        json!({"type":"manual_compaction_end","aborted":true,
                        "errorMessage":"Compaction aborted"})
                    );
                }
                if std::mem::take(&mut retrying) {
                    println!(
                        "{}",
                        json!({"type":"auto_retry_end","success":false,
                        "attempt":1,"finalError":"Retry cancelled"})
                    );
                }
                if fanout {
                    let id = format!("worker-{}", workers.len());
                    workers.insert(id.clone());
                    println!(
                        "{}",
                        json!({"type":"subagent_lifecycle","payload":{
                        "id":id,"parentToolCallId":"spawn","status":"started"}})
                    );
                    finish_fanout = true;
                }
                if abort_count > 1 {
                    println!("{}", notice("late", "Late continuation aborted".into()));
                }
                let mut restored = json!({"steering":[],"followUp":[]});
                if !pending_steer.is_empty() {
                    restored["steering"] = pending_steer
                        .drain(..)
                        .map(|text| json!({"text":text,"images":[{"data":"private-bytes"}]}))
                        .collect();
                    restored["followUp"] = json!([{"text":"another message"}]);
                    println!(
                        "{}",
                        json!({"type":"queue_update","steering":[],"followUp":[]})
                    );
                    println!(
                        "{}",
                        json!({"type":"agent_end","isTerminal":true,"messages":[
                        {"role":"assistant","stopReason":"aborted","content":[]}]})
                    );
                }
                queue_prompt = false;
                respond(&q, restored);
            }
            "branch" => {
                assert_eq!(q["entryId"], "second");
                native_id = "rewound";
                file = root.join("rewound.jsonl");
                let header = json!({"type":"session","version":3,"id":native_id,"cwd":root});
                let first = json!({"type":"message","id":"first","parentId":null,
                    "message":{"role":"user","timestamp":41,"content":"queue fixture"}});
                std::fs::write(&file, format!("{header}\n{first}\n")).unwrap();
                respond(&q, json!({"cancelled":false,"text":"queue fixture"}));
            }
            "prompt"
                if q["message"] == "/compact" || q["message"] == "/compact preserve  paths" =>
            {
                respond(&q, json!({"agentInvoked":false}));
                println!("{}", json!({"type":"manual_compaction_start"}));
                if interrupt_fixture {
                    assert_eq!(q["message"], "/compact preserve  paths");
                    compacting = true;
                } else {
                    println!(
                        "{}",
                        json!({"type":"manual_compaction_end","aborted":false,
                        "skipped":true,"errorMessage":"Nothing to compact (session too small)"})
                    );
                }
            }
            "prompt" if queue_prompt && q["streamingBehavior"] == "followUp" => {
                let result = match q["message"].as_str().unwrap() {
                    "/mcp reload" => "MCP runtime reload requested.",
                    "/mcp list" => "Configured MCP servers",
                    "/mcp fail" => {
                        error(&q, "MCP runtime refused reload");
                        continue;
                    }
                    "/future keep  spacing" => "Future command executed",
                    "/future task" => {
                        println!(
                            "{}",
                            json!({"type":"queue_update","steering":pending_steer,
                            "followUp":["task"]})
                        );
                        respond(&q, Value::Null);
                        continue;
                    }
                    "/future agent" => {
                        respond(&q, json!({"agentInvoked":true}));
                        continue;
                    }
                    "/future silent" => {
                        respond(&q, json!({"agentInvoked":false}));
                        continue;
                    }
                    _ => panic!("Unrecognized or unsafe command reached OMP: {q}"),
                };
                println!("{}", json!({"type":"command_output","text":result}));
                respond(&q, json!({"agentInvoked":false}));
            }
            "prompt" if q["message"] == "/reload-plugins" => {
                assert!(session_controls);
                println!(
                    "{}",
                    json!({"type":"command_output","text":"Reloaded plugin skills."})
                );
                respond(&q, json!({"agentInvoked":false}));
            }
            "prompt"
                if q["message"]
                    .as_str()
                    .is_some_and(|m| m.starts_with("/reload")) =>
            {
                assert!(root.join("reload-supported").exists());
                let mut commands = command_list();
                commands.push(json!({"name":"new-skill","source":"skill"}));
                println!(
                    "{}",
                    json!({"type":"available_commands_update","commands":commands})
                );
                let text = match q["message"].as_str().unwrap() {
                    "/reload" => "Applied held changes.",
                    "/reload keep" => "Held for the warm prompt cache.",
                    "/reload tree" => "Reloaded 1 subagent.",
                    "/reload tree keep" => "Kept cache.\nReloaded 1 subagent.",
                    _ => panic!("invalid reload: {q}"),
                };
                println!("{}", json!({"type":"command_output","text":text}));
                respond(&q, json!({"agentInvoked":false}));
            }
            "prompt" if q["message"] == "/refresh" => {
                assert!(session_controls);
                println!(
                    "{}",
                    json!({"type":"command_output","text":"Applied held changes."})
                );
                respond(&q, json!({"agentInvoked":false}));
            }
            "prompt" if q["message"] == "/handoff --local" => {
                assert!(!local_handoff_rpc);
                println!(
                    "{}",
                    json!({"type":"command_output","text":"Local handoff: local/0.log"})
                );
                respond(&q, json!({"agentInvoked":false}));
            }
            "prompt" if q["message"] == "cost cap" || q["message"] == "aborted" => {
                respond(&q, Value::Null);
                if !previous_prompt.is_null() {
                    println!(
                        "{}",
                        json!({"type":"prompt_result","id":previous_prompt,
                        "agentInvoked":false,"status":"error","error":{"message":"late failure"}})
                    );
                }
                previous_prompt = q["id"].clone();
                let mut result = json!({"type":"prompt_result","id":q["id"],"agentInvoked":true,"status":"aborted"});
                if q["message"] == "cost cap" {
                    result["status"] = json!("error");
                    result["error"] = json!({"message":"Spend limit reached","code":"cost_cap","retryable":false});
                }
                println!("{result}");
            }
            "prompt" if q["message"] == "/failed-local" => {
                respond(&q, Value::Null);
                println!(
                    "{}",
                    json!({"type":"prompt_result","id":q["id"],"agentInvoked":false,
                    "status":"error","error":{"message":"Missing extension argument","retryable":false}})
                );
            }
            "prompt"
                if q["message"] == "no assistant" || q["message"] == "empty provider error" =>
            {
                respond(&q, Value::Null);
                println!("{}", json!({"type":"agent_start"}));
                if q["message"] == "no assistant" {
                    println!(
                        "{}",
                        json!({"type":"message_end","message":{
                        "role":"user","content":q["message"]}})
                    );
                }
                let mut messages = json!([]);
                if q["message"] == "empty provider error" {
                    messages = json!([{"role":"assistant","stopReason":"error",
                        "content":[{"type":"thinking","thinking":"private reasoning"}]}]);
                }
                println!(
                    "{}",
                    json!({"type":"agent_end","isTerminal":true,"messages":messages})
                );
            }
            "prompt"
                if matches!(
                    q["message"].as_str(),
                    Some("pause fixture" | "legacy fixture")
                ) =>
            {
                let paused = q["message"] == "pause fixture";
                is_settled = paused.then_some(false);
                respond(&q, json!({"agentInvoked":true}));
                println!("{}", json!({"type":"agent_start"}));
                println!("{}", json!({"type":"turn_start"}));
                let mut end = json!({"type":"agent_end","messages":[{"role":"assistant","stopReason":"stop"}]});
                if paused {
                    end["isTerminal"] = json!(false);
                    end["yielded"] = json!(true);
                    end["awaitingAsyncWork"] = json!(true);
                }
                println!("{end}");
                if paused {
                    println!(
                        "{}",
                        json!({"type":"prompt_result","id":q["id"],"agentInvoked":true,"status":"completed"})
                    );
                    println!("{}", notice("pause", "Waiting for async work".into()));
                }
            }
            "fixture_resume" => {
                println!("{}", json!({"type":"agent_start"}));
                println!("{}", json!({"type":"turn_start"}));
                respond(&q, Value::Null);
            }
            "fixture_terminal" => {
                terminal_polls = Some(0);
                println!(
                    "{}",
                    json!({"type":"agent_end","isTerminal":true,"yielded":true,
                    "messages":[{"role":"assistant","stopReason":"stop"}]})
                );
                respond(&q, Value::Null);
            }
            "fixture_settle" => {
                terminal_polls = None;
                is_settled = Some(true);
                fixture_usage = Some(4u32);
                println!("{}", json!({"type":"session_settled"}));
                respond(&q, Value::Null);
            }
            "fixture_child_stream" => {
                let payload = |text: &str| {
                    json!({"id":"parent.nested","parentToolCallId":"task-1",
                        "event":{"type":"message_end","message":{"role":"assistant",
                        "content":[{"type":"text","text":text}]}}})
                };
                println!(
                    "{}",
                    json!({"type":"subagent_lifecycle","payload":{"id":"parent.nested",
                        "parentToolCallId":"task-1","status":"started"}})
                );
                println!(
                    "{}",
                    json!({"type":"psess_omp_child","key":"other","payload":payload("wrong session")})
                );
                // A late announcement after restart cannot change the chosen route.
                println!(
                    "{}",
                    json!({"type":"psess_omp_child","key":bridge,"ready":true})
                );
                println!(
                    "{}",
                    json!({"type":"psess_omp_child","key":bridge,"payload":payload("projected")})
                );
                if child_level == "events" {
                    println!(
                        "{}",
                        json!({"type":"subagent_event","payload":payload("native")})
                    );
                }
                println!(
                    "{}",
                    json!({"type":"subagent_lifecycle","payload":{"id":"parent.nested",
                        "parentToolCallId":"task-1","status":"completed"}})
                );
                respond(&q, Value::Null);
            }
            "fixture_child_result" => {
                println!(
                    "{}",
                    json!({"type":"subagent_progress","payload":{
                    "progress":{"id":"child-42","status":"running","description":"old result"}}})
                );
                println!(
                    "{}",
                    json!({"type":"subagent_event","payload":{"id":"child-42",
                    "event":{"type":"message_end","message":{"role":"assistant",
                    "content":[{"type":"text","text":"old result"}]}}}})
                );
                println!(
                    "{}",
                    json!({"type":"message_end","message":{"role":"custom","display":true,
                    "customType":"async-result","content":"old result","details":{"jobs":[
                        {"type":"task","agentId":"child-42","status":"completed"}]}}})
                );
                if abort_count > 0 {
                    println!("{}", json!({"type":"agent_start"}));
                    println!("{}", json!({"type":"turn_start"}));
                    println!(
                        "{}",
                        json!({"type":"extension_ui_request","method":"confirm",
                        "id":"stale-question","title":"Resume the interrupted run?"})
                    );
                }
                respond(&q, Value::Null);
            }
            "fixture_fanout" => {
                fanout = true;
                println!(
                    "{}",
                    json!({"type":"tool_execution_start","toolCallId":"spawn",
                    "toolName":"task","args":{}})
                );
                for i in 1..q["registered"].as_u64().unwrap() {
                    workers.insert(format!("worker-{}", i - 1));
                }
                for id in std::iter::once("child-42").chain(workers.iter().map(String::as_str)) {
                    println!(
                        "{}",
                        json!({"type":"subagent_lifecycle","payload":{
                        "id":id,"parentToolCallId":"spawn","status":"started"}})
                    );
                }
                println!("{}", notice("ready", "Partial roster registered".into()));
                respond(&q, Value::Null);
            }
            "fixture_late_worker" => {
                workers.insert("late-worker".to_owned());
                replacement = true;
                println!(
                    "{}",
                    json!({"type":"subagent_lifecycle","payload":{
                    "id":"child-42","parentToolCallId":"replacement","status":"started"}})
                );
                println!(
                    "{}",
                    json!({"type":"subagent_lifecycle","payload":{
                    "id":"late-worker","parentToolCallId":"spawn","status":"started"}})
                );
                respond(&q, Value::Null);
            }
            "fixture_start_children" => {
                for i in 0..q["workers"].as_u64().unwrap_or(0) {
                    workers.insert(format!("worker-{i}"));
                }
                for id in ["child-42", "missing-child"]
                    .into_iter()
                    .chain(workers.iter().map(String::as_str))
                {
                    println!(
                        "{}",
                        json!({"type":"subagent_lifecycle","payload":{"id":id,"status":"started"}})
                    );
                }
                respond(&q, Value::Null);
            }
            "prompt"
                if q["message"] == "prompt during shell"
                    || q["message"]
                        .as_str()
                        .is_some_and(|text| text.starts_with("<psess-system ")) =>
            {
                let message = q["message"].as_str().unwrap();
                if message == "prompt during shell" {
                    assert!(bash.is_some(), "shell must still be awaiting a stop");
                } else {
                    assert!(message.contains("source-agent-id="));
                    assert!(message.contains("/queue"));
                    println!(
                        "{}",
                        notice(
                            "provenance",
                            "Native fixture received the agent envelope".into()
                        )
                    );
                }
                respond(&q, json!({"agentInvoked":true}));
                println!("{}", json!({"type":"agent_start"}));
                println!(
                    "{}",
                    json!({"type":"message_end","message":{"role":"user","content":message,"id":"fake-user"}})
                );
                println!(
                    "{}",
                    json!({"type":"agent_end","messages":[{"role":"assistant","content":[],"stopReason":"stop"}]})
                );
                println!(
                    "{}",
                    json!({"type":"prompt_result","id":q["id"],"agentInvoked":true})
                );
            }
            "prompt" => {
                let (name, args) = slash(q["message"].as_str().unwrap()).unwrap();
                respond(&q, Value::Null);
                if name == "hold_extension" {
                    println!("{}", notice("hold", "Extension waiting".into()));
                    continue;
                }
                if catalog_bridge.as_deref() == Some(name) {
                    let payload: Value =
                        serde_json::from_slice(&URL_SAFE_NO_PAD.decode(args).unwrap()).unwrap();
                    assert_eq!(payload["modelId"], "one");
                    let refreshed = match payload["provider"].as_str().unwrap() {
                        "kiro-work-team" => {
                            assert!(!cached_model_loaded);
                            cached_model_loaded = root.join("named-account-cache").is_file();
                            cached_model_loaded
                        }
                        "kiro-absent-team" => false,
                        _ => panic!("unexpected catalog refresh: {payload}"),
                    };
                    let result =
                        json!({"requestId":payload["requestId"],"result":{"refreshed":refreshed}});
                    println!(
                        "{}",
                        notice("catalog", format!("PSESS_COMMAND_RESULT {result}"))
                    );
                } else if bridge.as_deref() == Some(name) {
                    let payload: Value =
                        serde_json::from_slice(&URL_SAFE_NO_PAD.decode(args).unwrap()).unwrap();
                    if payload["pasteRoot"] == true {
                        assert_eq!(payload["sessionId"], native_id);
                        let result = json!({"requestId":payload["requestId"],
                            "result":root.join("native-store/local")});
                        println!(
                            "{}",
                            notice("paste-root", format!("PSESS_COMMAND_RESULT {result}"))
                        );
                        continue;
                    }
                    if payload["taskSnapshot"] == true {
                        let mut jobs = Vec::new();
                        if old_child && !cancelled_jobs {
                            jobs.push(json!(["child-42", "first-task"]));
                            jobs.push(json!(["missing-child", "queued-task"]));
                        }
                        let result = json!({"requestId":payload["requestId"],"result":jobs});
                        println!(
                            "{}",
                            notice("tasks", format!("PSESS_COMMAND_RESULT {result}"))
                        );
                        continue;
                    }
                    if let Some(keys) = payload.get("cancelTasks") {
                        assert_eq!(keys, &json!(["first-task", "queued-task"]));
                        cancelled_jobs = true;
                        let result = json!({"requestId":payload["requestId"],"result":true});
                        println!(
                            "{}",
                            notice("cancel", format!("PSESS_COMMAND_RESULT {result}"))
                        );
                        continue;
                    }
                    if let Some(token) = payload.get("cancelToken") {
                        assert_eq!(token, &json!(job_token));
                        inventory(json!({"running":[],"recent":[{
                            "jobId":"tests","type":"bash","description":"Run tests",
                            "command":"cargo test","status":"cancelled","startedAtMs":1777777777000i64,
                            "finishedAtMs":1777777778000i64,"output":"compiling\n"
                        }]}));
                        let result = json!({"requestId":payload["requestId"],"result":true});
                        println!(
                            "{}",
                            notice("cancel", format!("PSESS_COMMAND_RESULT {result}"))
                        );
                        continue;
                    }
                    assert_eq!(payload["sessionId"], native_id);
                    if let Some(pause) = payload["pause"].as_bool() {
                        assert!(pause_fixture);
                        if !pause && abort_count != 0 {
                            assert!(
                                !old_child && cancelled_jobs,
                                "Stop must cancel before resume"
                            );
                        }
                        let changed = controls["paused"] != pause;
                        controls["paused"] = json!(pause);
                        let result = json!({"requestId":payload["requestId"],
                            "result":{"changed":changed,"paused":pause,"held":false}});
                        println!(
                            "{}",
                            notice("pause", format!("PSESS_COMMAND_RESULT {result}"))
                        );
                        continue;
                    }
                    if payload["cancelCompaction"] == true {
                        assert!(session_controls);
                        let result =
                            json!({"requestId":payload["requestId"],"result":queued_compaction});
                        queued_compaction = false;
                        println!(
                            "{}",
                            notice("compact", format!("PSESS_COMMAND_RESULT {result}"))
                        );
                        continue;
                    }
                    if let Some(name) = payload["control"].as_str() {
                        assert!(controls[name].is_boolean());
                        controls[name] = payload["enabled"].clone();
                        let result = json!({"requestId":payload["requestId"],"controls":controls});
                        println!(
                            "{}",
                            notice("session", format!("PSESS_COMMAND_RESULT {result}"))
                        );
                        continue;
                    }
                    assert_eq!(payload["provider"], provider);
                    if let Some(selected) = payload.get("credentialId") {
                        account = selected.as_u64();
                    }
                    assert!(!deferred_picker, "startup must not send a hidden prompt");
                    let mut result = json!({"requestId":payload["requestId"],
                        "result":account_result(provider, account, signed_out)});
                    if session_controls {
                        result["controls"] = controls.clone();
                    }
                    if pause_fixture {
                        result["controls"]["paused"] = controls["paused"].clone();
                    }
                    // A command's own output precedes the reply that ends it.
                    println!(
                        "{}",
                        json!({"type":"command_output","text":"internal extension output"})
                    );
                    println!(
                        "{}",
                        notice("bridge", format!("PSESS_COMMAND_RESULT {result}"))
                    );
                } else {
                    match (name, args) {
                        ("switch", "anthropic/one") => {
                            provider = "anthropic";
                            println!(
                                "{}",
                                json!({"type":"config_update","model":{"provider":provider,"id":"one"},"thinkingLevel":level})
                            );
                        }
                        ("kiro-accounts" | "kiro-models", "") => {
                            models_changed = true;
                            println!(
                                "{}",
                                json!({"type":"available_commands_update","commands":command_list()})
                            );
                        }
                        ("kiro-profile", "next") => {
                            models_changed = false;
                        }
                        ("todo", "append check fixture") => {
                            todo_phases = json!([{"name":"Default","tasks":[{"content":"check fixture","status":"pending","notes":["preserve"]}]}]);
                            println!(
                                "{}",
                                json!({"type":"command_output","text":"Appended check fixture"})
                            );
                        }
                        _ => panic!("unexpected fake prompt: {q}"),
                    }
                }
                println!(
                    "{}",
                    json!({"type":"prompt_result","id":q["id"],"agentInvoked":false,"status":"completed"})
                );
            }
            "handoff" if q["local"] == true => {
                assert!(
                    local_handoff_rpc,
                    "legacy OMP would compact the conversation"
                );
                assert!(q.get("customInstructions").is_none());
                if root.join("malformed-handoff").exists() {
                    respond(&q, json!({"savedPath":"  "}));
                } else if queue_prompt {
                    respond(&q, json!({"savedPath":"/workspace/local brief.log"}));
                } else {
                    respond(&q, Value::Null);
                }
            }
            "handoff" => match q["customInstructions"].as_str() {
                Some("in place") => {
                    context_tokens = Some(8192);
                    println!(
                        "{}",
                        json!({"type":"manual_compaction_start","mode":"handoff"})
                    );
                    println!(
                        "{}",
                        json!({"type":"manual_compaction_end","aborted":false,"result":{"tokensBefore":42000}})
                    );
                    respond(&q, json!({}));
                }
                Some("invalid") => {
                    println!(
                        "{}",
                        json!({"type":"manual_compaction_start","mode":"handoff"})
                    );
                    println!(
                        "{}",
                        json!({"type":"manual_compaction_end","aborted":false,
                        "errorMessage":"Handoff generation produced an invalid document"})
                    );
                    error(&q, "Handoff generation produced an invalid document");
                }
                Some("busy") => error(&q, "Cannot hand off while a response is in progress"),
                _ => panic!("unexpected handoff request: {q}"),
            },
            "set_todos" => {
                todo_phases = q["phases"].clone();
                assert_eq!(todo_phases[0]["tasks"][0]["notes"], json!(["preserve"]));
                respond(&q, json!({"todoPhases":todo_phases}));
            }
            "remove_queued_message" => {
                assert_eq!(q["queue"], "steering");
                assert_eq!(q["message"], "unique");
                removed = true;
                respond(&q, json!({"removed":true}));
            }
            "promote_queued_message" => {
                assert_eq!(q["message"], "promote me");
                promoted = true;
                respond(&q, json!({"promoted":true}));
            }
            "set_steering_mode" => {
                assert_eq!(q["mode"], "all");
                respond(&q, Value::Null);
            }
            "set_follow_up_mode" => {
                assert_eq!(q["mode"], "one-at-a-time");
                respond(&q, Value::Null);
            }
            "set_auto_retry" => {
                assert_eq!(q["enabled"], false);
                respond(&q, Value::Null);
            }
            "get_subagents" if interrupt_fixture => {
                let mut roster = Vec::new();
                if replacement {
                    roster.push(json!({"id":"child-42","status":"running","parentToolCallId":"replacement"}));
                } else if old_child {
                    let mut child = json!({"id":"child-42","status":"running"});
                    if fanout {
                        child["parentToolCallId"] = json!("spawn");
                    } else if args.lines().any(|arg| arg == "--psess-reused-child") {
                        child["parentToolCallId"] = json!("old");
                    }
                    roster.push(child);
                }
                if redirected {
                    roster.push(
                        json!({"id":"next","status":"running","parentToolCallId":"new-call"}),
                    );
                }
                for id in &workers {
                    let mut row = json!({"id":id,"status":"running"});
                    if fanout {
                        row["parentToolCallId"] = json!("spawn");
                    }
                    roster.push(row);
                }
                respond(
                    &q,
                    json!({"subagents":roster,"aborts":abort_count,
                        "canceled":canceled_workers,"jobsCanceled":cancelled_jobs}),
                );
                if std::mem::take(&mut finish_fanout) {
                    // Register after the first snapshot, with no event to
                    // populate the mapper. Only a fresh roster sees them.
                    for i in workers.len()..11 {
                        workers.insert(format!("worker-{i}"));
                    }
                }
                if finishing_child {
                    old_child = false;
                    finishing_child = false;
                    println!(
                        "{}",
                        json!({"type":"subagent_lifecycle","payload":{"id":"child-42","status":"aborted"}})
                    );
                }
            }
            "cancel_subagent" if interrupt_fixture => {
                assert!(
                    bridge.is_none() || cancelled_jobs,
                    "suppress task deliveries first"
                );
                let target = q["subagentId"].as_str().unwrap();
                canceled_workers.push(target.to_owned());
                if target == "late-worker" {
                    println!("{}", notice("late-stop", "Stopped late worker".into()));
                }
                match q["subagentId"].as_str().unwrap() {
                    "child-42" if args.lines().any(|arg| arg == "--psess-reused-child") => {
                        assert!(
                            !replacement,
                            "must not retry cancellation against the new worker"
                        );
                        replacement = true;
                        println!(
                            "{}",
                            json!({"type":"subagent_lifecycle","payload":{
                                "id":"child-42","status":"started","parentToolCallId":"replacement"
                            }})
                        );
                        respond(&q, json!({"cancelled":false}));
                    }
                    "child-42" if args.lines().any(|arg| arg == "--psess-late-cancel") => {
                        finishing_child = true;
                        respond(&q, json!({"cancelled":false}));
                    }
                    "child-42" if args.lines().any(|arg| arg == "--psess-refuse-cancel") => {
                        respond(&q, json!({"cancelled":false}));
                    }
                    "child-42" => {
                        old_child = false;
                        respond(&q, json!({"cancelled":true}));
                    }
                    "next" if abort_count > 0 => {
                        redirected = false;
                        respond(&q, json!({"cancelled":true}));
                    }
                    id if workers.remove(id) => respond(&q, json!({"cancelled":true})),
                    _ => panic!("cancelled work from the new context: {q}"),
                }
            }
            "get_subagents" => respond(
                &q,
                json!({"subagents":[{"id":"child-42","agent":"Scout","status":"running"}]}),
            ),
            "steer_subagent" => {
                assert_eq!(q["subagentId"], "child-42");
                assert_eq!(q["message"], "save  two spaces");
                respond(&q, Value::Null);
            }
            "cancel_subagent" => {
                assert_eq!(q["subagentId"], "child-42");
                respond(&q, json!({"cancelled":true}));
            }
            "bash" if q["command"] == "long build" => {
                respond(
                    &q,
                    json!({"output":"shortened","truncated":true,
                    "artifactId":"17","exitCode":1,"cancelled":false}),
                );
            }
            "bash" => {
                assert_eq!(q["command"], "fake shell command");
                assert_ne!(q["excludeFromContext"], true);
                bash = Some(q);
                println!("{}", notice("shell", "Shell started".into()));
            }
            "abort_bash" => {
                respond(&q, Value::Null);
                respond(
                    &bash.take().unwrap(),
                    json!({"output":"captured output","exitCode":130,"cancelled":true}),
                );
            }
            "clear_context" => {
                if args.lines().any(|arg| arg == CLEAR_REFUSED_FIXTURE) {
                    error(&q, "Session is busy; cannot clear the context");
                } else {
                    context_tokens = Some(512);
                    respond(&q, json!({"droppedCount":1}));
                }
            }
            "cycle_model" => {
                provider = "openai-codex";
                account = None;
                respond(&q, json!({"model":{"provider":provider,"id":"one"}}));
            }
            "set_thinking_level" => {
                level = match q["level"].as_str() {
                    Some("auto") => "auto",
                    Some("high") => "high",
                    Some("low") => "low",
                    Some("persistent") => "persistent",
                    Some("deep-next") => "deep-next",
                    _ => panic!("unexpected thinking selector: {q}"),
                };
                let mut change = json!({"type":"thinking_level_changed","thinkingLevel":level});
                if level == "auto" {
                    std::fs::write(root.join("selector-auto"), "").unwrap();
                    change["thinkingLevel"] = json!("high");
                    change["configured"] = json!("auto");
                } else {
                    let _ = std::fs::remove_file(root.join("selector-auto"));
                }
                println!("{change}");
                respond(&q, Value::Null);
            }
            "cycle_thinking_level" => {
                level = if level == "high" { "auto" } else { "high" };
                respond(&q, json!({"level":level}));
            }
            "get_session_lease" => {
                assert!(!secondary);
                respond(&q, json!({"held":q["sessionIds"],"unknown":[]}));
            }
            "fork" => {
                assert_eq!(native_id, "whole", "never fork the source runtime");
                if q["entryId"] != "user-entry" {
                    error(&q, "Invalid entry ID for forking");
                    continue;
                }
                native_id = "child";
                let slot = json!({"type":"title","v":1,"title":"Child","updatedAt":"now","pad":""});
                let header = json!({"type":"session","cwd":root,"id":native_id,
                    "parentSession":file,"forkTrigger":"fork"});
                let row = json!({"type":"message","id":q["entryId"],"message":{"role":"user","content":"first"}});
                let cut = file.with_file_name("fork.jsonl");
                file = cut;
                std::fs::write(&file, format!("{slot}\n{header}\n{row}\n")).unwrap();
                respond(&q, json!({"cancelled":false}));
            }
            "set_subagent_subscription" => {
                child_level = q["level"].clone();
                respond(&q, json!({"level":child_level}));
            }
            "get_btw_history" => respond(
                &q,
                json!({"records":[
                    {"id":"newer","question":"new topic","answer":"no","status":"complete","updatedAt":10},
                    {"id":"older","question":"first","answer":"yes","status":"complete","updatedAt":1,
                        "followUps":[{"question":"later","answer":"two","status":"complete","updatedAt":20}]}
                ]}),
            ),
            "btw" if btw.is_some() => error(&q, "A /btw question is still running"),
            "btw" => {
                assert_eq!(q["inject"], false);
                let mut record =
                    json!({"id":"topic","question":q["question"],"answer":"","status":"running"});
                if let Some(id) = q["recordId"].as_str() {
                    record = json!({"id":id,"question":"first","status":"complete","answer":"old",
                        "followUps":[{"question":q["question"],"answer":"","status":"running"}]});
                }
                println!("{}", json!({"type":"btw_record","record":record}));
                respond(&q, json!({"record":record}));
                println!(
                    "{}",
                    json!({"type":"btw_delta","recordId":record["id"],"delta":"partial answer"})
                );
                if let Some(id) = q["recordId"].as_str() {
                    record["followUps"][0]["status"] = json!("complete");
                    record["followUps"][0]["answer"] = json!(format!("answered on {id}"));
                    println!(
                        "{}",
                        json!({"type":"btw_record","record":record,"inject":"never submit this"})
                    );
                } else {
                    btw = Some(record);
                }
            }
            "btw_cancel" => {
                let cancelled = btw.is_some();
                if let Some(mut record) = btw.take() {
                    record["status"] = json!("cancelled");
                    record["answer"] = json!("partial answer");
                    println!("{}", json!({"type":"btw_record","record":record}));
                }
                respond(&q, json!({"cancelled":cancelled}));
            }
            "abort_retry" => respond(&q, Value::Null),
            _ => error(&q, &format!("Unknown command: {native_command}")),
        }
    }
    if exclusive {
        std::fs::remove_file(owner).unwrap();
    }
    if native_id == "child" {
        // OMP only guarantees the pending spill copy has finished at close.
        std::fs::create_dir(file.with_extension("")).unwrap();
        std::fs::copy(
            file.with_file_name("whole/1.log"),
            file.with_extension("").join("1.log"),
        )
        .unwrap();
    }
}

pub(crate) fn fixture_provider_spec(root: &Path) -> ProviderSpec {
    let path = root.to_str().unwrap();
    let exe = std::env::current_exe().unwrap();
    ProviderSpec {
        id: "configured-omp".into(),
        family: "omp".into(),
        command: vec!["sh".into(), "-c".into(), "export PSESS_FAKE_OMP_ARGS=\"$(printf '%s\\n' \"$@\")\"; exec \"$PSESS_FAKE_OMP_EXE\" \"$PSESS_FAKE_OMP_FILTER\" --nocapture --ignored".into(), "fake-omp".into()],
        env: BTreeMap::from([
            ("HOME".into(), path.into()),
            ("PI_CODING_AGENT_DIR".into(), path.into()),
            ("PSESS_FAKE_OMP_ROOT".into(), path.into()),
            ("PSESS_FAKE_OMP_EXE".into(), exe.to_str().unwrap().into()),
            ("PSESS_FAKE_OMP_FILTER".into(), FIXTURE_FILTER.into()),
        ]),
        options: json!({"rpcTimeoutMs":3000}), defaults: json!({}), runtime_settings: json!({}), configured_models: Vec::new(),
    }
}

async fn open_fixture(
    hide_accounts: bool,
) -> (tempfile::TempDir, Arc<Session>, mpsc::Receiver<Value>) {
    open_fixture_with_args(hide_accounts, &[]).await
}

async fn open_fixture_with_args(
    hide_accounts: bool,
    args: &[&str],
) -> (tempfile::TempDir, Arc<Session>, mpsc::Receiver<Value>) {
    open_native_fixture("omp", hide_accounts, args).await
}

async fn open_native_fixture(
    family: &str,
    hide_accounts: bool,
    args: &[&str],
) -> (tempfile::TempDir, Arc<Session>, mpsc::Receiver<Value>) {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().to_str().unwrap();
    tokio::fs::write(root.path().join("source.jsonl"), "source transcript")
        .await
        .unwrap();
    let cancel = CancellationToken::new();
    let (sink, events) = EventSink::channel(128, cancel.clone());
    let exe = std::env::current_exe().unwrap();
    let mut spec = fixture_provider_spec(root.path());
    spec.family = family.into();
    spec.command
        .extend(args.iter().map(|arg| (*arg).to_owned()));
    if args.contains(&MODEL_SWITCH_FIXTURE) {
        spec.options["catalogDiscovery"] = json!("manual");
    }
    if hide_accounts {
        spec.env
            .insert("PSESS_FAKE_OMP_NO_ACCOUNTS".into(), "1".into());
    }
    let session = Session::open(
        spec,
        json!({"cwd":path}),
        LaunchContext {
            agent_id: "source-agent".into(),
            home: root.path().into(),
            executable: exe,
            env: BTreeMap::new(),
            mcp_servers: json!({}),
            tool_catalog: json!([]),
            tool_manifest: json!([]),
            tool_executor: None,
            cancel,
        },
        None,
        json!({}),
        sink,
        &launch::CommandProbes::default(),
    )
    .await
    .unwrap();
    (root, session, events)
}

async fn oob(session: &Arc<Session>, command: &str) -> Result<()> {
    session
        .clone()
        .prepare_out_of_band(&json!(command))
        .expect("Passession command")
        .await
}

async fn until(
    events: &mut mpsc::Receiver<Value>,
    mut predicate: impl FnMut(&Value) -> bool,
) -> Value {
    tokio::time::timeout(Duration::from_secs(9), async {
        loop {
            let event = events.recv().await.expect("session event");
            assert_ne!(event["item"]["text"], "internal extension output");
            if predicate(&event) {
                return event;
            }
        }
    })
    .await
    .expect("expected session event")
}

#[tokio::test]
async fn omp_resume_does_not_try_to_enable_fast_on_a_forced_fast_model() -> Result<()> {
    let (_root, session, _events) =
        open_fixture_with_args(true, &["--psess-modern-controls"]).await;
    let (state, _) = super::super::initialized_state(
        session.inner.runtime()?.as_ref(),
        &json!({"featureValues":{"fast_mode":true}}),
        true,
        true,
        None,
    )
    .await?;
    assert_eq!(state["fastModeEnabled"], false);
    assert_eq!(state["fastModeActive"], true);
    session.close().await
}

#[tokio::test]
async fn omp_plan_is_live_only_and_local_refusals_do_not_flip_the_toggle() -> Result<()> {
    let (root, session, mut events) =
        open_fixture_with_args(true, &["--psess-modern-controls"]).await;
    let plan = || {
        session
            .features()
            .iter()
            .find(|f| f["id"] == "omp_plan_mode")
            .unwrap()["value"]
            .clone()
    };
    assert_eq!(plan(), false);
    assert!(session.set_feature("fast_mode", json!(true)).await.is_err());
    assert_eq!(
        session.runtime_info().await?["extra"]["ompSession"]["fastModeActive"],
        true
    );
    session.set_feature("omp_plan_mode", json!(true)).await?;
    assert_eq!(plan(), true);
    session.start_turn(json!("/plan off"), json!({})).await?;
    let changed = until(&mut events, |e| e["type"] == "model_changed").await;
    assert!(
        changed["runtimeInfo"]["features"]
            .as_array()
            .unwrap()
            .iter()
            .any(|f| f["id"] == "omp_plan_mode" && f["value"] == false)
    );
    std::fs::write(root.path().join("plan-refused"), "")?;
    assert!(
        session
            .set_feature("omp_plan_mode", json!(true))
            .await
            .is_err()
    );
    assert_eq!(plan(), false);
    session.close().await?;

    let (_root, legacy, _events) = open_fixture(true).await;
    assert!(!legacy.features().iter().any(|f| f["id"] == "omp_plan_mode"));
    assert!(
        legacy
            .set_feature("omp_plan_mode", json!(true))
            .await
            .is_err()
    );
    legacy.close().await
}

#[tokio::test]
async fn omp_child_messages_use_one_ordered_route_per_process() {
    let (_root, session, mut events) =
        open_fixture_with_args(false, &["--psess-child-stream"]).await;
    for expected in ["projected", "native"] {
        if expected == "native" {
            session.set_mode("ask").await.unwrap();
        }
        session
            .inner
            .runtime()
            .unwrap()
            .request(json!({"type":"fixture_child_stream"}))
            .await
            .unwrap();
        let mut received = Vec::new();
        until(&mut events, |frame| {
            let event = &frame["event"];
            if event["id"] != "parent.nested" {
                return false;
            }
            if let Some(text) = event["item"]["text"].as_str() {
                received.push(text.to_owned());
            } else if let Some(status) = event["status"].as_str() {
                received.push(status.to_owned());
            }
            event["status"] == "completed"
        })
        .await;
        assert_eq!(received, ["running", expected, "completed"]);
    }
    session.close().await.unwrap();
}

#[tokio::test]
async fn omp_mode_handoff_releases_the_writer_and_recovers_a_rejected_change() {
    let (root, session, mut events) =
        open_fixture_with_args(false, &["--psess-exclusive-session-fixture"]).await;
    let original = session.describe_persistence().unwrap();
    let modes = session.available_modes().await.unwrap();
    let selected = session.current_mode().await.unwrap().unwrap();
    assert!(modes.iter().any(|mode| mode["id"] == selected));
    assert!(session.set_mode("yolo").await.is_err());
    assert_eq!(session.current_mode().await.unwrap(), Some(selected));
    session.set_mode("ask").await.unwrap();
    let reject = root.path().join("reject-write");
    tokio::fs::write(&reject, "").await.unwrap();
    assert!(session.set_mode("write").await.is_err());
    assert_eq!(
        session.current_mode().await.unwrap().as_deref(),
        Some("ask")
    );
    oob(&session, "/clear").await.unwrap();
    until(&mut events, |e| e["type"] == "usage_updated").await;
    tokio::fs::remove_file(reject).await.unwrap();
    session.set_mode("write").await.unwrap();
    assert_eq!(
        session.current_mode().await.unwrap().as_deref(),
        Some("write")
    );
    let handle = session.describe_persistence().unwrap();
    assert_eq!(handle["sessionId"], original["sessionId"]);
    assert_eq!(handle["nativeHandle"], original["nativeHandle"]);
    session.close().await.unwrap();
}

#[tokio::test]
async fn omp_mode_handoff_retries_discovery_without_reusing_the_old_catalog() -> Result<()> {
    let (root, session, _events) =
        open_fixture_with_args(false, &["--psess-session-controls"]).await;
    assert_eq!(
        session.usage_session().unwrap()["activeUsageCredential"],
        22
    );
    let unavailable = root.path().join("catalog-unavailable");
    std::fs::write(&unavailable, "")?;
    std::fs::write(root.path().join("reload-supported"), "")?;
    session.set_mode("ask").await?;
    assert_eq!(
        session.usage_session().unwrap()["activeUsageCredential"],
        22
    );
    assert!(session.list_commands().await.is_err());
    std::fs::remove_file(unavailable)?;
    let commands = session.list_commands().await?;
    assert!(commands.iter().any(|c| c["name"] == "reload"));
    assert!(!commands.iter().any(|c| c["name"] == "refresh"));
    oob(&session, "/next-thinking").await?;
    assert!(session.features().iter().any(|f| f["id"] == "precise_mode"));
    session.close().await
}

#[test]
fn omp_paste_disabled_is_not_confused_with_an_older_registry_or_absent_bridge() {
    for (controls, expected) in [
        (json!({}), Value::Null),
        (json!({"pasteFiles":true}), json!(2000)),
        (
            json!({"pasteFiles":true,"pasteAutoFileThreshold":0}),
            json!(0),
        ),
    ] {
        let mut info = json!({});
        SessionControls::from_reply(&json!({"controls":controls})).add_info(&mut info);
        assert_eq!(info["extra"]["ompPasteAutoFileThreshold"], expected);
    }
}

#[tokio::test]
async fn omp_paste_uses_the_live_artifact_store_for_prompts_and_steers() -> Result<()> {
    let (root, session, mut events) =
        open_fixture_with_args(false, &["--psess-session-controls"]).await;
    let info = session.runtime_info().await?;
    assert_eq!(info["extra"]["ompPasteAutoFileThreshold"], 2);
    let local = root.path().join("native-store/local");
    std::fs::create_dir_all(&local)?;
    std::fs::write(local.join("paste-1.md"), "keep")?;
    let id = format!("upload_{}", uuid::Uuid::new_v4());
    let upload = root.path().join("uploads").join(&id);
    std::fs::create_dir_all(&upload)?;
    let path = upload.join("paste.md");
    let text = "one\r\n둘\nthree\n";
    std::fs::write(&path, text)?;
    let paste = json!({"type":"uploaded_file","id":id,"fileName":"paste.md","path":path,
        "size":text.len(),"mimeType":"text/plain","ompPaste":true});
    let mut forged = paste.clone();
    forged["path"] = json!(root.path().join("source.jsonl"));
    assert!(
        session
            .start_turn(json!([forged]), json!({}))
            .await
            .is_err()
    );

    let turn = session
        .start_turn(
            json!([{"type":"text","text":"queue fixture"},paste]),
            json!({"clientMessageId":"initial"}),
        )
        .await?;
    let row = until(&mut events, |e| e["item"]["clientMessageId"] == "initial").await;
    assert_eq!(row["item"]["text"], "queue fixture\n\nlocal://paste-2.md");
    let ack = session
        .steer_active_turn(
            json!([paste]),
            json!({"expectedTurnId":turn["turnId"],"clientMessageId":"steer"}),
        )
        .await?;
    assert_eq!(ack["status"], "accepted");
    session
        .inner
        .runtime()?
        .request(json!({"type":"fixture_read_steer"}))
        .await?;
    let row = until(&mut events, |e| e["item"]["clientMessageId"] == "steer").await;
    assert_eq!(row["item"]["text"], "local://paste-3.md");
    assert_eq!(std::fs::read_to_string(local.join("paste-1.md"))?, "keep");
    assert_eq!(std::fs::read_to_string(local.join("paste-2.md"))?, text);
    assert_eq!(std::fs::read_to_string(local.join("paste-3.md"))?, text);
    assert_eq!(std::fs::read_to_string(&path)?, text);
    let image = json!({"type":"image","mimeType":"image/png","data":"AQID"});
    let mixed = session
        .inner
        .prepare_omp_pastes(json!([
            {"type":"text","text":"caption"},image,paste
        ]))
        .await?;
    let command = super::super::super::prompt::convert(&mixed, &json!({"input":["image"]}))?;
    assert_eq!(command["message"], "caption\n\nlocal://paste-4.md");
    assert_eq!(command["images"], json!([image]));
    session.close().await
}

#[tokio::test]
async fn omp_paste_keeps_images_and_ordinary_uploads_distinct() -> Result<()> {
    let (_root, session, _events) = open_fixture(true).await;
    let image = json!({"type":"image","mimeType":"image/png","data":"AQID"});
    let ordinary = json!({"type":"uploaded_file","fileName":"paste.md",
        "path":"/existing/paste.md","size":8,"mimeType":"text/plain"});
    let input = json!([{"type":"text","text":"hello"},image,ordinary]);
    let blocks = session.inner.prepare_omp_pastes(input).await?;
    let command = super::super::super::prompt::convert(&blocks, &json!({"input":["image"]}))?;
    assert_eq!(command["images"], json!([image]));
    assert_eq!(
        command["message"],
        "hello\n\nUploaded file: paste.md\nPath: /existing/paste.md\nMIME: text/plain\nSize: 8 bytes"
    );
    assert!(
        session
            .inner
            .prepare_omp_pastes(json!([
                {"type":"uploaded_file","ompPaste":true}
            ]))
            .await
            .is_err()
    );
    session.close().await
}

#[tokio::test]
async fn omp_deferred_picker_does_not_own_startup_prompt_or_permission() -> Result<()> {
    let (_root, session, mut events) =
        open_fixture_with_args(false, &["--psess-session-controls", DEFERRED_PICKER]).await;
    for id in ["wait_watchdog", "precise_mode"] {
        session.set_feature(id, json!(true)).await?;
    }
    // Both processes hold back the account result. Only the replacement's
    // first prompt and permission response can release it.
    session.set_mode("ask").await?;
    assert!(
        !session
            .features()
            .iter()
            .any(|f| f["id"] == "oauth_account")
    );
    assert!(
        session
            .features()
            .iter()
            .any(|f| f["id"] == "wait_watchdog" && f["value"] == true)
    );
    session.set_feature("wait_watchdog", json!(false)).await?;
    session
        .start_turn(json!("queue fixture"), json!({}))
        .await?;
    assert!(
        session
            .set_feature("text_tool_calls", json!(false))
            .await
            .is_err()
    );
    session
        .inner
        .runtime()?
        .request(json!({"type":"fixture_permission"}))
        .await?;
    until(&mut events, |e| e["request"]["id"] == "old-approval").await;
    session
        .respond_to_permission("old-approval", json!({"behavior":"deny"}))
        .await?;
    let changed = until(&mut events, |e| e["type"] == "model_changed").await;
    let features = changed["runtimeInfo"]["features"].as_array().unwrap();
    assert!(
        features
            .iter()
            .any(|f| f["id"] == "oauth_account" && f["value"] == "kiro/22")
    );
    assert!(
        features
            .iter()
            .any(|f| f["id"] == "wait_watchdog" && f["value"] == false)
    );
    assert!(
        features
            .iter()
            .any(|f| f["id"] == "precise_mode" && f["value"] == true)
    );
    assert!(
        features
            .iter()
            .any(|f| f["id"] == "text_tool_calls" && f["value"] == true)
    );
    assert_eq!(
        session.usage_session().unwrap()["activeUsageCredential"],
        22
    );
    assert!(session.pending_permissions().is_empty());
    session.close().await
}

#[tokio::test]
async fn omp_control_queued_during_mode_handoff_runs_on_the_replacement() -> Result<()> {
    let (_root, session, _events) = open_fixture(false).await;
    let gate = session.inner.lock_operation().await?;
    let mut cycle = std::pin::pin!(oob(&session, "/next-thinking"));
    assert!(futures_util::poll!(&mut cycle).is_pending());
    session.inner.restart("ask").await?;
    drop(gate);
    cycle.await?;
    assert_eq!(session.runtime_info().await?["thinkingOptionId"], "high");
    session.close().await
}

#[test]
fn omp_background_history_bounds_utf8_output_without_guessing_exit_codes() {
    let output = "한".repeat(3000);
    let recent = json!([
        {"jobId":"build", "type":"bash", "status":"failed", "startedAtMs":3,
            "finishedAtMs":10, "description":"build", "output":output, "exitCode":42},
        {"jobId":"build", "type":"bash", "status":"cancelled", "startedAtMs":11,
            "finishedAtMs":20, "description":"build", "command":"echo preview…"},
    ]);
    let frame = json!({"type":"extension_ui_request","method":"setStatus","statusKey":"bridge",
        "statusText":json!({"running":[],"recent":recent}).to_string()});
    let inventory = super::super::background_jobs(&frame, Some("bridge")).unwrap();
    let failed = &inventory.recent[0];
    assert_eq!(failed["status"], "failed");
    assert_eq!(failed["exitCode"], 42);
    assert_eq!(failed["outputTruncated"], true);
    let tail = failed["output"].as_str().unwrap();
    assert_eq!(tail.len(), 4095);
    assert!(output.ends_with(tail));
    let canceled = &inventory.recent[1];
    assert_ne!(failed["id"], canceled["id"]);
    assert_eq!(canceled["status"], "canceled");
    assert!(canceled.get("exitCode").is_none());
    assert!(canceled.get("rerunCwd").is_none());
    assert!(inventory.running.is_empty());
}

#[tokio::test]
async fn omp_background_inventory_is_live_and_stop_is_bound_to_the_offered_run() {
    let (_root, session, mut events) =
        open_fixture_with_args(false, &["--psess-background-fixture"]).await;
    let changed = |event: &Value| {
        assert_ne!(event["type"], "omp_extension_ui");
        event["type"] == "provider_tasks_changed"
    };
    until(&mut events, changed).await;
    let offers = session.provider_tasks();
    assert_eq!(offers.len(), 1);
    assert_eq!(offers[0]["background"], true);
    assert_eq!(offers[0]["kind"], "shell");
    assert_eq!(offers[0]["description"], "Run tests");
    assert_eq!(offers[0]["command"], "cargo test");
    assert_eq!(offers[0]["startedAtMs"], 1777777777000i64);
    let token = offers[0]["token"].as_str().unwrap().parse().unwrap();
    assert!(
        session
            .stop_provider_task(uuid::Uuid::new_v4())
            .await
            .is_err()
    );
    assert_eq!(session.provider_tasks(), offers);
    assert!(session.set_mode("ask").await.is_err());
    session.stop_provider_task(token).await.unwrap();
    let history = until(&mut events, |event| event["type"] == "provider_job_history").await;
    assert_eq!(history["rows"][0]["id"], offers[0]["id"]);
    assert_eq!(history["rows"][0]["status"], "canceled");
    assert_eq!(history["rows"][0]["output"], "compiling\n");
    assert!(history["rows"][0].get("token").is_none());
    until(&mut events, changed).await;
    assert!(session.provider_tasks().is_empty());
    assert!(session.stop_provider_task(token).await.is_err());
    assert!(!std::iter::from_fn(|| events.try_recv().ok()).any(|event| changed(&event)));
    session.close().await.unwrap();
}

#[tokio::test]
async fn omp_extension_ui_restart_replaces_old_generation_with_new_startup_state() {
    let (_root, session, mut events) =
        open_fixture_with_args(false, &["--psess-extension-ui-fixture"]).await;
    let initial = until(&mut events, |e| e["type"] == "omp_extension_ui").await;
    assert_eq!(initial["key"], "old");
    session.set_mode("ask").await.unwrap();
    let mut current = Value::Null;
    crate::providers::pi_omp::extension_ui::apply(&mut current, initial);
    // The process switch always publishes a replacement, even when the fresh
    // process produced no UI before the startup drain stopped.
    let replacement = until(&mut events, |e| e["type"] == "omp_extension_ui").await;
    assert!(replacement.get("replacement").is_some());
    crate::providers::pi_omp::extension_ui::apply(&mut current, replacement);
    if current["statuses"]["fresh"].is_null() {
        let startup = until(&mut events, |e| e["type"] == "omp_extension_ui").await;
        crate::providers::pi_omp::extension_ui::apply(&mut current, startup);
    }
    assert_eq!(current, json!({"statuses":{"fresh":"new process"}}));
    session.close().await.unwrap();
}

#[tokio::test]
async fn omp_stop_withdraws_unread_input_and_rewind_replays_the_new_journal() {
    use crate::providers::api::{HistoryCoverage, PromptDeliveryError, RewindTarget};

    let (root, session, mut events) = open_fixture(true).await;
    let start = session
        .start_turn(
            json!("queue fixture"),
            json!({"clientMessageId":"second-client"}),
        )
        .await
        .unwrap();
    let row = until(&mut events, |e| {
        e["item"]["clientMessageId"] == "second-client"
    })
    .await;
    let locator = row["item"]["messageId"].as_str().unwrap();
    let opts = json!({"expectedTurnId":start["turnId"],"clientMessageId":"queued"});
    let rejected = session
        .steer_active_turn(json!("refuse"), opts.clone())
        .await
        .unwrap_err();
    assert!(
        rejected
            .downcast_ref::<PromptDeliveryError>()
            .unwrap()
            .rejected
    );
    let ack = session
        .steer_active_turn(json!("do not run"), opts)
        .await
        .unwrap();
    assert_eq!(ack["status"], "accepted");
    let queued = until(&mut events, |e| e["type"] == "provider_queue_changed").await;
    assert_eq!(queued["messages"][0]["clientMessageId"], "queued");
    session.interrupt().await.unwrap();
    let mut canceled = 0;
    let mut withdrawn = false;
    while let Ok(event) = events.try_recv() {
        if event["type"] == "turn_canceled" {
            assert_eq!(event["turnId"], start["turnId"]);
            canceled += 1;
        }
        if let Some(message) = event["item"]["message"].as_str()
            && message.contains("do not run")
        {
            assert!(message.contains("another message") && message.contains("Reattach"));
            assert_eq!(
                event["item"]["metadata"]["ompQueueWithdrawal"]["images"],
                true
            );
            assert!(!event.to_string().contains("private-bytes"));
            withdrawn = true;
        }
    }
    assert!(withdrawn);
    assert_eq!(canceled, 1);
    let next = session
        .start_turn(json!("no assistant"), json!({}))
        .await
        .unwrap();
    let done = until(&mut events, |e| e["type"] == "turn_completed").await;
    assert_eq!(done["turnId"], next["turnId"]);
    let header = json!({"type":"session","version":3,"id":"source","cwd":root.path()});
    let first = json!({"type":"message","id":"first","parentId":null,
        "message":{"role":"user","timestamp":41,"content":"queue fixture"}});
    let second = json!({"type":"message","id":"second","parentId":"first",
        "message":{"role":"user","timestamp":42,"content":"queue fixture"}});
    tokio::fs::write(
        root.path().join("source.jsonl"),
        format!("{header}\n{first}\n{second}\n"),
    )
    .await
    .unwrap();
    session
        .rewind(RewindTarget::Conversation, locator)
        .await
        .unwrap();
    let thread = until(&mut events, |e| e["type"] == "thread_started").await;
    assert_eq!(thread["sessionId"], "rewound");
    assert_eq!(
        session.describe_persistence().unwrap()["nativeHandle"],
        json!(root.path().join("rewound.jsonl"))
    );
    let (sink, mut replay) = EventSink::channel(32, CancellationToken::new());
    assert_eq!(
        session.stream_history(sink).await.unwrap(),
        HistoryCoverage::Complete
    );
    let mut ids = Vec::new();
    while let Some(event) = replay.recv().await {
        if event["item"]["type"] == "user_message" {
            ids.push(event["item"]["messageId"].clone());
        }
    }
    assert_eq!(ids, [json!("first")]);
    session.close().await.unwrap();
}

#[test]
fn omp_stop_distinguishes_empty_and_incomplete_restore_without_exposing_envelopes() {
    assert!(withdrawn_messages(&json!({"steering":[],"followUp":[]})).is_none());
    let warning = withdrawn_messages(
        &json!({"steering":[{"text":"<psess-system>internal</psess-system>"}],
        "truncated":true,"imagesDropped":true}),
    )
    .unwrap();
    let message = warning["message"].as_str().unwrap();
    assert!(message.contains("Reattach") && message.contains("could not return all"));
    assert!(!warning.to_string().contains("internal"));
}

#[tokio::test]
async fn omp_dropped_prompts_and_empty_terminal_runs_release_the_next_turn() {
    let (_root, session, mut events) = open_fixture(true).await;
    for (input, expected) in [
        ("cost cap", "turn_failed"),
        ("aborted", "turn_canceled"),
        ("/failed-local", "turn_failed"),
        ("no assistant", "turn_completed"),
        ("empty provider error", "turn_failed"),
        ("/handoff --local", "turn_completed"),
    ] {
        let prompt = session.start_turn(json!(input), json!({})).await.unwrap();
        let terminal = until(&mut events, |e| {
            matches!(
                e["type"].as_str(),
                Some("turn_completed" | "turn_failed" | "turn_canceled")
            )
        })
        .await;
        assert_eq!(terminal["turnId"], prompt["turnId"], "{input}");
        assert_eq!(terminal["type"], expected, "{input}");
        match input {
            "cost cap" => assert_eq!(terminal["error"], "Spend limit reached"),
            "aborted" => assert_eq!(terminal["reason"], "interrupted"),
            "/failed-local" => assert_eq!(terminal["error"], "Missing extension argument"),
            "empty provider error" => {
                let detail = terminal["error"].as_str().unwrap();
                assert!(detail.contains("OMP turn failed"));
                assert!(!detail.contains("private reasoning"));
            }
            _ => {}
        }
    }
    session.close().await.unwrap();
}

fn terminal_event(event: &Value) -> bool {
    matches!(
        event["type"].as_str(),
        Some("turn_completed" | "turn_failed" | "turn_canceled")
    )
}

#[tokio::test]
async fn omp_terminal_agent_end_waits_for_settlement_but_legacy_end_still_completes() {
    let (_root, session, mut events) = open_fixture(true).await;
    let runtime = session.inner.runtime().unwrap();
    let paused = session
        .start_turn(json!("pause fixture"), json!({}))
        .await
        .unwrap();
    let waiting = until(&mut events, |event| {
        assert!(!terminal_event(event), "ended on pause: {event}");
        event["type"] == "turn_waiting"
    })
    .await;
    assert_eq!(waiting["turnId"], paused["turnId"]);
    assert_eq!(waiting["waitingFor"], "background_work");
    until(&mut events, |event| {
        assert!(!terminal_event(event), "ended on pause: {event}");
        event["item"]["message"] == "Waiting for async work"
    })
    .await;
    {
        let state = session.inner.state.lock().unwrap();
        assert_eq!(state.active.as_deref(), paused["turnId"].as_str());
        assert!(!state.settling, "a pause must not start the idle deadline");
    }
    runtime
        .request(json!({"type":"fixture_resume"}))
        .await
        .unwrap();
    let resumed = until(&mut events, |event| {
        assert!(!terminal_event(event), "ended on resume: {event}");
        event["type"] == "turn_waiting"
    })
    .await;
    assert_eq!(resumed["turnId"], paused["turnId"]);
    assert!(resumed["waitingFor"].is_null());
    runtime
        .request(json!({"type":"fixture_terminal"}))
        .await
        .unwrap();
    until(&mut events, |event| {
        assert!(
            !terminal_event(event),
            "ended before native settlement: {event}"
        );
        event["item"]["message"] == "Still unsettled"
    })
    .await;
    runtime
        .request(json!({"type":"fixture_settle"}))
        .await
        .unwrap();
    let completed = until(&mut events, terminal_event).await;
    assert_eq!(completed["type"], "turn_completed");
    assert_eq!(completed["turnId"], paused["turnId"]);
    let usage = until(&mut events, |event| event["type"] == "usage_updated").await;
    assert_eq!(usage["turnId"], paused["turnId"]);

    let legacy = session
        .start_turn(json!("legacy fixture"), json!({}))
        .await
        .unwrap();
    let completed = until(&mut events, terminal_event).await;
    assert_eq!(completed["type"], "turn_completed");
    assert_eq!(completed["turnId"], legacy["turnId"]);
    assert!(!std::iter::from_fn(|| events.try_recv().ok()).any(|event| terminal_event(&event)));
    session.close().await.unwrap();
}

#[tokio::test]
async fn omp_user_stop_fences_only_at_its_matching_receipt() {
    let (_root, session, mut events) = open_fixture_with_args(true, &["--psess-stale-stop"]).await;
    let start = session
        .start_turn(json!("queue fixture"), json!({}))
        .await
        .unwrap();
    for (text, id) in [("already read", "read"), ("still queued", "unread")] {
        session
            .steer_active_turn(
                json!(text),
                json!({"expectedTurnId":start["turnId"],"clientMessageId":id}),
            )
            .await
            .unwrap();
    }
    session.interrupt_user_work(true).await.unwrap();
    let delivered = until(&mut events, |event| {
        assert!(!terminal_event(event), "lost admitted input: {event}");
        event["item"]["clientMessageId"] == "read"
    })
    .await;
    assert_eq!(delivered["item"]["text"], "already read");
    let returned = until(&mut events, |event| {
        assert!(!terminal_event(event), "lost unread input: {event}");
        event["item"]["message"]
            .as_str()
            .is_some_and(|text| text.contains("still queued"))
    })
    .await;
    assert!(
        !returned["item"]["message"]
            .as_str()
            .unwrap()
            .contains("already read")
    );
    let stopped = until(&mut events, terminal_event).await;
    assert_eq!(stopped["type"], "turn_canceled");
    assert_eq!(stopped["turnId"], start["turnId"]);
    session.close().await.unwrap();
}

#[tokio::test]
async fn omp_user_stop_withdraws_input_stops_children_and_fences_late_wakes() {
    let (_root, session, mut events) = open_fixture_with_args(true, &[INTERRUPT_FIXTURE]).await;
    let runtime = session.inner.runtime().unwrap();
    let start = session
        .start_turn(json!("queue fixture"), json!({}))
        .await
        .unwrap();
    runtime
        .request(json!({"type":"fixture_start_children"}))
        .await
        .unwrap();
    let options = json!({"expectedTurnId":start["turnId"],"clientMessageId":"automation"});
    session
        .steer_active_turn(json!("child notification"), options)
        .await
        .unwrap();
    let before = runtime
        .request(json!({"type":"get_subagents"}))
        .await
        .unwrap();
    assert_eq!(before["subagents"][0]["id"], "child-42");
    session.interrupt_user_work(true).await.unwrap();
    let after = runtime
        .request(json!({"type":"get_subagents"}))
        .await
        .unwrap();
    assert_eq!(after["subagents"], json!([]));
    assert_eq!(after["aborts"], 1);
    let mut canceled = Vec::new();
    let mut ended = 0;
    while let Ok(event) = events.try_recv() {
        if event["type"] == "turn_canceled" {
            assert_eq!(event["turnId"], start["turnId"]);
            ended += 1;
        }
        if event["event"]["status"] == "canceled" {
            canceled.push(event["event"]["id"].as_str().unwrap().to_owned());
        }
    }
    canceled.sort();
    assert_eq!(canceled, ["child-42", "missing-child"]);
    assert_eq!(ended, 1);
    runtime
        .request(json!({"type":"fixture_child_result"}))
        .await
        .unwrap();
    let mut aborted = false;
    let mut dismissed = false;
    until(&mut events, |event| {
        assert_ne!(event["type"], "provider_subagent");
        assert_ne!(event["type"], "turn_started");
        assert_ne!(event["type"], "permission_requested");
        aborted |= event["item"]["message"] == "Late continuation aborted";
        dismissed |= event["item"]["message"] == "Late dialog declined";
        aborted && dismissed
    })
    .await;
    let next = session
        .start_turn(json!("no assistant"), json!({}))
        .await
        .unwrap();
    let done = until(&mut events, |event| event["type"] == "turn_completed").await;
    assert_eq!(done["turnId"], next["turnId"]);
    session.close().await.unwrap();
}

#[tokio::test]
async fn omp_user_stop_during_partial_native_fanout_catches_all_twelve_workers() {
    for registered in [1, 6, 11] {
        let (_root, session, mut events) =
            open_fixture_with_args(false, &[INTERRUPT_FIXTURE, "--psess-background-fixture"]).await;
        let runtime = session.inner.runtime().unwrap();
        session
            .start_turn(json!("queue fixture"), json!({}))
            .await
            .unwrap();
        runtime
            .request(json!({"type":"fixture_fanout","registered":registered}))
            .await
            .unwrap();
        until(&mut events, |e| {
            e["item"]["message"] == "Partial roster registered"
        })
        .await;
        let before = runtime
            .request(json!({"type":"get_subagents"}))
            .await
            .unwrap();
        assert_eq!(before["subagents"].as_array().unwrap().len(), registered);
        let jobs = session.provider_tasks();
        assert_eq!(jobs[0]["kind"], "shell");
        tokio::time::timeout(Duration::from_secs(3), session.interrupt_user_work(true))
            .await
            .expect("one bounded stop for the entire group")
            .unwrap();
        let after = runtime
            .request(json!({"type":"get_subagents"}))
            .await
            .unwrap();
        assert_eq!(after["subagents"], json!([]), "{registered} registered");
        assert_eq!(after["aborts"], 1);
        assert_eq!(after["canceled"].as_array().unwrap().len(), 12);
        assert_eq!(after["jobsCanceled"], true);
        assert_eq!(session.provider_tasks(), jobs);
        assert!(
            !session
                .inner
                .state
                .lock()
                .unwrap()
                .mapper
                .has_running_omp_children()
        );
        session.close().await.unwrap();
    }
}

#[tokio::test]
async fn omp_user_stop_late_sibling_after_new_prompt_spares_a_replacement_worker() {
    let (_root, session, mut events) = open_fixture_with_args(true, &[INTERRUPT_FIXTURE]).await;
    let runtime = session.inner.runtime().unwrap();
    session
        .start_turn(json!("queue fixture"), json!({}))
        .await
        .unwrap();
    runtime
        .request(json!({"type":"fixture_fanout","registered":1}))
        .await
        .unwrap();
    until(&mut events, |e| {
        e["item"]["message"] == "Partial roster registered"
    })
    .await;
    session.interrupt_user_work(true).await.unwrap();
    let next = session
        .start_turn(json!("queue fixture"), json!({"clientMessageId":"next"}))
        .await
        .unwrap();
    until(&mut events, |e| e["item"]["clientMessageId"] == "next").await;
    runtime
        .request(json!({"type":"fixture_late_worker"}))
        .await
        .unwrap();
    until(&mut events, |e| {
        assert_ne!(e["event"]["id"], "late-worker");
        assert!(!terminal_event(e));
        e["item"]["message"] == "Stopped late worker"
    })
    .await;
    let after = runtime
        .request(json!({"type":"get_subagents"}))
        .await
        .unwrap();
    assert_eq!(after["aborts"], 1);
    assert_eq!(
        after["subagents"],
        json!([
            {"id":"child-42","status":"running","parentToolCallId":"replacement"}
        ])
    );
    {
        let state = session.inner.state.lock().unwrap();
        assert_eq!(state.active.as_deref(), next["turnId"].as_str());
        assert_eq!(state.mapper.omp_owner("child-42"), Some("replacement"));
    }
    session.close().await.unwrap();
}

#[tokio::test]
async fn omp_user_steer_command_keeps_running_workers_jobs_and_approval() {
    let (_root, session, mut events) = open_fixture_with_args(false, &[INTERRUPT_FIXTURE]).await;
    let runtime = session.inner.runtime().unwrap();
    let start = session
        .start_turn(json!("queue fixture"), json!({}))
        .await
        .unwrap();
    runtime
        .request(json!({"type":"fixture_fanout","registered":2}))
        .await
        .unwrap();
    runtime
        .request(json!({"type":"fixture_permission"}))
        .await
        .unwrap();
    until(&mut events, |e| e["request"]["id"] == "old-approval").await;
    oob(&session, "/steer keep working").await.unwrap();
    let queued = until(&mut events, |e| {
        assert!(!terminal_event(e));
        e["type"] == "provider_queue_changed"
    })
    .await;
    assert_eq!(queued["messages"], json!([{"text":"keep working"}]));
    assert_eq!(session.pending_permissions()[0]["id"], "old-approval");
    let after = runtime
        .request(json!({"type":"get_subagents"}))
        .await
        .unwrap();
    assert_eq!(after["aborts"], 0);
    assert_eq!(after["jobsCanceled"], false);
    assert_eq!(after["canceled"], json!([]));
    assert_eq!(
        after["subagents"],
        json!([
            {"id":"child-42","status":"running","parentToolCallId":"spawn"},
            {"id":"worker-0","status":"running","parentToolCallId":"spawn"}
        ])
    );
    assert_eq!(
        session.inner.state.lock().unwrap().active.as_deref(),
        start["turnId"].as_str()
    );
    session.close().await.unwrap();
}

#[tokio::test]
async fn omp_user_steer_only_clears_prior_permissions_when_requested_and_accepted() {
    let (_root, session, mut events) = open_fixture_with_args(true, &[INTERRUPT_FIXTURE]).await;
    let runtime = session.inner.runtime().unwrap();
    let start = session
        .start_turn(json!("queue fixture"), json!({}))
        .await
        .unwrap();
    runtime
        .request(json!({"type":"fixture_permission"}))
        .await
        .unwrap();
    until(&mut events, |e| e["request"]["id"] == "old-approval").await;
    let options = json!({"expectedTurnId":start["turnId"]});
    let reply = session
        .steer_active_turn(json!("continue"), options)
        .await
        .unwrap();
    assert_eq!(reply["status"], "accepted");
    assert_eq!(session.pending_permissions()[0]["id"], "old-approval");

    let clear = json!({"expectedTurnId":start["turnId"],"clearPendingPermissions":true});
    assert!(
        session
            .steer_active_turn(json!("refuse"), clear.clone())
            .await
            .is_err()
    );
    assert_eq!(session.pending_permissions()[0]["id"], "old-approval");
    let reply = session
        .steer_active_turn(json!("redirect"), clear)
        .await
        .unwrap();
    assert_eq!(reply["status"], "accepted");
    until(&mut events, |e| {
        e["item"]["message"] == "Previous request declined"
    })
    .await;
    assert!(
        session
            .respond_to_permission("old-approval", json!({"behavior":"allow"}))
            .await
            .is_err()
    );
    let remaining = session.pending_permissions();
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0]["id"], "new-question");
    session.interrupt_user_work(true).await.unwrap();
    assert!(session.pending_permissions().is_empty());
    session.close().await.unwrap();
}

#[tokio::test]
async fn omp_user_compact_does_not_prompt_when_the_native_builtin_is_absent() {
    let (_root, session, mut events) = open_fixture_with_args(true, &["--psess-no-compact"]).await;
    let refusal = oob(&session, "/compact").await.unwrap_err();
    assert!(refusal.to_string().contains("built-in /compact"));
    let turn = session
        .start_turn(json!("no assistant"), json!({}))
        .await
        .unwrap();
    let terminal = until(&mut events, |e| {
        assert_ne!(e["item"]["type"], "compaction");
        terminal_event(e)
    })
    .await;
    assert_eq!(terminal["turnId"], turn["turnId"]);
    assert_eq!(terminal["type"], "turn_completed");
    session.close().await.unwrap();
}

#[tokio::test]
async fn omp_user_stop_aborts_native_retry_and_idle_manual_compaction() {
    let (_root, session, mut events) = open_fixture_with_args(true, &[INTERRUPT_FIXTURE]).await;
    let runtime = session.inner.runtime().unwrap();
    let start = session
        .start_turn(json!("queue fixture"), json!({}))
        .await
        .unwrap();
    runtime
        .request(json!({"type":"fixture_retry"}))
        .await
        .unwrap();
    until(&mut events, |e| e["item"]["name"] == "omp_auto_retry").await;
    session.interrupt_user_work(true).await.unwrap();
    let retry = until(&mut events, |e| {
        e["item"]["metadata"]["source"] == "omp_auto_retry_end"
    })
    .await;
    assert_eq!(retry["item"]["error"], "Retry cancelled");
    let ended = until(&mut events, terminal_event).await;
    assert_eq!(ended["type"], "turn_canceled");
    assert_eq!(ended["turnId"], start["turnId"]);
    let compact = tokio::spawn(
        session
            .clone()
            .prepare_out_of_band(&json!("/compact preserve  paths"))
            .unwrap(),
    );
    until(&mut events, |e| {
        assert_ne!(e["type"], "turn_started");
        assert_ne!(e["item"]["type"], "user_message");
        e["item"]["type"] == "compaction" && e["item"]["status"] == "loading"
    })
    .await;
    session.interrupt_user_work(false).await.unwrap();
    tokio::time::timeout(Duration::from_secs(3), compact)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    until(&mut events, |e| {
        e["item"]["message"] == "Compaction stopped: Compaction aborted"
    })
    .await;
    let after = runtime
        .request(json!({"type":"get_subagents"}))
        .await
        .unwrap();
    assert_eq!(after["aborts"], 2);
    session.close().await.unwrap();
}

#[tokio::test]
async fn omp_user_steer_completed_before_ack_does_not_request_a_second_delivery() {
    for family in ["omp", "pi"] {
        let (_root, session, mut events) = open_native_fixture(family, true, &[]).await;
        let runtime = session.inner.runtime().unwrap();
        let turn = session
            .start_turn(json!("queue fixture"), json!({}))
            .await
            .unwrap();
        if family == "omp" {
            until(&mut events, |event| {
                event["item"]["text"] == "queue fixture"
            })
            .await;
        }
        let steering = session.clone();
        let id = turn["turnId"].clone();
        let reply = tokio::spawn(async move {
            steering
                .steer_active_turn(
                    json!("finish before ack"),
                    json!({"expectedTurnId":id,"clientMessageId":"delivered"}),
                )
                .await
        });
        if family == "omp" {
            until(&mut events, |event| {
                event["item"]["clientMessageId"] == "delivered"
            })
            .await;
            // OMP receives the terminal frame before the ACK, but deliberately
            // defers the idle probe until the steer releases the operation lock.
            until(&mut events, |event| {
                event["item"]["message"] == "Terminal frame sent"
            })
            .await;
            assert!(session.inner.state.lock().unwrap().settling);
        } else {
            assert_eq!(
                until(&mut events, terminal_event).await["turnId"],
                turn["turnId"]
            );
        }
        runtime
            .request(json!({"type":"fixture_ack_finished_steer"}))
            .await
            .unwrap();
        let ack = reply.await.unwrap().unwrap();
        assert_eq!(ack["status"], "accepted");
        assert_eq!(ack["recordsOnDelivery"], family == "omp");
        if family == "omp" {
            assert_eq!(
                until(&mut events, terminal_event).await["turnId"],
                turn["turnId"]
            );
        }
        let next = session
            .start_turn(json!("no assistant"), json!({}))
            .await
            .unwrap();
        let ended = until(&mut events, |event| {
            assert_ne!(event["item"]["clientMessageId"], "delivered");
            terminal_event(event)
        })
        .await;
        assert_eq!(ended["turnId"], next["turnId"]);
        session.close().await.unwrap();
    }
}

#[tokio::test]
async fn omp_burst_withdraws_only_unread_steers_and_preserves_the_next_prompt_identity() {
    let (_root, session, mut events) = open_fixture_with_args(true, &[INTERRUPT_FIXTURE]).await;
    let runtime = session.inner.runtime().unwrap();
    let start = session
        .start_turn(json!("queue fixture"), json!({"clientMessageId":"initial"}))
        .await
        .unwrap();
    until(&mut events, |e| e["item"]["clientMessageId"] == "initial").await;
    runtime
        .request(json!({"type":"fixture_start_children","workers":11}))
        .await
        .unwrap();
    let roster = || runtime.request(json!({"type":"get_subagents"}));
    let options = |id: &str| json!({"expectedTurnId":start["turnId"],"clientMessageId":id});
    let before = roster().await.unwrap();
    assert_eq!(before["subagents"].as_array().unwrap().len(), 12);
    assert!(
        session
            .steer_active_turn(json!("refuse"), options("rejected"))
            .await
            .is_err()
    );
    assert_eq!(roster().await.unwrap(), before);
    for (id, text) in [("a", "same"), ("b", "same"), ("c", "no assistant")] {
        let ack = session
            .steer_active_turn(json!(text), options(id))
            .await
            .unwrap();
        assert_eq!(ack["status"], "accepted");
        let queue = until(&mut events, |e| e["type"] == "provider_queue_changed").await;
        assert_eq!(
            queue["messages"].as_array().unwrap().last().unwrap()["clientMessageId"],
            id
        );
        assert_eq!(roster().await.unwrap(), before);
    }
    runtime
        .request(json!({"type":"fixture_read_steer"}))
        .await
        .unwrap();
    let echo = until(&mut events, |e| e["item"]["type"] == "user_message").await;
    assert_eq!(echo["item"]["clientMessageId"], "a");
    let queue = until(&mut events, |e| e["type"] == "provider_queue_changed").await;
    assert_eq!(
        queue["messages"],
        json!([
            {"text":"same","clientMessageId":"b"},
            {"text":"no assistant","clientMessageId":"c"}
        ])
    );
    session.interrupt_user_work(true).await.unwrap();
    let after = roster().await.unwrap();
    assert_eq!(after["subagents"], json!([]));
    assert_eq!(after["canceled"].as_array().unwrap().len(), 12);
    let warning = until(&mut events, |e| {
        assert_ne!(e["item"]["type"], "user_message");
        e["item"]["metadata"]["ompQueueWithdrawal"].is_object()
    })
    .await;
    let message = warning["item"]["message"].as_str().unwrap();
    assert_eq!(message.matches("• same").count(), 1);
    assert!(message.contains("no assistant") && !message.contains("refuse"));
    let next = session
        .start_turn(json!("no assistant"), json!({"clientMessageId":"next"}))
        .await
        .unwrap();
    let echo = until(&mut events, |e| e["item"]["type"] == "user_message").await;
    assert_eq!(echo["item"]["clientMessageId"], "next");
    let done = until(&mut events, |e| e["type"] == "turn_completed").await;
    assert_eq!(done["turnId"], next["turnId"]);
    session.close().await.unwrap();
}

#[tokio::test]
async fn omp_user_steer_resumes_paused_turn_and_keeps_prior_task_results() {
    use crate::providers::api::PromptDeliveryError;
    let (_root, session, mut events) = open_fixture_with_args(false, &[INTERRUPT_FIXTURE]).await;
    let runtime = session.inner.runtime().unwrap();
    let start = session
        .start_turn(json!("pause fixture"), json!({}))
        .await
        .unwrap();
    until(&mut events, |event| event["type"] == "turn_waiting").await;
    runtime
        .request(json!({"type":"fixture_start_children"}))
        .await
        .unwrap();
    let options = json!({"expectedTurnId":start["turnId"],"clientMessageId":"redirect-id"});
    let slash = json!([{"type":"text","text":" "},{"type":"text","text":"/status"}]);
    let unsent = session
        .steer_active_turn(slash, options.clone())
        .await
        .unwrap_err();
    assert!(
        !unsent
            .downcast_ref::<PromptDeliveryError>()
            .unwrap()
            .rejected
    );
    let refused = session
        .steer_active_turn(json!("refuse"), options.clone())
        .await
        .unwrap_err();
    assert!(
        refused
            .downcast_ref::<PromptDeliveryError>()
            .unwrap()
            .rejected
    );
    let reply = session
        .steer_active_turn(json!("redirect"), options)
        .await
        .unwrap();
    assert_eq!(reply["status"], "accepted");
    assert_eq!(reply["recordsOnDelivery"], true);
    let message = until(&mut events, |event| {
        assert_ne!(event["event"]["status"], "canceled");
        event["item"]["clientMessageId"] == "redirect-id"
    })
    .await;
    assert_eq!(message["item"]["text"], "redirect");
    let after = runtime
        .request(json!({"type":"get_subagents"}))
        .await
        .unwrap();
    assert_eq!(after["aborts"], 0);
    assert_eq!(after["jobsCanceled"], false);
    assert_eq!(after["canceled"], json!([]));
    assert_eq!(
        after["subagents"],
        json!([
            {"id":"child-42","status":"running"},
            {"id":"next","status":"running","parentToolCallId":"new-call"}
        ])
    );
    runtime
        .request(json!({"type":"fixture_child_result"}))
        .await
        .unwrap();
    until(&mut events, |event| {
        assert!(!terminal_event(event));
        assert_ne!(event["event"]["status"], "canceled");
        event["event"]["id"] == "child-42" && event["event"]["item"]["text"] == "old result"
    })
    .await;
    until(&mut events, |event| {
        event["event"]["id"] == "child-42" && event["event"]["status"] == "completed"
    })
    .await;
    assert_eq!(
        session.inner.state.lock().unwrap().active.as_deref(),
        start["turnId"].as_str()
    );
    runtime
        .request(json!({"type":"fixture_terminal"}))
        .await
        .unwrap();
    runtime
        .request(json!({"type":"fixture_settle"}))
        .await
        .unwrap();
    let done = until(&mut events, |event| {
        assert_ne!(event["type"], "turn_canceled");
        event["type"] == "turn_completed"
    })
    .await;
    assert_eq!(done["turnId"], start["turnId"]);
    session.close().await.unwrap();
}

#[tokio::test]
async fn dropped_extension_request_does_not_block_the_next_idle_operation() {
    let (_root, session, mut events) = open_fixture(true).await;
    {
        let request = session.inner.extension("hold_extension", json!({}));
        tokio::pin!(request);
        tokio::select! {
            result = &mut request => panic!("unexpected extension result: {result:?}"),
            _ = until(&mut events, |event| event["item"]["message"] == "Extension waiting") => {}
        }
    }
    assert!(!session.inner.state.lock().unwrap().busy());
    session
        .start_turn(json!("no assistant"), json!({}))
        .await
        .unwrap();
    until(&mut events, |e| e["type"] == "turn_completed").await;
    session.close().await.unwrap();
}

#[tokio::test]
async fn omp_cancel_confirmation_distinguishes_reused_worker_names() {
    let (_root, session, mut events) =
        open_fixture_with_args(true, &[INTERRUPT_FIXTURE, "--psess-reused-child"]).await;
    session.interrupt_user_work(false).await.unwrap();
    let event = until(&mut events, |e| e["event"]["id"] == "child-42").await;
    assert_eq!(event["event"]["toolCallId"], "replacement");
    assert_eq!(
        session
            .inner
            .state
            .lock()
            .unwrap()
            .mapper
            .running_omp_children(),
        ["child-42"]
    );
    session.close().await.unwrap();
}

#[tokio::test]
async fn omp_user_stop_waits_for_a_child_exiting_after_the_first_roster_reply() {
    let (_root, session, mut events) =
        open_fixture_with_args(true, &[INTERRUPT_FIXTURE, "--psess-late-cancel"]).await;
    let runtime = session.inner.runtime().unwrap();
    runtime
        .request(json!({"type":"fixture_start_children"}))
        .await
        .unwrap();
    until(&mut events, |e| e["event"]["id"] == "missing-child").await;
    session.interrupt_user_work(false).await.unwrap();
    assert!(
        !session
            .inner
            .state
            .lock()
            .unwrap()
            .mapper
            .has_running_omp_children()
    );
    let terminal = until(&mut events, |event| event["event"]["id"] == "child-42").await;
    assert_eq!(terminal["event"]["status"], "canceled");
    session.close().await.unwrap();
}

#[tokio::test]
async fn omp_user_stop_does_not_claim_success_for_a_still_live_child() {
    let (_root, session, mut events) =
        open_fixture_with_args(true, &[INTERRUPT_FIXTURE, "--psess-refuse-cancel"]).await;
    let runtime = session.inner.runtime().unwrap();
    runtime
        .request(json!({"type":"fixture_start_children"}))
        .await
        .unwrap();
    until(&mut events, |e| e["event"]["id"] == "missing-child").await;
    let failure = session.interrupt_user_work(false).await.unwrap_err();
    assert!(failure.to_string().contains("child-42"));
    assert_eq!(
        session
            .inner
            .state
            .lock()
            .unwrap()
            .mapper
            .running_omp_children(),
        ["child-42"]
    );
    session.close().await.unwrap();
}

#[tokio::test]
async fn omp_user_stop_idle_parent_cancels_native_roster_without_aborting_shell() {
    let (_root, session, mut events) = open_fixture_with_args(true, &[INTERRUPT_FIXTURE]).await;
    let runtime = session.inner.runtime().unwrap();
    let bash = tokio::spawn(
        session
            .clone()
            .prepare_out_of_band(&json!("/bash fake shell command"))
            .unwrap(),
    );
    until(&mut events, |event| {
        event["item"]["message"] == "Shell started"
    })
    .await;
    session.interrupt_user_work(false).await.unwrap();
    let after = runtime
        .request(json!({"type":"get_subagents"}))
        .await
        .unwrap();
    assert_eq!(after["aborts"], 0);
    assert_eq!(after["subagents"], json!([]));
    let prompt = session
        .start_turn(json!("queue fixture"), json!({}))
        .await
        .unwrap();
    let refusal = session.interrupt_user_work(true).await.unwrap_err();
    assert!(refusal.to_string().contains("/bash-stop"));
    assert_eq!(
        session.inner.state.lock().unwrap().active.as_deref(),
        prompt["turnId"].as_str()
    );
    oob(&session, "/bash-stop").await.unwrap();
    bash.await.unwrap().unwrap();
    let shell = until(&mut events, |event| {
        event["item"]["detail"]["type"] == "shell"
    })
    .await;
    assert_eq!(shell["item"]["detail"]["output"], "captured output");
    session.interrupt_user_work(true).await.unwrap();
    let terminal = until(&mut events, terminal_event).await;
    assert_eq!(terminal["turnId"], prompt["turnId"]);
    assert_eq!(terminal["type"], "turn_canceled");
    session.close().await.unwrap();
}

#[tokio::test]
async fn omp_idle_roster_reconciles_missing_children_after_mapper_wakes_it() {
    let (_root, session, mut events) = open_fixture(true).await;
    session
        .inner
        .runtime()
        .unwrap()
        .request(json!({"type":"fixture_start_children"}))
        .await
        .unwrap();
    for id in ["child-42", "missing-child"] {
        until(&mut events, |event| {
            event["event"]["id"] == id && event["event"]["status"] == "running"
        })
        .await;
    }
    let missing = until(&mut events, |event| event["event"]["status"] == "canceled").await;
    assert_eq!(missing["event"]["id"], "missing-child");
    let running = session
        .inner
        .state
        .lock()
        .unwrap()
        .mapper
        .running_omp_children();
    assert_eq!(running, ["child-42"]);
    session.close().await.unwrap();
}

#[tokio::test]
async fn omp_native_controls_account_pin_auto_and_unsupported_runtime() {
    let (_root, session, mut events) = open_fixture(false).await;
    assert_eq!(session.features()[0]["value"], "kiro/22");
    assert_eq!(
        session.features()[0]["options"][1]["label"],
        "First account"
    );
    session
        .set_feature("oauth_account", json!("kiro/11"))
        .await
        .unwrap();
    assert_eq!(session.features()[0]["value"], "kiro/11");
    session
        .set_feature("oauth_account", json!("automatic"))
        .await
        .unwrap();
    assert_eq!(session.features()[0]["value"], "automatic");
    assert!(
        session
            .list_commands()
            .await
            .unwrap()
            .iter()
            .all(|c| !c["name"].as_str().unwrap().starts_with("psess-account-"))
    );
    let usage = session.usage_session().unwrap();
    assert_eq!(usage["provider"], "configured-omp");
    assert_eq!(usage["providerFamily"], "omp");
    assert_eq!(usage["command"], json!(session.inner.spec.command));
    assert_eq!(
        until(&mut events, |e| e["type"] == "thread_started").await["sessionId"],
        "source"
    );
    assert!(
        events.try_recv().is_err(),
        "account commands must not publish rows or turns"
    );
    session.close().await.unwrap();
    let (_root, old, _events) = open_fixture(true).await;
    assert!(old.features().is_empty());
    assert!(
        old.set_feature("oauth_account", json!("automatic"))
            .await
            .is_err()
    );
    old.close().await.unwrap();
}

#[tokio::test]
async fn omp_account_bridge_skips_trusted_and_disabled_extension_launches() {
    for flags in [
        &["--trusted-extension", "/private/trusted.mjs"][..],
        &["--trusted-extension=/private/trusted.mjs"][..],
        &["--no-extensions"][..],
        &["--no-ui"][..],
    ] {
        let (_root, session, _events) =
            tokio::time::timeout(Duration::from_secs(5), open_fixture_with_args(false, flags))
                .await
                .expect("must not wait for an extension UI result");
        assert!(session.features().is_empty());
        assert!(session.inner.account_command().is_none());
        tokio::time::timeout(Duration::from_secs(5), oob(&session, "/next-thinking"))
            .await
            .unwrap()
            .unwrap();
        assert!(session.features().is_empty());
        assert!(
            !session
                .inner
                .state
                .lock()
                .unwrap()
                .account_command_available
        );
        session.close().await.unwrap();
    }
    let (_root, session, _events) =
        tokio::time::timeout(Duration::from_secs(5), open_fixture(true))
            .await
            .expect("a runtime that does not advertise the UI bridge must not be probed");
    assert!(session.inner.assets.lock().unwrap().is_some());
    assert!(
        !session
            .inner
            .state
            .lock()
            .unwrap()
            .account_command_available
    );
    tokio::time::timeout(Duration::from_secs(5), oob(&session, "/next-thinking"))
        .await
        .unwrap()
        .unwrap();
    assert!(session.features().is_empty());
    session.close().await.unwrap();
}

#[tokio::test]
async fn omp_native_controls_login_dialog_logout_and_catalog_refresh() {
    let (_root, session, mut events) = open_fixture(false).await;
    oob(&session, "/login").await.unwrap();
    assert!(
        until(&mut events, |e| e["item"]["type"] == "notification").await["item"]["message"]
            .as_str()
            .unwrap()
            .contains("kiro — Kiro")
    );
    assert!(
        oob(&session, "/login unsupported")
            .await
            .unwrap_err()
            .to_string()
            .contains("secret input")
    );
    let login = tokio::spawn(
        session
            .clone()
            .prepare_out_of_band(&json!("/login kiro"))
            .unwrap(),
    );
    let link = until(&mut events, |e| e["item"]["type"] == "assistant_message").await;
    assert!(
        link["item"]["text"]
            .as_str()
            .unwrap()
            .contains("https://example.invalid/login")
    );
    let prompt = until(&mut events, |e| e["type"] == "permission_requested").await;
    assert_eq!(prompt["request"]["id"], "paste");
    let rejection = tokio::time::timeout(
        Duration::from_secs(2),
        session.start_turn(json!("not while logging in"), json!({})),
    )
    .await
    .expect("a competing prompt must not block the login response")
    .unwrap_err();
    assert!(rejection.to_string().contains("Wait for OMP login"));
    let rejection =
        tokio::time::timeout(Duration::from_secs(2), session.set_model(Some("kiro/one")))
            .await
            .expect("a competing model change must not block the login response")
            .unwrap_err();
    assert!(rejection.to_string().contains("Wait for OMP login"));
    session
        .respond_to_permission(
            "paste",
            json!({"behavior":"allow","updatedInput":{"answers":{"Response":"fixture-auth-code"}}}),
        )
        .await
        .unwrap();
    let resolution = until(&mut events, |e| e["type"] == "permission_resolved").await;
    assert_eq!(resolution["resolution"], json!({"behavior":"allow"}));
    login.await.unwrap().unwrap();
    let update = until(&mut events, |e| e["type"] == "omp_catalog_changed").await;
    assert_eq!(update["models"][1]["id"], "kiro-work-team/two");
    oob(&session, "/logout").await.unwrap();
    let account = until(&mut events, |e| {
        e["item"]["message"]
            .as_str()
            .is_some_and(|s| s.contains("OMP credentials for kiro"))
    })
    .await;
    assert!(
        account["item"]["message"]
            .as_str()
            .unwrap()
            .contains("#22: Second account")
    );
    oob(&session, "/logout kiro 22").await.unwrap();
    assert!(session.features().is_empty());
    assert_eq!(
        until(&mut events, |e| e["type"] == "omp_catalog_changed").await["models"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    session.close().await.unwrap();
}

#[tokio::test]
async fn omp_native_controls_queue_never_edits_ambiguous_or_claimed_entries() {
    let (_root, session, mut events) = open_fixture(false).await;
    oob(&session, "/queue").await.unwrap();
    assert!(
        until(&mut events, |e| e["item"]["type"] == "notification").await["item"]["message"]
            .as_str()
            .unwrap()
            .contains("1. [steering, already delivering] claimed")
    );
    assert!(
        oob(&session, "/queue remove 1")
            .await
            .unwrap_err()
            .to_string()
            .contains("already delivering")
    );
    assert!(
        oob(&session, "/queue remove 3")
            .await
            .unwrap_err()
            .to_string()
            .contains("identical text")
    );
    assert!(
        oob(&session, "/queue promote 4")
            .await
            .unwrap_err()
            .to_string()
            .contains("Only follow-up")
    );
    oob(&session, "/queue remove 4").await.unwrap();
    assert!(
        oob(&session, "/queue promote 5")
            .await
            .unwrap_err()
            .to_string()
            .contains("changed since")
    );
    oob(&session, "/queue").await.unwrap();
    oob(&session, "/queue promote 5").await.unwrap();
    oob(&session, "/queue mode steering all").await.unwrap();
    oob(&session, "/queue mode follow-up one").await.unwrap();
    session.close().await.unwrap();
}

#[tokio::test]
async fn omp_btw_resumes_last_updated_topic_and_streams_without_steering() -> Result<()> {
    let (_root, session, mut events) = open_fixture(true).await;
    for command in [
        "/btw",
        "/btw-reply @older",
        "/steer /btw nested",
        "/follow-up /btw-stop",
    ] {
        assert!(oob(&session, command).await.is_err(), "{command}");
    }
    let main = session
        .start_turn(json!("queue fixture"), json!({}))
        .await?;
    until(&mut events, |e| e["item"]["text"] == "queue fixture").await;
    for (command, topic) in [
        ("/btw-reply explain  more", "older"),
        ("/btw-reply @newer explain  more", "newer"),
    ] {
        oob(&session, command).await?;
        let done = until(&mut events, |e| {
            assert!(!terminal_event(e));
            assert_ne!(e["item"]["type"], "user_message");
            e["item"]["metadata"]["source"] == "omp_btw" && e["item"]["status"] == "completed"
        })
        .await;
        assert_eq!(done["item"]["detail"]["label"], "explain  more");
        assert_eq!(
            done["item"]["detail"]["text"],
            format!("answered on {topic}")
        );
    }
    oob(&session, "/btw-history @older").await?;
    let history = until(&mut events, |e| {
        e["item"]["message"]
            .as_str()
            .is_some_and(|s| s.starts_with("BTW @older"))
    })
    .await;
    let text = history["item"]["message"].as_str().unwrap();
    assert!(text.contains("first") && text.contains("two") && !text.contains("new topic"));
    oob(&session, "/btw still running").await?;
    assert!(
        oob(&session, "/btw duplicate")
            .await
            .unwrap_err()
            .to_string()
            .contains("still running")
    );
    let partial = until(&mut events, |e| {
        e["item"]["detail"]["text"] == "partial answer"
    })
    .await;
    assert_eq!(partial["item"]["status"], "running");
    assert_eq!(
        session.inner.state.lock().unwrap().active.as_deref(),
        main["turnId"].as_str()
    );
    session.close().await?;
    let canceled = until(&mut events, |e| e["item"]["status"] == "canceled").await;
    assert_eq!(canceled["item"]["callId"], partial["item"]["callId"]);
    Ok(())
}

#[tokio::test]
async fn omp_native_controls_retry_subagents_and_cancelled_shell_row() {
    let (_root, session, mut events) = open_fixture(false).await;
    oob(&session, "/autoretry off").await.unwrap();
    oob(&session, "/autoretry").await.unwrap();
    oob(&session, "/retry-stop").await.unwrap();
    oob(&session, "/subagents").await.unwrap();
    oob(&session, "/subagent-steer child-42 save  two spaces")
        .await
        .unwrap();
    oob(&session, "/subagent-cancel child-42").await.unwrap();
    let subagents = until(&mut events, |e| {
        e["item"]["message"]
            .as_str()
            .is_some_and(|s| s.starts_with("OMP subagents:"))
    })
    .await;
    assert!(
        subagents["item"]["message"]
            .as_str()
            .unwrap()
            .contains("child-42 — Scout (running)")
    );
    let bash = tokio::spawn(
        session
            .clone()
            .prepare_out_of_band(&json!("/bash fake shell command"))
            .unwrap(),
    );
    until(&mut events, |e| e["item"]["message"] == "Shell started").await;
    let mutation = tokio::sync::Mutex::new(());
    tokio::time::timeout(Duration::from_secs(3), async {
        // The manager holds this lane while admitting a prompt. The shell's
        // response cannot be required for admission, since stop also uses it.
        let _mutation = mutation.lock().await;
        let prompt = session
            .start_turn(json!("prompt during shell"), json!({}))
            .await
            .unwrap();
        let acknowledgement = session
            .native_acknowledgement(prompt["turnId"].as_str().unwrap())
            .unwrap();
        assert!(matches!(
            acknowledgement.await,
            crate::providers::api::PromptAck::Accepted(_)
        ));
    })
    .await
    .expect("shell is still running and must not hold the operation gate");
    let _mutation = mutation.lock().await;
    oob(&session, "/bash-stop").await.unwrap();
    bash.await.unwrap().unwrap();
    let shell = until(&mut events, |e| e["item"]["detail"]["type"] == "shell").await;
    assert_eq!(shell["item"]["detail"]["output"], "captured output");
    assert_eq!(shell["item"]["detail"]["exitCode"], 130);
    assert_eq!(shell["item"]["status"], "canceled");
    oob(&session, "/bash long build").await.unwrap();
    let shell = until(&mut events, |e| e["item"]["detail"]["type"] == "shell").await;
    assert_eq!(
        shell["item"]["detail"]["output"],
        "shortened\n[Full output: local://17.log]"
    );
    assert_eq!(shell["item"]["status"], "failed");
    session.close().await.unwrap();
}

#[tokio::test]
async fn omp_operator_text_blocks_route_controls_without_running_attachments() -> Result<()> {
    let (_root, session, _events) = open_fixture(false).await;
    let cycle = json!([{"type":"text","text":"/NEXT-THINKING"}]);
    assert!(session.out_of_band_requires_order(&cycle));
    session.clone().prepare_out_of_band(&cycle).unwrap().await?;
    assert_eq!(session.runtime_info().await?["thinkingOptionId"], "high");

    for command in [
        "/next-thinking",
        "/todo edit 1.1 changed",
        "/reload tree",
        "/btw attached",
    ] {
        let attached = json!([
            {"type":"text","contextKind":"chat_history","text":"previous conversation"},
            {"type":"text","text":command}
        ]);
        let run = session.clone().prepare_out_of_band(&attached).unwrap();
        assert!(
            run.await
                .unwrap_err()
                .to_string()
                .contains("without attachments")
        );
    }
    assert_eq!(session.runtime_info().await?["thinkingOptionId"], "high");
    for block in [
        json!({"type":"text","mimeType":"text/plain","text":"/bash echo file"}),
        json!({"type":"text","text":"/todo append check fixture"}),
    ] {
        assert!(
            session
                .clone()
                .prepare_out_of_band(&json!([block]))
                .is_none()
        );
    }
    session.close().await
}

#[tokio::test]
async fn omp_native_controls_cycle_updates_model_thinking_and_account_options() {
    let (_root, session, mut events) = open_fixture(false).await;
    oob(&session, "/next-model").await.unwrap();
    let model = until(&mut events, |e| e["type"] == "model_changed").await;
    assert_eq!(model["model"], "openai-codex/one");
    assert_eq!(session.features()[0]["options"][1]["id"], "openai-codex/31");
    assert!(
        session
            .set_feature("oauth_account", json!("kiro/11"))
            .await
            .is_err()
    );
    oob(&session, "/next-thinking").await.unwrap();
    assert_eq!(
        until(&mut events, |e| e["type"] == "model_changed").await["thinkingOptionId"],
        "high"
    );
    oob(&session, "/next-thinking").await.unwrap();
    let changed = until(&mut events, |e| e["type"] == "model_changed").await;
    assert_eq!(changed["thinkingOptionId"], "auto");
    assert_eq!(changed["runtimeInfo"]["thinkingOptionId"], "auto");
    until(&mut events, |e| {
        e["item"]["message"] == "OMP thinking level: auto."
    })
    .await;
    session.close().await.unwrap();
}

#[tokio::test]
async fn omp_pause_keeps_the_active_turn_and_stop_releases_the_gate_last() -> Result<()> {
    let (_root, session, mut events) =
        open_fixture_with_args(false, &[PAUSE_FIXTURE, INTERRUPT_FIXTURE]).await;
    let commands = session.list_commands().await?;
    for name in ["pause", "resume"] {
        let mut matches = commands.iter().filter(|c| c["name"] == name);
        assert_eq!(matches.next().unwrap()["argumentHint"], "");
        assert!(matches.next().is_none());
        let command = json!(format!("/{name}"));
        assert!(session.is_side_question_command(&command));
        assert!(session.out_of_band_requires_order(&command));
    }
    assert_eq!(session.runtime_info().await?["extra"]["ompPaused"], false);
    let turn = session
        .start_turn(json!("queue fixture"), json!({}))
        .await?;
    until(&mut events, |e| e["item"]["text"] == "queue fixture").await;
    for (command, paused, message) in [
        ("/pause", true, "In-flight work"),
        ("/pause", true, "already paused"),
        ("/resume", false, "OMP resumed"),
        ("/resume", false, "not paused"),
        ("/pause", true, "In-flight work"),
    ] {
        oob(&session, command).await?;
        until(&mut events, |e| {
            assert!(!terminal_event(e));
            assert_ne!(e["item"]["type"], "user_message");
            e["item"]["metadata"]["outOfBand"] == true
                && e["item"]["message"]
                    .as_str()
                    .is_some_and(|s| s.contains(message))
        })
        .await;
        assert_eq!(session.runtime_info().await?["extra"]["ompPaused"], paused);
        assert_eq!(
            session.inner.state.lock().unwrap().active.as_deref(),
            turn["turnId"].as_str()
        );
    }
    let roster = session
        .inner
        .runtime()?
        .request(json!({"type":"get_subagents"}))
        .await?;
    assert_eq!(roster["aborts"], 0);
    assert_eq!(roster["subagents"][0]["id"], "child-42");
    assert!(oob(&session, "/pause now").await.is_err());
    let error = oob(&session, "/resume another").await.unwrap_err();
    assert!(error.to_string().contains("replace the conversation"));
    assert_eq!(session.runtime_info().await?["extra"]["ompPaused"], true);
    session.interrupt_user_work(true).await?;
    assert_eq!(session.runtime_info().await?["extra"]["ompPaused"], false);
    session.close().await
}

#[tokio::test]
async fn omp_pause_when_idle_is_live_only_and_does_not_create_a_turn() -> Result<()> {
    let (_root, session, mut events) = open_fixture_with_args(false, &[PAUSE_FIXTURE]).await;
    let handle = session.describe_persistence().unwrap();
    oob(&session, "/pause").await?;
    until(&mut events, |e| {
        assert_ne!(e["type"], "turn_started");
        e["runtimeInfo"]["extra"]["ompPaused"] == true
    })
    .await;
    assert_eq!(session.describe_persistence().unwrap(), handle);
    oob(&session, "/resume").await?;
    until(&mut events, |e| {
        assert_ne!(e["type"], "turn_started");
        e["runtimeInfo"]["extra"]["ompPaused"] == false
    })
    .await;
    session.close().await
}

#[tokio::test]
async fn omp_pause_requires_a_live_gate_not_a_native_picker_or_a_bridge_alone() -> Result<()> {
    for (hide_bridge, flags) in [(true, &[PAUSE_FIXTURE][..]), (false, &[][..])] {
        let (_root, session, _events) = open_fixture_with_args(hide_bridge, flags).await;
        let commands = session.list_commands().await?;
        for name in ["pause", "resume"] {
            assert!(!commands.iter().any(|c| c["name"] == name));
            let error = oob(&session, &format!("/{name}")).await.unwrap_err();
            assert!(error.to_string().contains("does not support pause"));
        }
        assert!(session.runtime_info().await?["extra"]["ompPaused"].is_null());
        session.close().await?;
    }
    Ok(())
}

#[tokio::test]
async fn omp_context_actions_are_session_scoped_and_do_not_prompt_older_runtimes() -> Result<()> {
    let (_root, session, mut events) =
        open_fixture_with_args(false, &["--psess-session-controls"]).await;
    let commands = session.list_commands().await?;
    for name in ["refresh", "compact-cancel"] {
        assert!(commands.iter().any(|c| c["name"] == name));
    }
    assert!(session.out_of_band_requires_order(&json!("/compact-cancel")));
    for expected in ["Cancelled the compaction", "No compaction is queued"] {
        oob(&session, "/compact-cancel").await?;
        until(&mut events, |event| {
            event["item"]["message"]
                .as_str()
                .is_some_and(|s| s.starts_with(expected))
        })
        .await;
    }
    assert!(oob(&session, "/compact-cancel now").await.is_err());
    assert!(oob(&session, "/reload").await.is_err());
    assert!(oob(&session, "/refresh tree").await.is_err());
    oob(&session, "/reload-plugins").await?;
    until(&mut events, |e| {
        e["item"]["message"] == "Reloaded plugin skills."
    })
    .await;
    assert!(
        session
            .start_turn(json!("/refresh now"), json!({}))
            .await
            .is_err()
    );
    session.start_turn(json!("/refresh"), json!({})).await?;
    until(&mut events, |e| {
        e["item"]["text"] == "Applied held changes."
    })
    .await;
    until(&mut events, |e| e["type"] == "turn_completed").await;
    session.close().await?;

    let (_root, older, _events) = open_fixture(false).await;
    assert!(
        !older
            .list_commands()
            .await?
            .iter()
            .any(|c| c["name"] == "compact-cancel")
    );
    assert!(oob(&older, "/compact-cancel").await.is_err());
    assert!(
        !older
            .list_commands()
            .await?
            .iter()
            .any(|c| c["name"] == "reload")
    );
    let refusal = oob(&older, "/reload keep").await.unwrap_err();
    assert!(refusal.to_string().contains("built-in /reload"));
    assert!(oob(&older, "/reload-plugins").await.is_err());
    let error = older
        .start_turn(json!("/refresh"), json!({}))
        .await
        .unwrap_err();
    assert!(error.to_string().contains("built-in /refresh"));
    older.close().await
}

#[tokio::test]
async fn omp_reload_tree_is_ordered_and_keeps_the_foreground_and_its_children() -> Result<()> {
    let (root, session, mut events) = open_fixture_with_args(true, &[INTERRUPT_FIXTURE]).await;
    std::fs::write(root.path().join("reload-supported"), "")?;
    let runtime = session.inner.runtime()?;
    let start = session
        .start_turn(json!("queue fixture"), json!({}))
        .await?;
    runtime
        .request(json!({"type":"fixture_start_children"}))
        .await?;
    until(&mut events, |e| e["item"]["text"] == "queue fixture").await;
    for command in [
        "/reload tree now",
        "/reload-plugins keep",
        "/follow-up /reload",
        "/steer /refresh",
    ] {
        assert!(oob(&session, command).await.is_err(), "{command}");
    }
    let with_image = json!([{"type":"text","text":"/reload"},{"type":"image","data":"AA=="}]);
    assert!(
        session
            .clone()
            .prepare_out_of_band(&with_image)
            .unwrap()
            .await
            .is_err()
    );
    for (command, reply) in [
        ("/refresh", "Applied held changes."),
        ("/reload-plugins", "Held for the warm prompt cache."),
        ("/reload tree", "Reloaded 1 subagent."),
        ("/REFRESH:KEEP tree", "Kept cache.\nReloaded 1 subagent."),
        ("/reload tree keep", "Kept cache.\nReloaded 1 subagent."),
    ] {
        assert!(session.out_of_band_requires_order(&json!(command)));
        oob(&session, command).await?;
        until(&mut events, |e| {
            assert!(!terminal_event(e));
            e["item"]["message"] == reply
        })
        .await;
        assert_eq!(
            session.inner.state.lock().unwrap().active.as_deref(),
            start["turnId"].as_str()
        );
    }
    let commands = session.list_commands().await?;
    assert!(commands.iter().any(|c| c["name"] == "new-skill"));
    assert!(
        commands
            .iter()
            .any(|c| c["name"] == "reload" && c["argumentHint"] == "[tree] [keep]")
    );
    let roster = runtime.request(json!({"type":"get_subagents"})).await?;
    assert_eq!(roster["aborts"], 0);
    assert_eq!(roster["subagents"][0]["id"], "child-42");
    session.close().await
}

#[tokio::test]
async fn omp_session_controls_and_efforts_follow_the_native_session() -> Result<()> {
    let (root, session, mut events) =
        open_fixture_with_args(false, &["--psess-session-controls"]).await;
    let info = session.runtime_info().await?;
    assert_eq!(info["extra"]["ompModelPreset"], "Work");
    let options = info["extra"]["ompThinkingOptions"].as_array().unwrap();
    for level in ["persistent", "deep-next"] {
        assert!(options.iter().any(|o| o["id"] == level));
        session.set_thinking_option(Some(level)).await?;
        let event = until(&mut events, |e| e["type"] == "thinking_option_changed").await;
        assert_eq!(event["thinkingOptionId"], level);
        assert_eq!(
            session.describe_persistence().unwrap()["metadata"]["thinkingOptionId"],
            level
        );
    }
    assert!(
        session
            .set_thinking_option(Some("not-offered"))
            .await
            .is_err()
    );
    assert_eq!(
        session.runtime_info().await?["thinkingOptionId"],
        "deep-next"
    );
    for (id, enabled) in [
        ("precise_mode", true),
        ("wait_watchdog", true),
        ("text_tool_calls", false),
    ] {
        assert!(session.set_feature(id, json!("true")).await.is_err());
        session.set_feature(id, json!(enabled)).await?;
        assert!(
            session
                .features()
                .iter()
                .any(|f| f["id"] == id && f["value"] == enabled)
        );
    }
    session.set_feature("precise_mode", json!(false)).await?;
    session.set_mode("ask").await?;
    assert!(
        session
            .features()
            .iter()
            .any(|f| f["id"] == "text_tool_calls" && f["value"] == false)
    );
    session.set_feature("text_tool_calls", json!(true)).await?;
    oob(&session, "/next-model").await?;
    std::fs::write(root.path().join("reload-supported"), "")?;
    oob(&session, "/reload").await?;
    until(&mut events, |e| e["type"] == "omp_catalog_changed").await;
    assert!(
        session
            .features()
            .iter()
            .any(|f| f["id"] == "text_tool_calls" && f["value"] == true)
    );
    assert!(
        session
            .features()
            .iter()
            .any(|f| f["id"] == "wait_watchdog" && f["value"] == true)
    );
    session.close().await?;
    let (_root, legacy, _events) = open_fixture(false).await;
    assert!(
        !legacy
            .features()
            .iter()
            .any(|f| f["id"] == "text_tool_calls")
    );
    assert!(
        legacy
            .set_feature("text_tool_calls", json!(true))
            .await
            .is_err()
    );
    legacy.close().await?;
    let (_root, other, _events) = open_fixture(true).await;
    assert!(
        other
            .set_feature("precise_mode", json!(true))
            .await
            .is_err()
    );
    other.close().await
}

#[tokio::test]
async fn omp_auto_survives_control_refresh_restart_and_pin_to_the_same_effort() {
    let (_root, session, mut events) = open_fixture(false).await;
    session.set_thinking_option(Some("auto")).await.unwrap();
    let selected = until(&mut events, |e| e["type"] == "thinking_option_changed").await;
    assert_eq!(selected["thinkingOptionId"], "auto");
    oob(&session, "/clear").await.unwrap();
    let usage = until(&mut events, |e| e["type"] == "usage_updated").await;
    assert_eq!(usage["usage"]["contextWindowUsedTokens"], 512);
    assert_eq!(usage["usage"]["inputTokens"], 42000);
    assert_eq!(
        session.describe_persistence().unwrap()["metadata"]["thinkingOptionId"],
        "auto"
    );
    session.set_mode("ask").await.unwrap();
    assert_eq!(
        session.runtime_info().await.unwrap()["thinkingOptionId"],
        "auto"
    );
    session.set_thinking_option(Some("high")).await.unwrap();
    let selected = until(&mut events, |e| e["type"] == "thinking_option_changed").await;
    assert_eq!(selected["thinkingOptionId"], "high");
    assert_eq!(
        session.describe_persistence().unwrap()["metadata"]["thinkingOptionId"],
        "high"
    );
    session.close().await.unwrap();
}

#[tokio::test]
async fn omp_native_controls_fork_runs_in_separate_session_and_blocks_identity_changes() {
    let (root, session, mut events) = open_fixture(false).await;
    for command in [
        "/fresh",
        "/session delete",
        "/session:delete",
        "/resume old",
        "/kiro-login",
        "/move ../another",
        "/CD:../another",
        "/wt new-branch",
        "/worktree:branch",
    ] {
        assert!(oob(&session, command).await.is_err(), "{command}");
        let blocks = json!([{"type":"text","text":command}]);
        assert!(
            session.start_turn(blocks, json!({})).await.is_err(),
            "{command}"
        );
    }
    let commands = session.list_commands().await.unwrap();
    assert!(commands.iter().any(|c| c["name"] == "add-dir"));
    for name in ["move", "cd", "wt", "worktree"] {
        assert!(!commands.iter().any(|c| c["name"] == name), "{name}");
    }
    assert!(oob(&session, "/fork missing").await.is_err());
    assert!(!root.path().join("whole.jsonl").exists());
    oob(&session, "/fork user-entry").await.unwrap();
    let fork = until(&mut events, |e| e["type"] == "omp_fork_ready").await;
    let file = root.path().join("fork.jsonl");
    assert_eq!(fork["sessionFile"], json!(file));
    let journal = tokio::fs::read_to_string(&file).await.unwrap();
    let mut rows = journal
        .lines()
        .map(|s| serde_json::from_str::<Value>(s).unwrap());
    assert_eq!(rows.next().unwrap()["title"], "Child");
    assert_eq!(
        rows.next().unwrap()["parentSession"],
        json!(root.path().join("source.jsonl"))
    );
    assert_eq!(rows.next().unwrap()["id"], "user-entry");
    assert!(!root.path().join("whole.jsonl").exists());
    assert_eq!(
        tokio::fs::read_to_string(root.path().join("fork/1.log"))
            .await
            .unwrap(),
        "whole spill"
    );

    oob(&session, "/fork").await.unwrap();
    let whole = until(&mut events, |e| e["type"] == "omp_fork_ready").await;
    assert_eq!(whole["sessionFile"], json!(root.path().join("whole.jsonl")));
    assert_eq!(
        tokio::fs::read_to_string(root.path().join("whole/1.log"))
            .await
            .unwrap(),
        "whole spill"
    );
    // A repeated output filename must not replace a previous fork.
    assert!(oob(&session, "/fork").await.is_err());
    assert!(std::fs::read_dir(root.path()).unwrap().all(|entry| {
        !entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with(".passession-fork-")
    }));
    assert_eq!(
        tokio::fs::read_to_string(root.path().join("source.jsonl"))
            .await
            .unwrap(),
        "source transcript"
    );
    assert_eq!(session.native_id().as_deref(), Some("source"));
    session.close().await.unwrap();
}

#[tokio::test]
async fn omp_native_controls_kiro_commands_refresh_models_and_keep_native_todo_editing() {
    let (_root, session, mut events) = open_fixture(false).await;
    session
        .start_turn(json!("/kiro-models"), json!({}))
        .await
        .unwrap();
    let mut added = None;
    let mut completed = false;
    while added.is_none() || !completed {
        let event = until(&mut events, |e| {
            e["type"] == "omp_catalog_changed" || e["type"] == "turn_completed"
        })
        .await;
        if event["type"] == "turn_completed" {
            completed = true;
        } else {
            added = Some(event);
        }
    }
    assert_eq!(added.unwrap()["models"][1]["id"], "kiro-work-team/two");
    session
        .start_turn(json!("/kiro-profile next"), json!({}))
        .await
        .unwrap();
    let removed = until(&mut events, |e| e["type"] == "omp_catalog_changed").await;
    assert_eq!(removed["models"].as_array().unwrap().len(), 1);
    session
        .start_turn(json!("/todo append check fixture"), json!({}))
        .await
        .unwrap();
    until(&mut events, |e| {
        e["item"]["text"] == "Appended check fixture"
    })
    .await;
    until(&mut events, |e| e["type"] == "turn_completed").await;
    assert_eq!(
        session.inner.refresh().await.unwrap()["todoPhases"][0]["tasks"][0]["content"],
        "check fixture"
    );
    oob(&session, "/todo edit").await.unwrap();
    let list = until(&mut events, |e| {
        e["item"]["message"]
            .as_str()
            .is_some_and(|s| s.starts_with("OMP todos"))
    })
    .await;
    assert!(
        list["item"]["message"]
            .as_str()
            .unwrap()
            .contains("1.1 [pending] Default: check fixture")
    );
    assert!(
        oob(&session, "/todo edit 2.1 missing")
            .await
            .unwrap_err()
            .to_string()
            .contains("does not exist")
    );
    for (rename, expected) in [
        (
            json!("/todo edit 1.1 verify redacted login"),
            "verify redacted login",
        ),
        (
            json!([{"type":"text","text":"/todo edit 1.1 verify logout"}]),
            "verify logout",
        ),
    ] {
        assert!(session.out_of_band_requires_order(&rename));
        session
            .clone()
            .prepare_out_of_band(&rename)
            .unwrap()
            .await
            .unwrap();
        let edit = until(&mut events, |e| e["item"]["type"] == "todo").await;
        assert_eq!(edit["item"]["items"][0]["text"], expected);
        assert_eq!(edit["item"]["items"][0]["status"], "pending");
    }
    session.close().await.unwrap();
}

#[tokio::test]
async fn omp_model_switch_syncs_new_pin_in_trusted_extension_session() {
    let (root, session, mut events) = open_fixture_with_args(
        false,
        &[
            MODEL_SWITCH_FIXTURE,
            "--trusted-extension",
            "fake-kiro-entry",
        ],
    )
    .await;
    assert!(session.inner.account_command().is_none());
    let catalog_command = session.inner.catalog_command.as_deref().unwrap();
    assert!(
        session
            .list_commands()
            .await
            .unwrap()
            .iter()
            .all(|command| command["name"] != catalog_command)
    );
    assert!(identity_block(catalog_command, "").is_some());

    session
        .set_model(Some("kiro-existing-team/one"))
        .await
        .unwrap();
    until(&mut events, |e| e["model"] == "kiro-existing-team/one").await;
    tokio::fs::write(root.path().join("named-account-cache"), "")
        .await
        .unwrap();
    session.set_model(Some("kiro-work-team/one")).await.unwrap();
    let switched = until(&mut events, |e| e["model"] == "kiro-work-team/one").await;
    assert_eq!(switched["runtimeInfo"]["sessionId"], "source");
    for (model, error) in [
        (
            "kiro-ignored-team/one",
            "OMP did not select the exact requested model kiro-ignored-team/one",
        ),
        (
            "kiro-absent-team/one",
            "Model not found: kiro-absent-team/one",
        ),
        (
            "kiro-denied-team/one",
            "No API key for kiro-denied-team/one",
        ),
    ] {
        assert_eq!(
            session
                .set_model(Some(model))
                .await
                .unwrap_err()
                .to_string(),
            error,
        );
    }
    assert_eq!(session.native_id().as_deref(), Some("source"));
    assert_eq!(
        session.runtime_info().await.unwrap()["model"],
        "kiro-work-team/one"
    );
    session.close().await.unwrap();
}

#[tokio::test]
async fn omp_local_handoff_uses_the_rpc_without_disturbing_the_foreground() -> Result<()> {
    let (root, session, mut events) = open_fixture_with_args(true, &[LOCAL_HANDOFF_FIXTURE]).await;
    let command = "/handoff --local";
    assert!(session.is_side_question_command(&json!(command)));
    assert!(session.out_of_band_requires_order(&json!(command)));
    oob(&session, command).await?;
    until(&mut events, |e| {
        e["item"]["message"] == "No recorded task to hand off."
    })
    .await;
    let main = session
        .start_turn(json!("queue fixture"), json!({}))
        .await?;
    until(&mut events, |e| e["item"]["text"] == "queue fixture").await;
    for invalid in [
        "/handoff --local now",
        "/handoff --local=true",
        "/handoff notes --LOCAL",
        "/steer /handoff --local",
        "/follow-up /handoff --local",
    ] {
        assert!(oob(&session, invalid).await.is_err(), "{invalid}");
    }
    oob(&session, command).await?;
    let saved = until(&mut events, |e| {
        assert!(!terminal_event(e));
        assert_ne!(e["item"]["type"], "compaction");
        e["item"]["message"] == "Local handoff: /workspace/local brief.log"
    })
    .await;
    assert_eq!(saved["item"]["metadata"]["outOfBand"], true);
    std::fs::write(root.path().join("malformed-handoff"), "")?;
    let error = oob(&session, command).await.unwrap_err();
    assert!(error.to_string().contains("valid local handoff path"));
    assert_eq!(
        session.inner.state.lock().unwrap().active.as_deref(),
        main["turnId"].as_str()
    );
    session.close().await
}

#[tokio::test]
async fn omp_local_handoff_rechecks_support_after_a_runtime_replacement() -> Result<()> {
    let (_root, session, _events) = open_fixture_with_args(true, &[LOCAL_HANDOFF_FIXTURE]).await;
    let gate = session.inner.lock_operation().await?;
    let mut save = std::pin::pin!(oob(&session, "/handoff --local"));
    assert!(futures_util::poll!(&mut save).is_pending());
    session.inner.restart("ask").await?;
    drop(gate);
    let error = save.await.unwrap_err();
    assert!(error.to_string().contains("does not support"));
    assert!(
        session
            .clone()
            .prepare_out_of_band(&json!("/handoff --local"))
            .is_none()
    );
    session.close().await
}

#[tokio::test]
async fn omp_local_handoff_runs_as_an_omp_prompt_while_other_handoffs_stay_controls() {
    let (_root, session, mut events) = open_fixture(false).await;
    let error = oob(&session, "/handoff --local now").await.unwrap_err();
    assert!(error.to_string().contains("Usage: /handoff"));
    for control in ["/handoff", "/handoff notes"] {
        assert!(
            session
                .clone()
                .prepare_out_of_band(&json!(control))
                .is_some(),
            "{control}"
        );
    }
    assert!(
        session
            .clone()
            .prepare_out_of_band(&json!("/handoff --local"))
            .is_none()
    );
    session
        .start_turn(json!("/handoff --local"), json!({}))
        .await
        .unwrap();
    until(&mut events, |e| {
        e["item"]["text"] == "Local handoff: local/0.log"
    })
    .await;
    until(&mut events, |e| e["type"] == "turn_completed").await;
    assert_eq!(session.native_id().as_deref(), Some("source"));
    let refused = session
        .start_turn(json!("/handoff notes"), json!({}))
        .await
        .unwrap_err();
    assert_eq!(
        refused.to_string(),
        "Use /handoff as a standalone Passession command."
    );
    session.close().await.unwrap();
}

#[tokio::test]
async fn omp_native_controls_switch_is_model_only_not_a_session_switch() {
    let (_root, session, mut events) = open_fixture(false).await;
    assert!(
        session
            .clone()
            .prepare_out_of_band(&json!("/switch anthropic/one"))
            .is_none()
    );
    session
        .start_turn(json!("/switch anthropic/one"), json!({}))
        .await
        .unwrap();
    let switched = until(&mut events, |e| e["type"] == "model_changed").await;
    assert_eq!(switched["model"], "anthropic/one");
    assert_eq!(switched["runtimeInfo"]["sessionId"], "source");
    assert!(session.features().is_empty());
    session.close().await.unwrap();
}

#[tokio::test]
async fn omp_native_controls_handoff_compacts_in_place() {
    let (root, session, mut events) = open_fixture(false).await;
    until(&mut events, |e| e["type"] == "thread_started").await;
    oob(&session, "/handoff in place").await.unwrap();
    let marker = until(&mut events, |e| {
        e["item"]["type"] == "compaction" && e["item"]["status"] == "completed"
    })
    .await;
    assert_eq!(marker["item"]["trigger"], "handoff");
    let usage = until(&mut events, |e| e["type"] == "usage_updated").await;
    assert_eq!(usage["usage"]["contextWindowUsedTokens"], 8192);
    assert_eq!(usage["usage"]["totalCostUsd"], 0.25);
    // OMP already showed a failed compacting handoff with its reason: no second error.
    oob(&session, "/handoff invalid").await.unwrap();
    let reason = until(&mut events, |e| e["item"]["level"] == "error").await;
    assert_eq!(
        reason["item"]["message"],
        "Compaction failed: Handoff generation produced an invalid document"
    );
    // A refusal before compacting keeps OMP's reason in the command error.
    let refused = oob(&session, "/handoff busy").await.unwrap_err();
    assert_eq!(
        format!("{refused:#}"),
        "Failed to hand off the OMP conversation: Cannot hand off while a response is in progress"
    );
    // A skipped /compact is not an error.
    oob(&session, "/compact").await.unwrap();
    let skipped = until(&mut events, |e| e["item"]["status"] == "skipped").await;
    assert_eq!(skipped["item"]["trigger"], "manual");
    let note = until(&mut events, |e| e["item"]["type"] == "notification").await;
    assert_eq!(note["item"]["level"], "info");
    assert_eq!(
        note["item"]["message"],
        "Nothing to compact (session too small)"
    );
    tokio::time::sleep(Duration::from_millis(300)).await;
    while let Ok(event) = events.try_recv() {
        let text = event["item"]["text"].as_str().unwrap_or_default();
        assert!(
            !text.contains("Failed to compact"),
            "duplicate error: {event}"
        );
    }
    assert_eq!(session.native_id().as_deref(), Some("source"));
    assert_eq!(
        session.describe_persistence().unwrap()["nativeHandle"],
        json!(root.path().join("source.jsonl"))
    );
    session.close().await.unwrap();
}

#[tokio::test]
async fn omp_native_controls_clear_reports_native_refusal_without_a_marker() {
    let (_root, session, mut events) =
        open_fixture_with_args(false, &[CLEAR_REFUSED_FIXTURE]).await;
    let refused = oob(&session, "/clear").await.unwrap_err();
    assert_eq!(
        format!("{refused:#}"),
        "Failed to clear the OMP context: Session is busy; cannot clear the context"
    );
    while let Ok(event) = events.try_recv() {
        assert_ne!(event["item"]["trigger"], "clear");
    }
    session.close().await.unwrap();
}
