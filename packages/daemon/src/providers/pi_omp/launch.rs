mod profile;

use super::transport::Transport;
use crate::agent::{
    profiles::{PROFILE_CONTEXT, Policy},
    teams,
};
use crate::providers::{
    api::{LaunchContext, ProviderSpec},
    registry::catalog::memo::{self, Loaded, Memo},
};
use anyhow::{Context, Result, anyhow, bail, ensure};
use psess_client::process::{self, CommandSpec};
use psess_protocol::agent_team::Role;
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

/// Commands from a draft probe, never a live session's private bridge.
pub type CommandProbes = Memo<Arc<[Value]>>;

pub(super) const CATALOG_COMMAND_ENV: &str = "PSESS_OMP_CATALOG_COMMAND";
const INITIAL_CONTROLS_ENV: &str = "PSESS_OMP_INITIAL_CONTROLS";

pub struct Assets {
    pub directory: tempfile::TempDir,
    pub mcp: bool,
    pub account_command: Option<String>,
}
pub fn external_env(spec: &ProviderSpec, context: &LaunchContext) -> BTreeMap<String, String> {
    provider_env(spec, Some(&context.env))
}

fn provider_env(
    spec: &ProviderSpec,
    context_env: Option<&BTreeMap<String, String>>,
) -> BTreeMap<String, String> {
    let mut env = std::env::vars().collect::<BTreeMap<_, _>>();
    env.extend(spec.env.clone());
    if let Some(context_env) = context_env {
        env.extend(context_env.clone());
    }
    for key in [
        "PSESS_NODE_ENV",
        "PSESS_DESKTOP_MANAGED",
        "PSESS_SUPERVISED",
        "ELECTRON_RUN_AS_NODE",
        "ELECTRON_NO_ATTACH_CONSOLE",
        "ESBUILD_BINARY_PATH",
        CATALOG_COMMAND_ENV,
        INITIAL_CONTROLS_ENV,
        crate::agent::teams::PROJECT_CONTEXT,
        PROFILE_CONTEXT,
    ] {
        env.remove(key);
    }
    env
}

pub(super) fn command_prefix(spec: &ProviderSpec, env: &BTreeMap<String, String>) -> Vec<String> {
    if !spec.command.is_empty() {
        return spec.command.clone();
    }
    vec![default_program(&spec.family, env).to_owned()]
}

pub(crate) fn default_program<'a>(family: &'a str, env: &'a BTreeMap<String, String>) -> &'a str {
    match family {
        "omp" => env.get(super::OMP_COMMAND_ENV),
        "pi" => env
            .get("PI_COMMAND")
            .or_else(|| env.get("PI_ACP_PI_COMMAND")),
        _ => None,
    }
    .map_or(family, String::as_str)
}

pub(super) fn program<'a>(spec: &'a ProviderSpec, env: &'a BTreeMap<String, String>) -> &'a str {
    spec.command
        .first()
        .map_or_else(|| default_program(&spec.family, env), String::as_str)
}

pub(in crate::providers) fn omp_update_command(spec: &ProviderSpec) -> CommandSpec {
    let env = provider_env(spec, None);
    CommandSpec {
        program: program(spec, &env).to_owned(),
        args: Vec::new(),
        cwd: None,
        env,
        clear_env: true,
    }
}

/// Whether the session may load Passession's account and background job controls.
/// `--no-tools` rules it out since OMP 19.2: that flag loads no extension and refuses to start
/// together with `--extension`.
pub(crate) fn allows_omp_account_bridge(spec: &ProviderSpec) -> bool {
    !spec.command.iter().skip(1).any(|arg| {
        let flag = arg.split_once('=').map_or(arg.as_str(), |(flag, _)| flag);
        matches!(
            flag,
            "--trusted-extension" | "--no-extensions" | "--no-ui" | "--no-tools" | "--"
        )
    })
}

/// OMP treats `--session-id` as a one-shot selector. It can open a session on
/// startup, but cannot be combined with `--session` when reopening by file.
pub(super) fn strip_omp_session_id(args: &mut Vec<String>) {
    let mut literal = false;
    let mut take_value = false;
    args.retain(|arg| {
        if literal || arg == "--" {
            literal = true;
            return true;
        }
        if std::mem::take(&mut take_value) && !arg.starts_with('-') {
            return false;
        }
        if arg == "--session-id" {
            take_value = true;
            return false;
        }
        !arg.starts_with("--session-id=")
    });
}

#[derive(Clone, Copy)]
pub(super) enum Source<'a> {
    Resume(&'a str, Option<&'a str>),
    /// A verified empty conversation that OMP has not written to disk yet.
    Empty(&'a str),
    Fork(&'a str, &'a Path),
}

pub(super) fn fresh_model<'a>(config: &'a Value, policy: Option<&'a Policy>) -> Option<&'a str> {
    config["model"]
        .as_str()
        .filter(|model| !model.is_empty())
        .or_else(|| {
            policy
                .filter(|p| p.worker.is_none())
                .map(|p| p.profile.model.as_str())
                .filter(|model| !model.is_empty())
        })
}

fn task_enabled(argv: &[String]) -> bool {
    argv.iter()
        .enumerate()
        .rev()
        .find_map(|(i, arg)| {
            if arg == "--tools" {
                argv.get(i + 1).map(String::as_str)
            } else {
                arg.strip_prefix("--tools=")
            }
        })
        .is_none_or(|names| {
            names
                .split(',')
                .any(|s| s.trim().eq_ignore_ascii_case("task"))
        })
}

pub(super) fn omp_mode(config: &Value) -> &str {
    config["modeId"].as_str().unwrap_or_else(|| {
        psess_protocol::providers::omp_definition()
            .default_mode_id
            .as_deref()
            .expect("embedded OMP default mode")
    })
}

pub(super) fn omp_approval(mode: &str) -> Option<&'static str> {
    match mode {
        "full" => Some("yolo"),
        "write" => Some("write"),
        "ask" => Some("always-ask"),
        _ => None,
    }
}

