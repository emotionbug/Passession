use crate::{
    providers::{api::NativeToolInputError, manifest},
    state::AppState,
};
use anyhow::{Context, Result, ensure};
use psess_client::{ConnectOptions, DaemonClient, DaemonTarget};
use serde_json::{Value, json};
use std::{collections::BTreeMap, sync::Arc, time::Duration};
use tokio::time::{sleep, timeout};
use tokio_util::sync::CancellationToken;

const DEADLINE: Duration = Duration::from_secs(8);
const MODEL: &str = "mock/five-minute-stream";
const INITIAL_PROMPT: &str = "emit 1 agent stream updates for this new session";
const REMOTE_PROMPT: &str = "emit 2 agent stream updates for this existing session";
const FIXTURE_ENV: &str = "PSESS_MCP_PEER_FIXTURE";
const TOOL_NAMES: [(&str, &str); 5] = [
    ("create_agent", "create_remote_agent"),
    ("send_agent_prompt", "send_remote_agent_prompt"),
    ("get_agent_status", "get_remote_agent_status"),
    ("get_agent_activity", "get_remote_agent_activity"),
    ("list_agents", "list_remote_agents"),
];

#[tokio::test]
async fn registered_peer_mcp_preserves_owner_tools_and_routes_bound_tools() -> Result<()> {
    // The offline development provider is enabled by process configuration. Re-exec
    // this one fixture rather than mutating the environment of concurrent tests.
    let root = tempfile::tempdir()?;
    let mut command = tokio::process::Command::new(std::env::current_exe()?);
    command
        .args([
            "--exact",
            "mcp::peer_tests::peer_fixture",
            "--ignored",
            "--nocapture",
        ])
        .current_dir(root.path())
        .env_clear()
        .env("HOME", root.path())
        .env("USERPROFILE", root.path())
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("PSESS_NODE_ENV", "development")
        .env(FIXTURE_ENV, "1")
        .kill_on_drop(true);
    for key in ["PATH", "SystemRoot"] {
        if let Some(value) = std::env::var_os(key) {
            command.env(key, value);
        }
    }
    let output = timeout(Duration::from_secs(30), command.output())
        .await
        .context("Loopback MCP fixture timed out")??;
    ensure!(
        output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
        "Loopback MCP fixture failed ({}):\n{}\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

async fn start_daemon(name: &str) -> Result<Arc<AppState>> {
    let root = std::env::current_dir()?.join(name);
    tokio::fs::create_dir(&root).await?;
    let app = AppState::new(root.join("daemon"), root, std::env::current_exe()?);
    app.config
        .initialize_with_overrides(&json!({
            "listen":"127.0.0.1:0", "relayEnabled":false,
            "mcpEnabled":true, "mcpInjectIntoAgents":true
        }))
        .await?;
    app.transport.prepare().await?;
    app.projects.initialize().await?;
    app.git.initialize().await?;
    app.files.initialize().await?;
    let mut config = app.config.snapshot();
    for provider in manifest::builtins().iter().chain(manifest::development()) {
        let id = provider["id"].as_str().unwrap();
        config["providerOverrides"][id] = json!({"enabled":id == "mock"});
    }
    for provider in manifest::native_plugin_definitions() {
        config["providerOverrides"][provider["id"].as_str().unwrap()] = json!({"enabled":false});
    }
    app.providers.apply_config(&config, &json!({})).await?;
    app.agents.initialize().await?;
    app.transport.start().await?;
    Ok(app)
}

async fn stop_daemon(app: &AppState) -> Result<()> {
    app.cancel.cancel();
    app.transport.shutdown().await?;
    app.agents.shutdown().await?;
    app.providers.shutdown().await?;
    app.files.shutdown().await?;
    app.git.shutdown().await?;
    app.shutdown().await
}

struct Mcp<'a> {
    http: &'a reqwest::Client,
    url: String,
    authorization: Option<String>,
}

impl<'a> Mcp<'a> {
    fn owner(http: &'a reqwest::Client, app: &AppState) -> Self {
        Self {
            http,
            url: format!(
                "{}/mcp/agents",
                app.transport.local_http_endpoint().unwrap()
            ),
            authorization: None,
        }
    }

    async fn request(&self, method: &str, params: Value) -> Result<Value> {
        let mut request = self
            .http
            .post(self.url.as_str())
            .header("accept", "application/json, text/event-stream")
            .json(&json!({"jsonrpc":"2.0","id":1,"method":method,"params":params}));
        if let Some(authorization) = &self.authorization {
            request = request.header("authorization", authorization.as_str());
        }
        let body = request.send().await?.error_for_status()?.text().await?;
        let data = body
            .lines()
            .find_map(|line| line.strip_prefix("data: "))
            .with_context(|| format!("Expected MCP SSE reply for {method}: {body}"))?;
        let message: Value = serde_json::from_str(data)?;
        ensure!(message["id"] == 1, "Unexpected MCP reply: {message}");
        message
            .get("result")
            .cloned()
            .with_context(|| format!("MCP request failed: {message}"))
    }

    async fn call(&self, name: &str, arguments: Value) -> Result<Value> {
        self.request("tools/call", json!({"name":name,"arguments":arguments}))
            .await
    }

    async fn success(&self, name: &str, arguments: Value) -> Result<Value> {
        let result = self.call(name, arguments).await?;
        ensure!(result["isError"] != true, "{name} failed: {result}");
        result
            .get("structuredContent")
            .cloned()
            .context("Missing structured tool result")
    }
}

fn create_args(app: &AppState, title: &str) -> Value {
    json!({"title":title,"provider":MODEL,"initialPrompt":INITIAL_PROMPT,"cwd":app.user_home})
}

async fn wait_idle(app: &AppState, id: &str) -> Result<()> {
    let outcome = timeout(
        DEADLINE,
        app.agents.wait(
            &json!({"kind":"owner"}),
            id,
            json!({}),
            CancellationToken::new(),
        ),
    )
    .await
    .with_context(|| format!("Agent {id} did not finish"))??;
    ensure!(
        outcome["status"] == "idle",
        "Agent {id} did not finish successfully: {outcome}"
    );
    Ok(())
}

fn definition<'a>(catalog: &'a Value, name: &str) -> Option<&'a Value> {
    catalog
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["name"] == name)
}