pub(super) fn command(
    spec: &ProviderSpec,
    config: &Value,
    context: &LaunchContext,
    session: Option<Source<'_>>,
    assets: Option<&Assets>,
) -> Result<CommandSpec> {
    validate_options(
        &spec.family,
        config.get("providerOptions").unwrap_or(&spec.options),
    )?;
    let mut env = external_env(spec, context);
    let omp = spec.family == "omp";
    let policy = if omp && !matches!(session, Some(Source::Fork(..))) {
        Policy::for_launch(context, spec, session.is_none())?
    } else {
        None
    };
    let mut argv = command_prefix(spec, &env);
    let program = argv.remove(0);
    if matches!(session, Some(Source::Empty(_)))
        && (!omp
            || config["internal"] == true
            || config["persistSession"] == false
            || argv.iter().any(|arg| {
                matches!(
                    arg.split('=').next().unwrap(),
                    "--continue"
                        | "-c"
                        | "--restore"
                        | "--resume"
                        | "-r"
                        | "--session"
                        | "--fork"
                        | "--no-session"
                        | "--from-claude"
                        | "--from-codex"
                        | "--from-agy"
                        | "--"
                )
            }))
    {
        bail!("Cannot reopen an empty OMP conversation with conflicting session options");
    }
    if omp && (session.is_some() || config["internal"] == true || config["persistSession"] == false)
    {
        strip_omp_session_id(&mut argv);
    }
    if matches!(session, Some(Source::Resume(_, Some(_))))
        && argv.iter().any(|arg| {
            matches!(
                arg.split_once('=').map_or(arg.as_str(), |(flag, _)| flag),
                "--fork" | "--no-session"
            )
        })
    {
        bail!("The OMP command must open the original session for model recovery");
    }
    if !argv
        .iter()
        .any(|arg| arg == "--mode" || arg.starts_with("--mode="))
    {
        argv.extend(["--mode".into(), if omp { "rpc-ui" } else { "rpc" }.into()]);
    }
    let options = config.get("providerOptions").unwrap_or(&spec.options);
    if omp {
        let mode = omp_mode(config);
        let approval =
            omp_approval(mode).ok_or_else(|| anyhow!("Unsupported OMP mode '{mode}'"))?;
        argv.extend(["--approval-mode".into(), approval.into()]);
        for (key, flag) in [
            ("smolModel", "--smol"),
            ("slowModel", "--slow"),
            ("planModel", "--plan"),
        ] {
            if let Some(value) = options[key].as_str().filter(|v| !v.is_empty()) {
                argv.extend([flag.into(), value.into()]);
            }
        }
    }
    // A saved config model is not consent to override the native session's model.
    // Only a model explicitly selected for this resume may bypass OMP's restore.
    let model = match session {
        Some(Source::Resume(_, model)) => model,
        Some(Source::Fork(..)) => None,
        Some(Source::Empty(_)) => fresh_model(config, None),
        None => fresh_model(config, policy.as_ref()),
    };
    if let Some(model) = model {
        argv.extend(["--model".into(), model.into()]);
    }
    // An explicit --thinking outranks a journal selection *and* the bound
    // model preset. A cached value is only a launch choice for an empty session.
    if !(omp && matches!(session, Some(Source::Resume(..) | Source::Fork(..))))
        && let Some(level) = config["thinkingOptionId"]
            .as_str()
            .filter(|s| !s.is_empty())
            .or_else(|| {
                policy
                    .as_ref()
                    .filter(|p| session.is_none() && p.worker.is_none())
                    .map(|p| p.profile.effort.as_str())
            })
            .filter(|s| !s.is_empty())
    {
        ensure!(
            super::catalog::valid_thinking(level, omp),
            "Invalid thinking selector"
        );
        argv.extend(["--thinking".into(), level.into()]);
    }
    if config["internal"] == true || config["persistSession"] == false {
        argv.push("--no-session".into());
    } else if let Some(source) = session {
        match source {
            Source::Resume(path, _) => argv.extend(["--session".into(), path.into()]),
            Source::Empty(id) => argv.extend(["--session-id".into(), id.into()]),
            Source::Fork(path, directory) => {
                let cwd = config["cwd"]
                    .as_str()
                    .context("Provider session requires cwd")?;
                argv.extend(super::history::fork_profile_flag(
                    &spec.command,
                    path,
                    &env,
                    Path::new(cwd),
                    &context.home,
                ));
                argv.extend([
                    "--fork".into(),
                    path.into(),
                    "--session-dir".into(),
                    directory
                        .to_str()
                        .context("Invalid OMP fork directory")?
                        .into(),
                ]);
            }
        }
    }
    let mut guard = None;
    let mut extension_flag = "--extension";
    let extension = assets.filter(|assets| !omp || assets.account_command.is_some());
    if omp && !matches!(session, Some(Source::Fork(..))) {
        let mut prompt = system_prompt(config);
        // OMP repeats the entire live shell execution graph on each update.
        // RPC clients use the text, exit status and file changes, not the graph.
        let mut overlay = json!({"display":{"shellVisualization":false}});
        // OMP builds the tool descriptions before session_start. Seed an explicit
        // choice here so the restored prompt and parser agree from the first turn.
        // A later runtime override outranks this overlay, including on reload.
        if extension.is_some()
            && let Some(enabled) = config["featureValues"]["text_tool_calls"].as_bool()
        {
            overlay["tools"]["textToolCalls"] = enabled.into();
        }
        if let Some(policy) = &policy {
            extension.context("This OMP command disables Passession extensions. Disable the project profile or change the provider command.")?;
            policy.settings(&mut overlay, &mut argv, &mut prompt)?;
        }
        if let Some(assets) = assets {
            let file = assets
                .directory
                .path()
                .join(format!("profile-{}.yml", uuid::Uuid::new_v4()));
            // JSON is a YAML subset. Keep user configuration intact and layer
            // the RPC settings last, before any literal command arguments.
            private_write(&file, &serde_json::to_vec(&overlay)?)?;
            let end = argv.iter().position(|s| s == "--").unwrap_or(argv.len());
            argv.splice(
                end..end,
                [
                    "--config".into(),
                    file.to_str().context("Invalid OMP overlay path")?.into(),
                ],
            );
        }
        if let (Some(project), Some(assets)) = (context.env.get(teams::PROJECT_CONTEXT), extension)
        {
            let roles = policy.as_ref().map_or(&Role::ALL[..], Policy::team_roles);
            let team = if task_enabled(&argv) {
                teams::prepare_omp(
                    spec,
                    &context.home,
                    project,
                    assets.directory.path(),
                    &mut argv,
                    policy.as_ref().map_or(0, |p| p.profile.concurrency),
                    roles,
                )?
            } else {
                None
            };
            if let Some(policy) = policy.as_ref().filter(|p| p.restricted()) {
                // Trusted paths admit only files. A declarative team is a package, so
                // use explicit-only discovery for it and the guard together.
                let team_roles = if team.is_some() {
                    argv.push("--no-extensions".into());
                    roles
                } else {
                    extension_flag = "--trusted-extension";
                    &[]
                };
                guard = Some(policy.extension(assets, project, team_roles)?);
                if policy.orchestrator() {
                    prompt.push_str(if team.is_some() {
                        "\nDelegate only to the listed team."
                    } else if policy.profile.files.is_empty() {
                        "\nUse task with agent `task` or `scout` only."
                    } else {
                        "\nUse task with agent `scout` only."
                    });
                }
            }
            if let Some(instructions) = team {
                if !prompt.is_empty() {
                    prompt.push_str("\n\n");
                }
                prompt.push_str(&instructions);
            }
        }
        if !prompt.is_empty() {
            // This is literal text. OMP probes single-line values as paths and
            // can reread a same-named workspace file on every /reload.
            if !prompt.contains('\n') {
                prompt.push('\n');
            }
            argv.extend(["--append-system-prompt".into(), prompt]);
        }
    }
    if let Some(assets) = extension {
        if omp {
            // Assets can outlive an approval-mode restart. Pass the current
            // session's toggles to this process, not to the shared module file.
            let features = &config["featureValues"];
            // A resumed journal may initially have a fallback model until
            // initialized_state restores the exact requested provider.
            let resume_provider = config["model"]
                .as_str()
                .filter(|model| {
                    matches!(session, Some(Source::Resume(..))) && !model.starts_with('@')
                })
                .and_then(|model| model.split_once('/').or_else(|| model.split_once(':')))
                .map(|(provider, _)| provider);
            env.insert(
                INITIAL_CONTROLS_ENV.into(),
                json!({
                    "precise_mode": features["precise_mode"] == true,
                    "wait_watchdog": features["wait_watchdog"] == true,
                    "resumeProvider": resume_provider,
                })
                .to_string(),
            );
        } else {
            let mcp = assets.directory.path().join("mcp.json");
            if mcp.exists() {
                argv.extend(["--mcp-config".into(), mcp.to_string_lossy().into_owned()]);
            }
        }
        let extension = if let Some(guard) = guard {
            guard
        } else {
            let approvals = policy.as_ref().is_some_and(Policy::project_approvals);
            let path = assets.directory.path().join(if approvals {
                "psess-project.mjs"
            } else {
                "psess-integration.mjs"
            });
            if let Some(command) = &assets.account_command
                && !path.try_exists()?
            {
                let code = include_str!("omp-integration.mjs")
                    .replace("__PSESS_ACCOUNT_COMMAND__", command)
                    .replace(
                        "/*__PSESS_PROJECT__*/ false",
                        if approvals { "true" } else { "false" },
                    );
                private_write(&path, code.as_bytes())?;
            }
            path
        };
        argv.extend([
            extension_flag.into(),
            extension.to_string_lossy().into_owned(),
        ]);
    }
    Ok(CommandSpec {
        program,
        args: argv,
        cwd: Some(PathBuf::from(
            config["cwd"]
                .as_str()
                .ok_or_else(|| anyhow!("Provider session requires cwd"))?,
        )),
        env,
        clear_env: true,
    })
}

pub(super) fn omp_assets(spec: &ProviderSpec) -> Result<Assets> {
    let directory = tempfile::Builder::new().prefix("psess-omp-").tempdir()?;
    let account_command = allows_omp_account_bridge(spec)
        .then(|| format!("psess-account-{}", uuid::Uuid::new_v4().simple()));
    Ok(Assets {
        directory,
        mcp: false,
        account_command,
    })
}
pub fn system_prompt(config: &Value) -> String {
    let system = config["systemPrompt"].as_str().unwrap_or_default().trim();
    let daemon = config["daemonAppendSystemPrompt"]
        .as_str()
        .unwrap_or_default()
        .trim();
    if system.is_empty() {
        daemon.into()
    } else if daemon.is_empty() || daemon == system {
        system.into()
    } else {
        format!("{system}\n\n{daemon}")
    }
}
fn rpc_timeout(spec: &ProviderSpec, config: &Value) -> Option<Duration> {
    config
        .pointer("/providerOptions/rpcTimeoutMs")
        .or_else(|| spec.options.get("rpcTimeoutMs"))
        .and_then(Value::as_u64)
        .filter(|v| *v > 0)
        .map(Duration::from_millis)
}

pub fn timeout(spec: &ProviderSpec, config: &Value) -> Duration {
    rpc_timeout(spec, config).unwrap_or(Duration::from_secs(60))
}

// Some OMP providers allow the previous request to settle for up to 120s
// before acknowledging a steer. Leave room for the RPC reply itself.
pub(super) fn steer_timeout(spec: &ProviderSpec, config: &Value) -> Duration {
    if spec.family == "omp" {
        rpc_timeout(spec, config).unwrap_or(Duration::from_secs(130))
    } else {
        timeout(spec, config)
    }
}

pub fn ready_timeout(spec: &ProviderSpec, config: &Value) -> Duration {
    rpc_timeout(spec, config).unwrap_or(Duration::from_secs(20))
}

// OMP opens the saved journal and restores context before it starts the RPC
// loop. There is no startup progress frame to reset an inactivity watchdog.
pub(super) fn resume_timeout(spec: &ProviderSpec, config: &Value) -> Duration {
    rpc_timeout(spec, config).unwrap_or(Duration::from_secs(120))
}

fn helper_argv<'a>(key: &str, value: &'a Value) -> Result<(&'a str, &'a [Value])> {
    let (program, args) = value
        .as_array()
        .and_then(|values| values.split_first())
        .and_then(|(program, args)| Some((program.as_str()?, args)))
        .ok_or_else(|| anyhow!("{key} must be argv with an absolute executable path"))?;
    let path = Path::new(program);
    if !path.is_absolute() || program.contains('\0') {
        bail!("{key} must start with an absolute executable path");
    }
    // On Windows the process API may implicitly invoke cmd.exe for batch files.
    if cfg!(windows)
        && !path
            .extension()
            .and_then(|extension| extension.to_str())
            .is_some_and(|extension| extension.eq_ignore_ascii_case("exe"))
    {
        bail!("{key} must start with an .exe path on Windows");
    }
    if args
        .iter()
        .any(|arg| arg.as_str().is_none_or(|arg| arg.contains('\0')))
    {
        bail!("{key} arguments must be strings without NUL characters");
    }
    Ok((program, args))
}

pub(in crate::providers) fn validate_catalog_options(options: &Value) -> Result<()> {
    if let Some(discovery) = options.get("catalogDiscovery")
        && !matches!(discovery.as_str(), Some("auto" | "manual"))
    {
        bail!("catalogDiscovery must be 'auto' or 'manual'");
    }
    if let Some(value) = options.get("catalogRefreshCommand") {
        if options["catalogDiscovery"] != "manual" {
            bail!("catalogRefreshCommand requires catalogDiscovery 'manual'");
        }
        helper_argv("catalogRefreshCommand", value)?;
    }
    if let Some(value) = options.get("setupCommand") {
        helper_argv("setupCommand", value)?;
    }
    if let Some(mode) = options.get("toolUpdate")
        && !matches!(mode.as_str(), Some("self" | "off"))
    {
        bail!("toolUpdate must be 'self' or 'off'");
    }
    Ok(())
}