fn assert_schema(catalog: &Value, bound: bool) {
    let (present, absent) = if bound {
        ("list_connected_daemons", "list_hosts")
    } else {
        ("list_hosts", "list_connected_daemons")
    };
    assert!(definition(catalog, present).is_some(), "missing {present}");
    assert!(definition(catalog, absent).is_none(), "unexpected {absent}");
    for name in ["list_scripts", "start_script", "stop_script"] {
        assert!(definition(catalog, name).is_none(), "unexpected {name}");
    }
    for owner_tool in [
        "list_providers",
        "list_profiles",
        "list_models",
        "inspect_provider",
        "create_schedule",
        "list_schedules",
        "inspect_schedule",
        "update_schedule",
        "delete_schedule",
        "run_schedule_once",
        "pause_schedule",
        "resume_schedule",
        "schedule_logs",
    ] {
        assert_eq!(
            definition(catalog, owner_tool).is_some(),
            !bound,
            "{owner_tool}"
        );
    }
    for bound_tool in ["list_remote_models", "create_heartbeat", "delete_heartbeat"] {
        assert_eq!(
            definition(catalog, bound_tool).is_some(),
            bound,
            "{bound_tool}"
        );
    }
    assert!(
        definition(catalog, "run_remote_command").unwrap()["inputSchema"]["required"]
            .as_array()
            .unwrap()
            .contains(&json!("serverId"))
    );
    for (owner, remote) in TOOL_NAMES {
        let (present, absent) = if bound {
            (remote, owner)
        } else {
            (owner, remote)
        };
        assert!(definition(catalog, absent).is_none(), "unexpected {absent}");
        let tool = definition(catalog, present).unwrap_or_else(|| panic!("missing {present}"));
        let schema = &tool["inputSchema"];
        assert_eq!(
            schema["properties"]["serverId"]["type"], "string",
            "{present}"
        );
        let required = schema["required"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        assert_eq!(required.contains(&json!("serverId")), bound, "{present}");
        if owner == "create_agent" {
            for field in ["cwd", "provider", "title", "initialPrompt"] {
                assert!(
                    required.contains(&json!(field)),
                    "{present} must require {field}"
                );
            }
        }
    }
}

fn tool_error(result: &Value) -> &str {
    assert_eq!(result["isError"], true, "{result}");
    assert!(
        result.get("structuredContent").is_none(),
        "validation unexpectedly reached a routed handler: {result}"
    );
    result["content"][0]["text"].as_str().unwrap()
}

async fn transfer_files(
    origin: &AppState,
    peer: &AppState,
    server: &str,
    bound: &Mcp<'_>,
    owner: &Mcp<'_>,
) -> Result<()> {
    let tool = "run_remote_command";
    let local = &origin.user_home;
    let remote = &peer.user_home;
    let input = "보낼 파일.bin";
    let output = "받은 파일.bin";
    // Cross two credit windows and end on a partial frame, including arbitrary non-UTF-8.
    let size = 2 * psess_protocol::PEER_FILE_WINDOW_BYTES as usize + 513;
    let data: Vec<u8> = (0..=255).cycle().take(size).collect();
    tokio::fs::write(local.join(input), &data).await?;
    let copy = if cfg!(windows) {
        "Copy-Item -LiteralPath 'in file.bin' -Destination 'out file.bin' -ErrorAction Stop"
    } else {
        "cp 'in file.bin' 'out file.bin'"
    };
    let args = json!({"serverId":server,"cwd":remote,
        "uploads":[{"localPath":input,"remotePath":"in file.bin"}],
        "command":copy,
        "downloads":[{"remotePath":"out file.bin","localPath":output}]
    });
    let report = bound.success(tool, args).await?;
    assert_eq!(report["exitCode"], 0, "{report}");
    assert_eq!(report["serverId"], server);
    assert_eq!(report["uploads"][0]["size"], size);
    assert_eq!(report["downloads"][0]["size"], size);
    assert_eq!(report["stdout"], "");
    assert!(tokio::fs::read(remote.join("in file.bin")).await? == data);
    assert!(tokio::fs::read(local.join(output)).await? == data);
    assert!(!local.join("in file.bin").exists() && !remote.join(output).exists());

    // A failed command must not fetch yesterday's output, even with overwrite enabled.
    let stale = json!({"serverId":server,"cwd":remote,"command":"exit 7",
        "downloads":[{"remotePath":"out file.bin","localPath":output,"overwrite":true}]});
    tokio::fs::write(local.join(output), b"keep").await?;
    let failed = bound.success(tool, stale).await?;
    assert_eq!(failed["exitCode"], 7);
    assert_eq!(failed["downloadsSkipped"], true);
    assert_eq!(failed["downloads"], json!([]));
    assert_eq!(tokio::fs::read(local.join(output)).await?, b"keep");

    // Earlier completed files stay visible. Refusing the next destination prevents execution.
    let empty = local.join("빈 파일");
    tokio::fs::write(&empty, b"").await?;
    let existing = remote.join("existing.bin");
    tokio::fs::write(&existing, b"preserved").await?;
    let rejected = bound
        .call(
            tool,
            json!({"serverId":server,"cwd":remote,
        "uploads":[
            {"localPath":"빈 파일","remotePath":"zero $1.bin"},
            {"localPath":"빈 파일","remotePath":"existing.bin"}
        ],"command":"echo unexpected > must-not-run"}),
        )
        .await?;
    assert_eq!(rejected["isError"], true, "{rejected}");
    assert_eq!(
        rejected["structuredContent"]["completed"]["uploads"][0]["size"],
        0
    );
    assert_eq!(
        tokio::fs::metadata(remote.join("zero $1.bin")).await?.len(),
        0
    );
    assert!(!remote.join("must-not-run").exists());
    assert_eq!(tokio::fs::read(&existing).await?, b"preserved");

    let sent = owner
        .success(
            tool,
            json!({"serverId":server,"cwd":remote,
        "uploads":[{"localPath":empty,"remotePath":existing,"overwrite":true}]}),
        )
        .await?;
    assert!(sent.get("exitCode").is_none());
    assert_eq!(sent["uploads"][0]["size"], 0);
    assert_eq!(tokio::fs::metadata(existing).await?.len(), 0);
    let mut fetch = json!({"serverId":server,"cwd":remote,
        "downloads":[{"remotePath":"zero $1.bin","localPath":output}]});
    let refused = bound.call(tool, fetch.clone()).await?;
    assert_eq!(refused["isError"], true);
    assert_eq!(tokio::fs::read(local.join(output)).await?, b"keep");
    fetch["downloads"][0]["overwrite"] = json!(true);
    let received = bound.success(tool, fetch).await?;
    assert!(received.get("exitCode").is_none());
    assert_eq!(received["downloads"][0]["size"], 0);
    assert_eq!(tokio::fs::metadata(local.join(output)).await?.len(), 0);

    // Preserve command output on a failed download; no partial replacement or replay.
    let missing = bound
        .call(
            tool,
            json!({"serverId":server,"cwd":remote,"command":"echo ran",
        "downloads":[{"remotePath":"missing","localPath":input,"overwrite":true}]}),
        )
        .await?;
    assert_eq!(missing["isError"], true);
    let completed = &missing["structuredContent"]["completed"];
    assert_eq!(completed["exitCode"], 0);
    assert_eq!(completed["stdout"].as_str().unwrap().trim(), "ran");
    assert!(tokio::fs::read(local.join(input)).await? == data);

    for (from, to) in [
        ("../destination/existing.bin", "escape"),
        ("빈 파일", "../escape"),
    ] {
        let denied = bound
            .call(
                tool,
                json!({"serverId":server,"cwd":remote,
            "uploads":[{"localPath":from,"remotePath":to}]}),
            )
            .await?;
        assert_eq!(denied["isError"], true, "{denied}");
    }
    for (from, to) in [
        ("../origin/빈 파일", "escape"),
        ("existing.bin", "../escape"),
    ] {
        let denied = bound
            .call(
                tool,
                json!({"serverId":server,"cwd":remote,
            "downloads":[{"localPath":to,"remotePath":from}]}),
            )
            .await?;
        assert_eq!(denied["isError"], true, "{denied}");
    }
    for dir in [local.as_path(), remote.as_path(), local.parent().unwrap()] {
        assert!(!dir.join("escape").exists());
    }
    for invalid in [
        json!({}),
        json!({"uploads":[]}),
        json!({"downloads":[{"remotePath":"file"}]}),
        json!({"uploads":[{"localPath":"a","remotePath":"b","overwrite":"true"}]}),
        json!({"command":"   ","uploads":[{"localPath":"빈 파일","remotePath":"not-sent"}]}),
    ] {
        let mut request = json!({"serverId":server,"cwd":remote});
        if let Value::Object(fields) = invalid {
            request.as_object_mut().unwrap().extend(fields);
        }
        tool_error(&bound.call(tool, request).await?);
    }
    assert!(!remote.join("not-sent").exists());
    Ok(())
}

#[tokio::test]
#[ignore = "run by registered_peer_mcp_preserves_owner_tools_and_routes_bound_tools"]
async fn peer_fixture() -> Result<()> {
    ensure!(
        std::env::var(FIXTURE_ENV).as_deref() == Ok("1"),
        "Run the peer fixture through its parent test"
    );
    let origin = start_daemon("origin").await?;
    let peer = start_daemon("destination").await?;
    let http = reqwest::Client::builder()
        .no_proxy()
        .timeout(DEADLINE)
        .build()?;
    let owner = Mcp::owner(&http, &origin);
    let peer_owner = Mcp::owner(&http, &peer);
    let origin_identity = origin.transport.identity();
    let peer_identity = peer.transport.identity();
    let local_id = origin_identity["serverId"].as_str().unwrap();
    let remote_id = peer_identity["serverId"].as_str().unwrap();
    assert_ne!(local_id, remote_id);

    // Seed real local sessions through the unchanged owner MCP endpoint.
    let created = owner
        .success("create_agent", create_args(&origin, "Local parent"))
        .await?;
    let parent_id = created["agentId"].as_str().unwrap();
    assert_eq!(created["serverId"], local_id);
    let existing = peer_owner
        .success("create_agent", create_args(&peer, "Existing peer session"))
        .await?;
    let existing_id = existing["agentId"].as_str().unwrap();
    wait_idle(&origin, parent_id).await?;
    wait_idle(&peer, existing_id).await?;

    let launch = origin
        .mcp
        .launch_context(parent_id, &json!({"provider":"mock"}), BTreeMap::new())
        .await?;
    let bound = Mcp {
        http: &http,
        url: launch.mcp_servers["psess"]["url"].as_str().unwrap().into(),
        authorization: Some(
            launch.mcp_servers["psess"]["headers"]["Authorization"]
                .as_str()
                .unwrap()
                .into(),
        ),
    };
    let native = launch
        .tool_executor
        .as_ref()
        .context("Missing bound native executor")?;
    assert_schema(
        &owner.request("tools/list", json!({})).await?["tools"],
        false,
    );
    let advertised = bound.request("tools/list", json!({})).await?;
    assert_schema(&advertised["tools"], true);
    assert_eq!(launch.tool_catalog, advertised["tools"]);
    assert_schema(&launch.tool_manifest, true);
    assert!(tool_error(&bound.call("list_hosts", json!({})).await?).contains("not found"));
    for surface in [&bound, &owner] {
        for name in ["list_scripts", "start_script", "stop_script"] {
            assert!(
                tool_error(
                    &surface
                        .call(name, json!({"agentId":parent_id,"scriptName":"dev"}))
                        .await?
                )
                .contains("not found")
            );
        }
    }
    assert!(
        tool_error(
            &bound
                .call("create_heartbeat", json!({"serverId":local_id}))
                .await?
        )
        .contains("serverId")
    );
    for name in [
        "create_schedule",
        "list_models",
        "terminal.peer.review.request",
        "terminal.peer.perform.request",
    ] {
        assert!(tool_error(&bound.call(name, json!({})).await?).contains("not found"));
    }
    assert!(
        tool_error(
            &bound
                .call("run_remote_command", json!({"cwd":"/","command":"pwd"}))
                .await?
        )
        .contains("serverId")
    );

    let local_history = origin
        .agents
        .observe_timeline(parent_id, &json!({}))
        .await?;
    let arguments = [
        create_args(&origin, "Must not launch locally"),
        json!({"agentId":parent_id,"prompt":"must not be delivered"}),
        json!({"agentId":parent_id}),
        json!({"agentId":parent_id}),
        json!({}),
    ];
    for ((legacy, remote), mut args) in TOOL_NAMES.into_iter().zip(arguments) {
        assert!(tool_error(&bound.call(legacy, args.clone()).await?).contains("not found"));
        assert!(tool_error(&bound.call(remote, args.clone()).await?).contains("serverId"));
        args["serverId"] = json!(local_id);
        tool_error(&bound.call(remote, args).await?);
    }
    let native_self = native
        .execute(
            "list_remote_agents",
            json!({"serverId":local_id}),
            CancellationToken::new(),
        )
        .await
        .unwrap_err();
    assert_eq!(
        native_self
            .downcast_ref::<NativeToolInputError>()
            .unwrap()
            .status,
        400
    );
    assert_eq!(
        origin
            .agents
            .observe_timeline(parent_id, &json!({}))
            .await?,
        local_history
    );
    for args in [json!({}), json!({"serverId":local_id})] {
        let local = owner.success("list_agents", args).await?;
        assert_eq!(local["serverId"], local_id);
        assert_eq!(local["agents"].as_array().unwrap().len(), 1);
        assert_eq!(local["agents"][0]["id"], parent_id);
    }

    let mut options = ConnectOptions::new(DaemonTarget::Endpoint {
        host: origin.transport.listen_string().unwrap(),
    });
    options.home = Some(origin.home.clone());
    options.timeout = DEADLINE;
    let registration = DaemonClient::connect(options, CancellationToken::new()).await?;
    let enrolled = registration
        .request(
            json!({"type":"hosts.add.request","input":{
                "connection":peer.transport.listen_string().unwrap(),"label":"Fixture destination"
            }}),
            "hosts.add.response",
            DEADLINE,
        )
        .await?;
    registration.close().await;
    let directory = timeout(DEADLINE, async {
        loop {
            let directory = bound.success("list_connected_daemons", json!({})).await?;
            if directory["hosts"][0]["status"] == "online" {
                return Ok::<_, anyhow::Error>(directory);
            }
            ensure!(
                directory["hosts"][0]["status"] != "error",
                "Peer enrollment failed: {directory}"
            );
            sleep(Duration::from_millis(30)).await;
        }
    })
    .await
    .context("Registered destination did not become online")??;
    assert_eq!(directory["self"]["serverId"], local_id);
    assert_eq!(directory["self"]["os"], std::env::consts::OS);
    let destination = &directory["hosts"][0];
    assert_eq!(
        destination["registrationId"],
        enrolled["host"]["registrationId"]
    );
    assert_eq!(destination["label"], "Fixture destination");
    assert_eq!(destination["os"], std::env::consts::OS);
    let server_id = destination["serverId"].as_str().unwrap();
    assert_eq!(server_id, remote_id);
    assert_eq!(owner.success("list_hosts", json!({})).await?, directory);

    let model_page = timeout(DEADLINE, async {
        loop {
            let page = bound
                .success(
                    "list_remote_models",
                    json!({"serverId":server_id,"provider":"mock","query":"five-minute-stream"}),
                )
                .await?;
            if page["loading"] != true {
                return Ok::<_, anyhow::Error>(page);
            }
            sleep(Duration::from_millis(30)).await;
        }
    })
    .await??;
    assert_eq!(model_page["serverId"], server_id);
    assert!(
        model_page["models"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["providerModel"] == MODEL),
        "{model_page}"
    );

    // A direct unauthenticated connection cannot use the legacy review RPC.
    let mut opts = ConnectOptions::new(DaemonTarget::Endpoint {
        host: peer.transport.listen_string().unwrap(),
    });
    opts.client_id = Some("terminal-fixture".into());
    opts.home = Some(peer.home.clone());
    let anonymous = DaemonClient::connect(opts.clone(), CancellationToken::new()).await?;
    let denied = anonymous
        .request(
            json!({"type":"terminal.peer.review.request"}),
            "terminal.peer.review.response",
            DEADLINE,
        )
        .await;
    assert!(denied.is_err() || denied.unwrap()["error"].is_string());
    anonymous.close().await;
    let cwd = json!(peer.user_home);
    let cmd = if cfg!(windows) {
        "[Console]::WriteLine((Get-Location).Path)\n[Console]::Error.Write('peer fixture')\nexit 7"
    } else {
        "pwd\nprintf 'peer fixture' >&2\nexit 7"
    };
    let ran = bound
        .success(
            "run_remote_command",
            json!({"serverId":server_id,"cwd":cwd,"command":cmd,"timeoutSeconds":5}),
        )
        .await?;
    assert_eq!(ran["serverId"], server_id);
    assert_eq!(ran["exitCode"], 7, "{ran}");
    assert_eq!(ran["stderr"], "peer fixture");
    assert_eq!(
        ran["stdout"].as_str().unwrap().trim(),
        cwd.as_str().unwrap()
    );
    assert_eq!(ran["timedOut"], false);
    transfer_files(&origin, &peer, server_id, &bound, &owner).await?;
    let created = bound
        .success(
            "create_terminal",
            json!({"serverId":server_id,"cwd":cwd,"name":"peer fixture"}),
        )
        .await?;
    let term = created["id"]
        .as_str()
        .with_context(|| format!("No peer terminal: {created}"))?;
    assert!(origin.terminals.get(term).await.is_err());
    let directory = bound
        .success("list_terminals", json!({"serverId":server_id,"cwd":cwd}))
        .await?;
    assert!(
        directory["terminals"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["id"] == term)
    );
    let sent = bound
        .success(
            "send_terminal_keys",
            json!({"serverId":server_id,"terminalId":term,"keys":"peer-input","literal":true}),
        )
        .await?;
    assert_eq!(sent["success"], true, "{sent}");
    timeout(DEADLINE, async {
        loop {
            let output = bound.success("capture_terminal", json!({"serverId":server_id,"terminalId":term,"query":"peer-input","scrollback":true})).await?;
            if output["totalMatches"].as_u64().unwrap_or(0) > 0 { return Ok::<_, anyhow::Error>(()); }
            sleep(Duration::from_millis(20)).await;
        }
    }).await.context("Input never appeared in peer terminal")??;
    let killed = bound
        .success(
            "kill_terminal",
            json!({"serverId":server_id,"terminalId":term}),
        )
        .await?;
    assert_eq!(killed["success"], true, "{killed}");
    assert_eq!(
        bound
            .call(
                "capture_terminal",
                json!({"serverId":server_id,"terminalId":term})
            )
            .await?["isError"],
        true
    );
    opts.local_credential = Some(
        tokio::fs::read_to_string(peer.home.join("local-credential"))
            .await?
            .trim()
            .to_owned(),
    );
    let operator = DaemonClient::connect(opts, CancellationToken::new()).await?;
    let listing = operator
        .request(
            json!({"type":"terminal.peer.review.request"}),
            "terminal.peer.review.response",
            DEADLINE,
        )
        .await?;
    assert_eq!(listing["result"], json!({"pending":[]}));
    assert!(listing["error"].is_null());
    let decision = operator
        .request(
            json!({"type":"terminal.peer.review.request",
        "id":uuid::Uuid::new_v4(),"decision":"approve"}),
            "terminal.peer.review.response",
            DEADLINE,
        )
        .await;
    assert_eq!(
        decision.unwrap_err().to_string(),
        "Remote terminal requests no longer wait for review"
    );
    operator.close().await;

    let existing_target = json!({"serverId":server_id,"agentId":existing_id});
    for name in ["get_agent_status", "get_remote_agent_status"] {
        let surface = if name == "get_agent_status" {
            &owner
        } else {
            &bound
        };
        let status = surface.success(name, existing_target.clone()).await?;
        assert_eq!(status["serverId"], server_id);
        assert_eq!(status["agentId"], existing_id);
        assert_eq!(status["title"], "Existing peer session");
    }
    let receipt = native
        .execute(
            "send_remote_agent_prompt",
            json!({"serverId":server_id,"agentId":existing_id,"prompt":REMOTE_PROMPT,"notifyOnFinish":false}),
            CancellationToken::new(),
        )
        .await?;
    assert_ne!(receipt["isError"], true, "{receipt}");
    assert_eq!(receipt["structuredContent"]["serverId"], server_id);
    assert_eq!(receipt["structuredContent"]["deliveryStatus"], "queued");
    assert_eq!(receipt["structuredContent"]["success"], true);
    wait_idle(&peer, existing_id).await?;
    let activity = bound
        .success("get_remote_agent_activity", existing_target)
        .await?;
    assert_eq!(activity["serverId"], server_id);
    assert_eq!(activity["agentId"], existing_id);
    let entry = activity["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["name"] == "agent_message")
        .context("Missing delivered message")?;
    let detail = bound
        .success(
            "get_remote_agent_activity",
            json!({"serverId":server_id,"agentId":existing_id,"detail":{
                "epoch":activity["coverage"]["epoch"],"seqStart":entry["seqStart"],"seqEnd":entry["seqEnd"]
            }}),
        )
        .await?;
    let item: Value = serde_json::from_str(detail["chunk"].as_str().unwrap())?;
    assert_eq!(item["agentMessage"]["text"], REMOTE_PROMPT);
    assert_eq!(
        item["agentMessage"]["sender"],
        json!({"id":parent_id,"serverId":local_id})
    );

    let mut args = create_args(&peer, "Remote child");
    args["serverId"] = json!(server_id);
    args["labels"] = json!({
        "fixture":"kept","paseo.parent-agent-id":"wrong-agent","paseo.parent-server-id":"wrong-host"
    });
    let mut missing_cwd = args.clone();
    missing_cwd.as_object_mut().unwrap().remove("cwd");
    assert!(tool_error(&bound.call("create_remote_agent", missing_cwd).await?).contains("cwd"));
    let mut missing_model = args.clone();
    missing_model["provider"] = json!("mock");
    assert_eq!(
        bound.call("create_remote_agent", missing_model).await?["isError"],
        true
    );
    let child = bound.success("create_remote_agent", args).await?;
    let child_id = child["agentId"].as_str().unwrap();
    assert_ne!(child_id, existing_id);
    assert_eq!(child["serverId"], server_id);
    assert_eq!(child["cwd"], json!(peer.user_home));
    assert_eq!(child["type"], "mock");
    assert!(origin.agents.agent_snapshot(child_id).await?.is_none());
    wait_idle(&peer, child_id).await?;
    let observed = peer
        .agents
        .agent_snapshot(child_id)
        .await?
        .context("No child on destination")?;
    assert_eq!(observed["config"]["model"], "five-minute-stream");
    let listing = bound
        .success("list_remote_agents", json!({"serverId":server_id}))
        .await?;
    assert_eq!(listing["serverId"], server_id);
    let agents = listing["agents"].as_array().unwrap();
    assert_eq!(agents.len(), 2, "{listing}");
    assert!(agents.iter().any(|agent| agent["id"] == existing_id));
    let row = agents
        .iter()
        .find(|agent| agent["id"] == child_id)
        .context("Missing new remote child")?;
    assert_eq!(row["title"], "Remote child");
    assert_eq!(
        row["labels"],
        json!({"fixture":"kept","paseo.parent-agent-id":parent_id,"paseo.parent-server-id":local_id})
    );
    let activity = bound
        .success(
            "get_remote_agent_activity",
            json!({"serverId":server_id,"agentId":child_id}),
        )
        .await?;
    assert!(
        activity["entries"]
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| entry["type"] == "user_message" && entry["text"] == INITIAL_PROMPT),
        "{activity}"
    );

    // Default finish reporting reaches the parent with the child's qualified address.
    timeout(DEADLINE, async {
        loop {
            let page = origin
                .agents
                .observe_timeline(parent_id, &json!({}))
                .await?;
            if page["rows"].as_array().unwrap().iter().any(|row| {
                let message = &row["item"]["agentMessage"];
                message["event"] == "finished"
                    && message["sender"]["id"] == child_id
                    && message["sender"]["serverId"] == server_id
            }) {
                return Ok::<_, anyhow::Error>(());
            }
            sleep(Duration::from_millis(30)).await;
        }
    })
    .await
    .context("Origin parent did not receive the qualified child finish notification")??;

    // Notification policy is independent of ownership. A delegated launch
    // without a watch still belongs to Stop; a later operator turn does not.
    let mut args = create_args(&peer, "Pending remote child");
    args["serverId"] = json!(server_id);
    args["notifyOnFinish"] = json!(false);
    args["initialPrompt"] = json!("withhold synthetic user message until interrupted");
    let pending = bound.success("create_remote_agent", args).await?;
    let pending_id = pending["agentId"].as_str().unwrap();
    let owner = json!({"kind":"owner"});
    let replacement = peer
        .agents
        .send(
            &owner,
            child_id,
            json!({
                "prompt":"withhold synthetic user message until interrupted"
            }),
        )
        .await?;
    origin
        .agents
        .control(&owner, parent_id, "cancel", json!({}))
        .await?;
    assert_eq!(
        peer.agents.agent_snapshot(pending_id).await?.unwrap()["lastTurnOutcome"],
        "turn_canceled"
    );
    assert_eq!(
        peer.agents.agent_snapshot(child_id).await?.unwrap()["activeTurnId"],
        replacement["turnId"]
    );

    stop_daemon(&origin).await?;
    stop_daemon(&peer).await
}