pub(in crate::providers) fn omp_helper_command(
    spec: &ProviderSpec,
    cwd: &Path,
    key: &str,
) -> Result<Option<CommandSpec>> {
    if spec.family != "omp" {
        return Ok(None);
    }
    let Some(value) = spec.options.get(key) else {
        return Ok(None);
    };
    let (program, args) = helper_argv(key, value)?;
    Ok(Some(CommandSpec {
        program: program.to_owned(),
        args: args
            .iter()
            .map(|arg| arg.as_str().expect("validated helper argv").to_owned())
            .collect(),
        cwd: Some(cwd.to_path_buf()),
        env: provider_env(spec, None),
        clear_env: true,
    }))
}

pub(super) async fn refresh_catalog(
    spec: &ProviderSpec,
    config: &Value,
    cancel: tokio_util::sync::CancellationToken,
) -> Result<bool> {
    let cwd = Path::new(
        config["cwd"]
            .as_str()
            .context("Catalog refresh requires cwd")?,
    );
    let Some(command) = omp_helper_command(spec, cwd, "catalogRefreshCommand")? else {
        return Ok(true);
    };
    let output = process::run(command, 1024 * 1024, timeout(spec, config), cancel)
        .await
        .map_err(|_| anyhow!("OMP catalog refresh command did not complete"))?;
    // stdout and stderr may contain credentials. Publish neither, and take
    // model identities only from OMP's own registry.
    if output.status != 0 {
        bail!(
            "OMP catalog refresh command exited with status {}",
            output.status
        );
    }
    let rows: Vec<serde::de::IgnoredAny> = serde_json::from_slice(&output.stdout)
        .map_err(|_| anyhow!("OMP catalog refresh command must return a JSON array"))?;
    Ok(!rows.is_empty())
}

pub fn validate_options(family: &str, options: &Value) -> Result<()> {
    if options.is_null() {
        return Ok(());
    }
    if family == "omp" {
        validate_catalog_options(options)?;
    }
    let options = options
        .as_object()
        .ok_or_else(|| anyhow!("Provider options must be an object"))?;
    for (key, value) in options {
        match key.as_str() {
            "rpcTimeoutMs" => {
                if value.as_u64().is_none_or(|v| v == 0) {
                    bail!("rpcTimeoutMs must be a positive integer");
                }
            }
            "extensionTimeoutMs" if family == "pi" => {
                if value.as_u64().is_none_or(|v| v == 0) {
                    bail!("extensionTimeoutMs must be a positive integer");
                }
            }
            "sessionDir" => {
                if value.as_str().is_none_or(|v| v.is_empty()) {
                    bail!("sessionDir must be nonempty");
                }
            }
            "catalogDiscovery" | "catalogRefreshCommand" | "setupCommand" | "toolUpdate"
                if family == "omp" => {}
            "smolModel" | "slowModel" | "planModel" if family == "omp" => {
                if value.as_str().is_none_or(|v| v.is_empty()) {
                    bail!("{key} must be nonempty");
                }
            }
            _ => bail!("Unknown {family} provider option: {key}"),
        }
    }
    Ok(())
}
fn pi_agent_dir(env: &BTreeMap<String, String>) -> PathBuf {
    let home = env
        .get("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| dirs::home_dir().unwrap_or_default());
    env.get("PI_CODING_AGENT_DIR")
        .map(|value| value.trim())
        .filter(|v| !v.is_empty())
        .map(|value| {
            if value == "~" {
                home.clone()
            } else if let Some(rest) = value.strip_prefix("~/") {
                home.join(rest)
            } else {
                PathBuf::from(value)
            }
        })
        .unwrap_or_else(|| home.join(".pi/agent"))
}
async fn probe_key(launch: &CommandSpec, omp: Option<super::history::OmpCommandPaths>) -> String {
    let watched = if let Some(omp) = omp {
        let mut paths = Vec::new();
        for dir in std::iter::once(&omp.agent).chain(omp.data.as_ref()) {
            paths.extend([dir.join("agent.db"), dir.join("agent.db-wal")]);
        }
        let workspace = launch.cwd.as_ref().map(|cwd| cwd.join(".omp"));
        for dir in std::iter::once(&omp.agent).chain(workspace.as_ref()) {
            paths.extend(
                [
                    "extensions",
                    "skills",
                    "settings.json",
                    "config.yml",
                    "config.yaml",
                    "models.json",
                ]
                .map(|name| dir.join(name)),
            );
        }
        paths
    } else {
        let agent = pi_agent_dir(&launch.env);
        let mut paths = vec![agent.join("extensions"), agent.join("settings.json")];
        if let Some(cwd) = &launch.cwd {
            paths.extend([cwd.join(".pi/extensions"), cwd.join(".pi/settings.json")]);
        }
        paths
    };
    let fingerprint = memo::fingerprint(&watched).await;
    memo::key(&json!([
        launch.program,
        launch.args,
        launch.cwd.as_ref().map(|cwd| cwd.to_string_lossy()),
        memo::shared_env(&launch.env),
        fingerprint
    ]))
}
pub(super) fn probe_command(
    spec: &ProviderSpec,
    config: &Value,
    context: &LaunchContext,
) -> Result<CommandSpec> {
    let mut launch = command(spec, config, context, None, None)?;
    if spec.family == "omp" {
        // A catalog or command probe must not lease a configured conversation.
        strip_omp_session_id(&mut launch.args);
    }
    Ok(launch)
}

pub(super) async fn start_probe(
    launch: CommandSpec,
    spec: &ProviderSpec,
    config: &Value,
    cancel: tokio_util::sync::CancellationToken,
) -> Result<(Arc<Transport>, tokio::task::JoinHandle<()>)> {
    let (runtime, mut events) = Transport::spawn(launch, timeout(spec, config), cancel).await?;
    let drain = tokio::spawn(async move { while events.recv().await.is_some() {} });
    if spec.family == "omp"
        && let Err(error) = runtime.negotiate(ready_timeout(spec, config)).await
    {
        runtime.close().await.ok();
        drain.abort();
        return Err(error);
    }
    Ok((runtime, drain))
}

pub(super) async fn probe_commands(
    spec: &ProviderSpec,
    config: &Value,
    context: &LaunchContext,
    probes: &CommandProbes,
) -> Result<Arc<[Value]>> {
    let launch = probe_command(spec, config, context)?;
    let omp = spec.family == "omp";
    let paths = if omp {
        Some(super::history::omp_command_paths(
            &spec.command,
            &launch.env,
            launch.cwd.as_deref().context("OMP requires cwd")?,
            &context.home,
            None,
        )?)
    } else {
        None
    };
    let key = probe_key(&launch, paths).await;
    probes
        .get_or_load(key, &context.cancel, || async move {
            let cancel = context.cancel.child_token();
            let _stop = cancel.clone().drop_guard();
            let (probe, drain) = start_probe(launch, spec, config, cancel).await?;
            let request = if omp {
                "get_available_commands"
            } else {
                "get_commands"
            };
            let reply = probe.request(json!({"type":request})).await;
            let close = probe.close().await;
            drain.abort();
            let mut reply = reply?;
            close?;
            let Some(Value::Array(commands)) = reply.get_mut("commands").map(Value::take) else {
                bail!("Provider returned no command list");
            };
            Ok(Loaded::Complete(commands.into()))
        })
        .await
}
pub async fn pi_assets(
    spec: &ProviderSpec,
    config: &Value,
    context: &LaunchContext,
    probes: &CommandProbes,
) -> Result<Assets> {
    let directory = tempfile::Builder::new()
        .prefix("psess-pi-extension-")
        .tempdir()?;
    let mut builtin = json!({});
    let servers = context.mcp_servers.as_object();
    let mut supported = false;
    if servers.is_some_and(|s| !s.is_empty()) {
        let probe_config = json!({"cwd":config["cwd"],"providerOptions":config["providerOptions"]});
        let commands = match probe_commands(spec, &probe_config, context, probes).await {
            Ok(commands) => commands,
            Err(error) => {
                tracing::debug!(%error,"Pi MCP capability probe unavailable");
                Arc::from([])
            }
        };
        let adapter = commands.iter().any(|c| {
            c["source"] == "extension"
                && c["name"].as_str().is_some_and(|n| {
                    n == "mcp"
                        || n.strip_prefix("mcp:")
                            .is_some_and(|s| !s.is_empty() && s.bytes().all(|c| c.is_ascii_digit()))
                })
                && (c.get("sourceInfo").is_none_or(Value::is_null)
                    || c["sourceInfo"].to_string().contains("pi-mcp-adapter"))
        });
        let built_in = commands.iter().any(|c| {
            c["source"] == "extension"
                && c["name"] == "mcp"
                && c.pointer("/sourceInfo/path") == Some(&json!("builtin:mcp"))
        });
        if adapter {
            let agent = pi_agent_dir(&external_env(spec, context));
            let path = agent.join("mcp.json");
            let mut global = match tokio::fs::read(&path).await {
                Ok(bytes) => serde_json::from_slice::<Value>(&bytes)?,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => json!({}),
                Err(error) => return Err(error.into()),
            };
            let object = global
                .as_object_mut()
                .ok_or_else(|| anyhow!("Pi MCP config must contain an object"))?;
            let mut merged = object
                .remove("mcpServers")
                .and_then(|v| v.as_object().cloned())
                .or_else(|| {
                    object
                        .remove("mcp-servers")
                        .and_then(|v| v.as_object().cloned())
                })
                .unwrap_or_default();
            object.remove("mcp-servers");
            for (name, server) in servers.unwrap() {
                merged.insert(name.clone(), pi_server(server, true));
            }
            object.insert("mcpServers".into(), Value::Object(merged));
            private_write(
                &directory.path().join("mcp.json"),
                &serde_json::to_vec(&global)?,
            )?;
            supported = true;
        } else if built_in {
            for (name, server) in servers.unwrap() {
                if !name
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-')
                {
                    bail!(
                        "Pi built-in MCP server names may only contain letters, digits, '_' and '-'"
                    );
                }
                if server["type"] == "sse" {
                    bail!(
                        "Pi built-in MCP cannot register SSE server '{name}'; load pi-mcp-adapter"
                    );
                }
                builtin[name] = pi_server(server, false);
            }
            supported = true;
        }
    }
    private_write(
        &directory.path().join("runtime.json"),
        &serde_json::to_vec(&json!({"systemPrompt":system_prompt(config),"mcpServers":builtin}))?,
    )?;
    private_write(
        &directory.path().join("psess-integration.mjs"),
        include_bytes!("pi-integration.mjs"),
    )?;
    Ok(Assets {
        directory,
        mcp: supported,
        account_command: None,
    })
}
fn pi_server(server: &Value, adapter: bool) -> Value {
    let mut value = json!({});
    if server["type"] == "stdio" {
        for key in ["command", "args", "env"] {
            if let Some(field) = server.get(key) {
                value[key] = field.clone();
            }
        }
    } else {
        for key in ["url", "headers"] {
            if let Some(field) = server.get(key) {
                value[key] = field.clone();
            }
        }
        if adapter {
            value["auth"] = json!(false);
            value["oauth"] = json!(false);
        }
    }
    value
}
pub fn private_write(path: &std::path::Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)?.write_all(bytes)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{ProviderSpec, Source, command, probe_key, validate_options};
    use psess_client::process::CommandSpec;
    use serde_json::{Value, json};
    use std::{collections::BTreeMap, path::Path};

    #[test]
    fn omp_resume_allows_native_restore_without_extending_other_rpc_deadlines() {
        use std::time::Duration;

        let mut spec = ProviderSpec {
            id: "omp".into(),
            family: "omp".into(),
            command: vec!["omp".into()],
            env: BTreeMap::new(),
            options: Value::Null,
            defaults: Value::Null,
            runtime_settings: Value::Null,
            configured_models: vec![],
        };
        assert!(super::resume_timeout(&spec, &Value::Null) > super::timeout(&spec, &Value::Null));
        assert!(super::timeout(&spec, &Value::Null) > super::ready_timeout(&spec, &Value::Null));
        assert!(super::steer_timeout(&spec, &Value::Null) > Duration::from_secs(120));
        spec.family = "pi".into();
        assert_eq!(
            super::steer_timeout(&spec, &Value::Null),
            super::timeout(&spec, &Value::Null)
        );
        spec.family = "omp".into();
        spec.options = json!({"rpcTimeoutMs":1234});
        let config = json!({"providerOptions":{"rpcTimeoutMs":17}});
        for deadline in [
            super::resume_timeout,
            super::steer_timeout,
            super::ready_timeout,
            super::timeout,
        ] {
            assert_eq!(deadline(&spec, &Value::Null), Duration::from_millis(1234));
            assert_eq!(deadline(&spec, &config), Duration::from_millis(17));
        }
    }

    #[test]
    fn timeout_options_require_positive_u64_integers() {
        for (family, key) in [
            ("pi", "rpcTimeoutMs"),
            ("omp", "rpcTimeoutMs"),
            ("pi", "extensionTimeoutMs"),
        ] {
            for value in [json!(1), json!(u64::MAX)] {
                assert!(validate_options(family, &json!({key: value})).is_ok());
            }
            for value in [
                Value::Null,
                json!(false),
                json!("1"),
                json!(0),
                json!(-1),
                json!(1.0),
                json!(0.5),
                serde_json::from_str::<Value>("18446744073709551616").unwrap(),
            ] {
                assert!(
                    validate_options(family, &json!({key: value})).is_err(),
                    "{family} accepted {key}={value}"
                );
            }
        }
        assert!(validate_options("omp", &json!({"extensionTimeoutMs": 1})).is_err());
    }

    #[test]
    fn manual_omp_provider_commands_require_fixed_absolute_argv() {
        let exe = if cfg!(windows) {
            r"C:\pinned runtime\node.exe"
        } else {
            "/pinned runtime/node"
        };
        let settings = json!({
            "catalogDiscovery": "manual",
            "catalogRefreshCommand": [exe, "models", "--omp-json"],
            "setupCommand": [exe, "setup"],
        });
        assert!(validate_options("omp", &settings).is_ok());
        assert!(crate::providers::options::validate("profile", "omp", &settings).is_ok());
        assert!(validate_options("pi", &settings).is_err());
        assert!(validate_options("omp", &json!({"catalogDiscovery":"auto"})).is_ok());
        assert!(validate_options("omp", &json!({"catalogDiscovery":"network"})).is_err());
        assert!(validate_options("omp", &json!({"catalogRefreshCommand":[exe,"models"]})).is_err());
        for key in ["catalogRefreshCommand", "setupCommand"] {
            for value in [
                json!("not argv"),
                json!([]),
                json!(["relative.exe"]),
                json!([exe, 1]),
                json!([exe, "nul\u{0}arg"]),
            ] {
                let options = json!({"catalogDiscovery":"manual", key:value});
                assert!(validate_options("omp", &options).is_err());
            }
        }
    }

    #[test]
    fn project_rules_narrow_but_do_not_replace_role_and_provider_selectors() -> anyhow::Result<()> {
        let spec = ProviderSpec {
            id: "custom".into(),
            family: "omp".into(),
            command: vec!["omp".into(), "--model=provider/from-command".into()],
            env: BTreeMap::new(),
            options: json!({}),
            defaults: json!({}),
            runtime_settings: json!({}),
            configured_models: vec![],
        };
        let mut context =
            super::super::JsonlProvider::new(spec.clone()).context(Default::default());
        let home = tempfile::tempdir()?;
        context.home = home.path().into();
        context.env.insert(
            crate::agent::teams::PROJECT_CONTEXT.into(),
            "project".into(),
        );
        context.env.insert(super::PROFILE_CONTEXT.into(),json!({
            "profile":{"name":"Reviewer","role":"review","concurrency":1,"instructions":"Role brief"},
            "project":{"enabled":true,"instructions":"Use Korean","model":"provider/project","effort":"high",
            "maxParallel":4,"maxRepairs":1,"finalChecks":["cargo test"]}
        }).to_string());
        let assets = super::omp_assets(&spec)?;
        let config = json!({"cwd":home.path(),"thinkingOptionId":"low"});
        let launch = command(&spec, &config, &context, None, Some(&assets))?;
        assert!(!launch.args.iter().any(|arg| arg == "provider/project"));
        assert!(
            launch
                .args
                .windows(2)
                .any(|pair| pair == ["--thinking", "low"])
        );
        assert!(
            launch
                .args
                .windows(2)
                .any(|pair| pair == ["--tools", "read,grep,glob"])
        );
        assert!(launch.args.iter().any(|arg| arg.contains("Role brief")
            && arg.contains("Use Korean")
            && !arg.contains("cargo test")));
        let overlay = launch.args.windows(2).find(|p| p[0] == "--config").unwrap();
        let overlay: Value = serde_json::from_slice(&std::fs::read(&overlay[1])?)?;
        assert_eq!(overlay["task"]["maxConcurrency"], 1);
        let resumed = command(
            &spec,
            &config,
            &context,
            Some(Source::Resume("session.jsonl", None)),
            Some(&assets),
        )?;
        assert!(
            resumed
                .args
                .iter()
                .any(|arg| arg.contains("Role brief") && !arg.contains("Use Korean"))
        );
        Ok(())
    }

    #[test]
    fn project_policy_sets_fresh_defaults_without_overriding_resume_or_leaking_to_child_env()
    -> anyhow::Result<()> {
        let spec = ProviderSpec {
            id: "custom".into(),
            family: "omp".into(),
            command: vec!["omp".into()],
            env: BTreeMap::new(),
            options: json!({}),
            defaults: json!({}),
            runtime_settings: json!({}),
            configured_models: vec![],
        };
        let mut context =
            super::super::JsonlProvider::new(spec.clone()).context(Default::default());
        let home = tempfile::tempdir()?;
        context.home = home.path().into();
        context.env.insert(
            crate::agent::teams::PROJECT_CONTEXT.into(),
            "project".into(),
        );
        context.env.insert(
            super::PROFILE_CONTEXT.into(),
            json!({"profile":{
                "name":"Dev","role":"development","model":"provider/new","effort":"high",
                "skills":true,"skillNames":["docs"],"mcp":["reference","search"],
                "context":50000,"requests":18,"concurrency":3
            }})
            .to_string(),
        );
        let assets = super::omp_assets(&spec)?;
        let config =
            json!({"cwd":home.path(),"model":"provider/original","thinkingOptionId":"low"});
        let launch = command(&spec, &config, &context, None, Some(&assets))?;
        let value =
            |flag: &str| &launch.args[launch.args.iter().position(|arg| arg == flag).unwrap() + 1];
        assert_eq!(value("--model"), "provider/original");
        assert_eq!(value("--thinking"), "low");
        let defaults = json!({"cwd":home.path()});
        let fresh = command(&spec, &defaults, &context, None, Some(&assets))?;
        assert!(
            fresh
                .args
                .windows(2)
                .any(|s| s == ["--model", "provider/new"])
        );
        assert!(fresh.args.windows(2).any(|s| s == ["--thinking", "high"]));
        assert_eq!(value("--skills"), "docs");
        assert_eq!(value("--only-mcp"), "reference,search");
        assert!(!launch.env.contains_key(super::PROFILE_CONTEXT));
        let overlay: Value = serde_json::from_slice(&std::fs::read(value("--config"))?)?;
        assert_eq!(overlay["display"]["shellVisualization"], false);
        assert_eq!(overlay["task"]["softRequestBudget"], 18);
        assert_eq!(overlay["task"]["maxConcurrency"], 3);
        assert_eq!(overlay["compaction"]["thresholdTokens"], 50000);
        let resume = command(
            &spec,
            &config,
            &context,
            Some(Source::Resume("existing.jsonl", None)),
            Some(&assets),
        )?;
        assert!(
            !resume
                .args
                .iter()
                .any(|arg| arg == "--model" || arg == "--thinking")
        );
        let mut bound: Value = serde_json::from_str(&context.env[super::PROFILE_CONTEXT])?;
        bound["worker"] = json!("implement");
        context
            .env
            .insert(super::PROFILE_CONTEXT.into(), bound.to_string());
        let worker = command(&spec, &defaults, &context, None, Some(&assets))?;
        assert!(
            !worker
                .args
                .iter()
                .any(|s| s == "--model" || s == "--thinking")
        );
        context.env.insert(
            super::PROFILE_CONTEXT.into(),
            json!({"profile":{"name":"Lead","role":"orchestrator"}}).to_string(),
        );
        assert!(command(&spec, &config, &context, None, None).is_err());
        let lead = command(&spec, &config, &context, None, Some(&assets))?;
        assert!(
            lead.args
                .windows(2)
                .any(|args| args == ["--tools", "read,grep,glob,task,wait"])
        );
        Ok(())
    }

    #[test]
    fn headless_omp_keeps_user_settings_and_limits_shell_output_across_resume() -> anyhow::Result<()>
    {
        let home = tempfile::tempdir()?;
        let user = home.path().join("user.yml");
        let original = "display:\n  shellVisualization: true\n  showImages: false\n";
        std::fs::write(&user, original)?;
        let spec = ProviderSpec {
            id: "custom".into(),
            family: "omp".into(),
            command: vec![
                "omp".into(),
                "--no-extensions".into(),
                "--config".into(),
                user.to_string_lossy().into_owned(),
            ],
            env: BTreeMap::new(),
            options: json!({}),
            defaults: json!({}),
            runtime_settings: json!({}),
            configured_models: vec![],
        };
        let context = super::super::JsonlProvider::new(spec.clone()).context(Default::default());
        let assets = super::omp_assets(&spec)?;
        let config = json!({"cwd":home.path(),"featureValues":{"text_tool_calls":false}});
        for source in [None, Some(Source::Resume("session.jsonl", None))] {
            let launch = command(&spec, &config, &context, source, Some(&assets))?;
            assert!(!launch.args.iter().any(|arg| arg == "--extension"));
            let mut files = launch
                .args
                .windows(2)
                .filter(|args| args[0] == "--config")
                .map(|args| Path::new(&args[1]));
            assert_eq!(files.next(), Some(user.as_path()));
            let overlay: Value = serde_json::from_slice(&std::fs::read(files.next().unwrap())?)?;
            assert_eq!(overlay, json!({"display":{"shellVisualization":false}}));
            assert!(files.next().is_none());
        }
        assert_eq!(std::fs::read_to_string(user)?, original);
        Ok(())
    }
    #[test]
    fn project_policy_keeps_team_and_write_authority_with_the_assigned_role() -> anyhow::Result<()>
    {
        let spec = ProviderSpec {
            id: "omp".into(),
            family: "omp".into(),
            command: vec!["omp".into()],
            env: BTreeMap::new(),
            options: json!({}),
            defaults: json!({}),
            runtime_settings: json!({}),
            configured_models: vec![],
        };
        let home = tempfile::tempdir()?;
        let mut context =
            super::super::JsonlProvider::new(spec.clone()).context(Default::default());
        context.home = home.path().into();
        context
            .env
            .insert(super::teams::PROJECT_CONTEXT.into(), "project".into());
        let assets = super::omp_assets(&spec)?;
        let config = json!({"cwd":home.path(),"modeId":"write"});
        let profile = json!({"name":"Scoped","role":"orchestrator","files":["src/lib.rs"]});
        for (worker, tools) in [
            ("lead", "read,grep,glob,task,wait"),
            ("implement", "read,grep,glob,write"),
            ("verify", "read,grep,glob"),
            ("explore", "read,grep,glob"),
            ("review", "read,grep,glob"),
        ] {
            context.env.insert(
                super::PROFILE_CONTEXT.into(),
                json!({"profile":profile,"worker":worker}).to_string(),
            );
            let launch = command(&spec, &config, &context, None, Some(&assets))?;
            assert!(launch.args.windows(2).any(|s| s == ["--tools", tools]));
            assert!(
                launch
                    .args
                    .windows(2)
                    .any(|s| s == ["--approval-mode", "write"])
            );
            assert!(launch.args.iter().any(|s| s == "--trusted-extension"));
            assert!(
                launch
                    .args
                    .windows(2)
                    .any(|s| s[0] == "--only-mcp" && !s[1].is_empty())
            );
        }

        context.env.insert(
            super::PROFILE_CONTEXT.into(),
            json!({"profile":{"name":"Plain","role":"custom","tools":"disabled"}}).to_string(),
        );
        let plain = command(&spec, &config, &context, None, Some(&assets))?;
        assert!(!plain.args.iter().any(|s| s == "--append-system-prompt"));
        std::fs::write(home.path().join("Keep scope"), "Not the configured prompt")?;
        let prompt = json!({"cwd":home.path(),"systemPrompt":" Keep scope ","daemonAppendSystemPrompt":"Keep scope"});
        let launch = command(&spec, &prompt, &context, None, Some(&assets))?;
        assert!(
            launch
                .args
                .windows(2)
                .any(|s| s == ["--append-system-prompt", "Keep scope\n"])
        );
        Ok(())
    }

    #[test]
    fn empty_omp_resume_preserves_identity_and_policy_but_not_new_defaults() -> anyhow::Result<()> {
        let id = "019a9796-217f-7000-8000-ac4deb3aae4d";
        let mut spec = ProviderSpec {
            id: "omp".into(),
            family: "omp".into(),
            command: vec!["omp".into(), "--session-id=other".into()],
            env: BTreeMap::new(),
            options: json!({}),
            defaults: json!({}),
            runtime_settings: json!({}),
            configured_models: vec![],
        };
        let home = tempfile::tempdir()?;
        let mut context =
            super::super::JsonlProvider::new(spec.clone()).context(Default::default());
        context.home = home.path().into();
        context
            .env
            .insert(super::teams::PROJECT_CONTEXT.into(), "project".into());
        context.env.insert(
            super::PROFILE_CONTEXT.into(),
            json!({"profile":{"name":"Review","role":"review","model":"provider/new","effort":"high"}}).to_string(),
        );
        let assets = super::omp_assets(&spec)?;
        let source = Some(Source::Empty(id));
        let config = json!({"cwd":home.path(),"modeId":"ask","model":"provider/stored","thinkingOptionId":"low"});
        let launch = command(&spec, &config, &context, source, Some(&assets))?;
        for pair in [
            ["--session-id", id],
            ["--model", "provider/stored"],
            ["--thinking", "low"],
            ["--approval-mode", "always-ask"],
            ["--tools", "read,grep,glob"],
        ] {
            assert!(launch.args.windows(2).any(|args| args == pair));
        }
        assert!(
            !launch
                .args
                .iter()
                .any(|s| s == "--session" || s.starts_with("--session-id="))
        );
        assert!(launch.args.iter().any(|s| s == "--trusted-extension"));
        let missing = command(
            &spec,
            &json!({"cwd":home.path()}),
            &context,
            source,
            Some(&assets),
        )?;
        assert!(
            !missing
                .args
                .iter()
                .any(|s| s == "--model" || s == "--thinking")
        );
        for flag in [
            "--continue",
            "-c",
            "--restore",
            "--resume=saved",
            "-r",
            "--session",
            "--fork=other",
            "--no-session",
            "--",
        ] {
            spec.command.push(flag.into());
            assert!(
                command(&spec, &config, &context, source, Some(&assets)).is_err(),
                "{flag}"
            );
            spec.command.pop();
        }
        Ok(())
    }

    #[test]
    fn omp_resume_launch_uses_the_original_file_and_only_an_explicit_model() {
        let mut spec = ProviderSpec {
            id: "omp".into(),
            family: "omp".into(),
            command: vec!["omp".into()],
            env: BTreeMap::new(),
            options: Value::Null,
            defaults: Value::Null,
            runtime_settings: Value::Null,
            configured_models: vec![],
        };
        let context = super::super::JsonlProvider::new(spec.clone()).context(Default::default());
        let config = json!({"cwd":".","model":"known/stale","modeId":"ask"});
        let path = "path with spaces/original.jsonl";
        let model = "native/router/model:free";
        let resume = Some(Source::Resume(path, None));
        let recovery = Some(Source::Resume(path, Some(model)));
        let implicit = command(&spec, &config, &context, resume, None).unwrap();
        let chosen = command(&spec, &config, &context, recovery, None).unwrap();

        assert!(!implicit.args.iter().any(|arg| arg == "--model"));
        assert_eq!(
            chosen.args,
            [
                "--mode",
                "rpc-ui",
                "--approval-mode",
                "always-ask",
                "--model",
                model,
                "--session",
                path,
            ]
            .map(str::to_owned),
        );
        for flag in ["--fork=another.jsonl", "--no-session"] {
            spec.command.push(flag.into());
            assert!(command(&spec, &config, &context, recovery, None).is_err());
            spec.command.pop();
        }

        let mut fork_context = context.clone();
        let home = std::env::temp_dir();
        fork_context.env.insert(
            if cfg!(windows) { "USERPROFILE" } else { "HOME" }.into(),
            home.to_str().unwrap().into(),
        );
        fork_context
            .env
            .insert("PI_CONFIG_DIR".into(), ".omp".into());
        let original = home.join(".omp/profiles/team/agent/sessions/source.jsonl");
        let fork = Some(Source::Fork(original.to_str().unwrap(), &home));
        let worker = command(&spec, &config, &fork_context, fork, None).unwrap();
        assert!(worker.args.iter().any(|s| s == "--profile=team"));
        assert!(
            !worker
                .args
                .iter()
                .any(|s| s == "--session" || s == "--model")
        );
        spec.command.push("--profile=explicit".into());
        let worker = command(&spec, &config, &fork_context, fork, None).unwrap();
        assert!(!worker.args.iter().any(|s| s == "--profile=team"));
        spec.command.pop();

        spec.family = "pi".into();
        let pi = command(&spec, &config, &context, resume, None).unwrap();
        assert_eq!(
            pi.args,
            ["--mode", "rpc", "--session", path].map(str::to_owned),
        );
    }

    #[test]
    fn omp_session_id_selector_is_not_reused_to_reopen_a_saved_session() {
        let uuid = "019a9796-217f-7000-8000-ac4deb3aae4d";
        let mut spec = ProviderSpec {
            id: "omp".into(),
            family: "omp".into(),
            command: vec![],
            env: BTreeMap::new(),
            options: Value::Null,
            defaults: Value::Null,
            runtime_settings: Value::Null,
            configured_models: vec![],
        };
        let context = super::super::JsonlProvider::new(spec.clone()).context(Default::default());
        let config = json!({"cwd":".","modeId":"ask"});
        let path = "workspace sessions/saved.jsonl";
        for selector in [
            vec![format!("--session-id={uuid}")],
            vec!["--session-id".into(), uuid.into()],
        ] {
            spec.command = ["omp", "--profile", "work", "--offline"]
                .map(str::to_owned)
                .to_vec();
            spec.command.extend(selector.iter().cloned());
            let fresh = command(&spec, &config, &context, None, None).unwrap();
            assert_eq!(&fresh.args[3..3 + selector.len()], selector.as_slice());

            let resumed = command(
                &spec,
                &config,
                &context,
                Some(Source::Resume(path, None)),
                None,
            )
            .unwrap();
            assert_eq!(resumed.program, "omp");
            assert_eq!(
                resumed.args,
                [
                    "--profile",
                    "work",
                    "--offline",
                    "--mode",
                    "rpc-ui",
                    "--approval-mode",
                    "always-ask",
                    "--session",
                    path,
                ],
            );

            let internal = command(
                &spec,
                &json!({"cwd":".","internal":true}),
                &context,
                None,
                None,
            )
            .unwrap();
            assert!(internal.args.iter().all(|arg| !selector.contains(arg)));
            assert_eq!(
                internal.args.last().map(String::as_str),
                Some("--no-session")
            );
        }
    }

    #[test]
    fn omp_session_id_stripping_preserves_arguments_after_the_separator() {
        let mut args = [
            "--session-id=019a9796-217f-7000-8000-ac4deb3aae4d",
            "--",
            "--session-id",
            "literal",
        ]
        .map(str::to_owned)
        .to_vec();
        super::strip_omp_session_id(&mut args);
        assert_eq!(args, ["--", "--session-id", "literal"]);
    }

    fn launch(cwd: &Path, agent: &str, agent_dir: &Path) -> CommandSpec {
        CommandSpec {
            program: "pi".into(),
            args: vec!["--mode".into(), "rpc".into()],
            cwd: Some(cwd.to_path_buf()),
            env: BTreeMap::from([
                ("PSESS_AGENT_ID".to_owned(), agent.to_owned()),
                (
                    "PI_CODING_AGENT_DIR".to_owned(),
                    agent_dir.to_string_lossy().into_owned(),
                ),
            ]),
            clear_env: true,
        }
    }

    #[tokio::test]
    async fn command_probe_is_shared_per_workspace_until_extensions_change() {
        let (project, other, agent_dir) = (
            tempfile::tempdir().unwrap(),
            tempfile::tempdir().unwrap(),
            tempfile::tempdir().unwrap(),
        );
        let first = probe_key(&launch(project.path(), "a", agent_dir.path()), None).await;
        assert_eq!(
            first,
            probe_key(&launch(project.path(), "b", agent_dir.path()), None).await
        );
        assert_ne!(
            first,
            probe_key(&launch(other.path(), "a", agent_dir.path()), None).await
        );
        std::fs::create_dir_all(project.path().join(".pi/extensions")).unwrap();
        let project_extension =
            probe_key(&launch(project.path(), "a", agent_dir.path()), None).await;
        assert_ne!(first, project_extension);
        std::fs::create_dir_all(agent_dir.path().join("extensions")).unwrap();
        assert_ne!(
            project_extension,
            probe_key(&launch(project.path(), "a", agent_dir.path()), None).await
        );
    }
}
