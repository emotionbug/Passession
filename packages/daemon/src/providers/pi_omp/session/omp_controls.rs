use super::{
    Inner, Session, State, Transport, catalog, history::ForkJournal, launch, thinking_selector,
};
use anyhow::{Context, Result, anyhow, bail, ensure};
use serde_json::{Value, json};
use std::{
    path::Path,
    sync::{Arc, atomic::Ordering},
};

/// Session-scoped extension capabilities, independent of OAuth availability.
/// A missing bit means unsupported, never "available but switched off".
#[derive(Default)]
pub(super) struct SessionControls {
    pub(super) paused: Option<bool>,
    precise: Option<bool>,
    text_tool_calls: Option<bool>,
    watchdog: Option<bool>,
    paste_threshold: Option<u64>,
    cancel_compaction: bool,
    preset: Option<String>,
    roles: Value,
}

impl SessionControls {
    pub(super) fn from_history(descriptor: &Value) -> Self {
        Self {
            preset: descriptor["modelPreset"].as_str().map(str::to_owned),
            ..Self::default()
        }
    }

    fn from_reply(reply: &Value) -> Self {
        let data = &reply["controls"];
        Self {
            paused: data["paused"].as_bool(),
            precise: data["precise_mode"].as_bool(),
            text_tool_calls: data["text_tool_calls"].as_bool(),
            watchdog: data["wait_watchdog"].as_bool(),
            paste_threshold: (data["pasteFiles"] == true).then(|| {
                data["pasteAutoFileThreshold"]
                    .as_u64()
                    .unwrap_or(super::super::DEFAULT_PASTE_THRESHOLD)
            }),
            cancel_compaction: data["cancelCompaction"] == true,
            preset: data["preset"]
                .as_str()
                .filter(|name| psess_protocol::providers::valid_omp_effort(name))
                .map(str::to_owned),
            roles: crate::agent::reviewed_omp_roles(&data["roles"]),
        }
    }

    pub(super) fn add_commands(&self, commands: &mut Vec<Value>) {
        if self.paused.is_some() {
            commands.push(json!({"name":"pause","kind":"command","argumentHint":"",
                "description":"Pause new model and tool calls in this OMP session"}));
            commands.push(json!({"name":"resume","kind":"command","argumentHint":"",
                "description":"Release this session's OMP pause"}));
        }
        if self.cancel_compaction {
            commands.push(
                json!({"name":"compact-cancel","kind":"command","argumentHint":"",
                "description":"Cancel the compaction queued for the next OMP prompt"}),
            );
        }
    }

    pub(super) fn add_features(&self, features: &mut Vec<Value>) {
        for (id, label, icon, enabled) in [
            ("precise_mode", "Precise", "crosshair", self.precise),
            (
                "text_tool_calls",
                "Text tool calls",
                "settings-2",
                self.text_tool_calls,
            ),
            (
                "wait_watchdog",
                "Quiet job alerts",
                "activity",
                self.watchdog,
            ),
        ] {
            if let Some(value) = enabled {
                features
                    .push(json!({"type":"toggle","id":id,"label":label,"icon":icon,"value":value}));
            }
        }
    }

    pub(super) fn add_info(&self, info: &mut Value) {
        if let Some(paused) = self.paused {
            info["extra"]["ompPaused"] = json!(paused);
        }
        if let Some(threshold) = self.paste_threshold {
            info["extra"]["ompPasteAutoFileThreshold"] = json!(threshold);
        }
        if let Some(preset) = &self.preset {
            info["extra"]["ompModelPreset"] = json!(preset);
        }
        // Only consumed inside the daemon; not part of the public extra map.
        if self.roles.is_object() {
            info["_ompRoles"] = self.roles.clone();
        }
    }
}

pub(in crate::providers::pi_omp) const COMMANDS: &[(&str, &str, &str)] = &[
    ("login", "List OMP OAuth providers or log in", "[provider]"),
    (
        "logout",
        "List or remove stored OMP credentials",
        "[provider] [account number]",
    ),
    (
        "queue",
        "Inspect or change the OMP message queue",
        "[remove <n>|promote <n>|mode <steering|follow-up> <all|one>]",
    ),
    (
        "btw",
        "Ask a side question without steering the main agent",
        "<question>",
    ),
    (
        "btw-reply",
        "Continue the last side question or a specific topic",
        "[@topic] <question>",
    ),
    (
        "btw-history",
        "List side questions or read a topic",
        "[@topic]",
    ),
    ("btw-stop", "Cancel only the running side question", ""),
    ("retry-stop", "Stop the pending OMP retry", ""),
    (
        "autoretry",
        "Show or set the OMP session's retry override",
        "[on|off]",
    ),
    ("subagents", "List native OMP subagents", ""),
    (
        "subagent-steer",
        "Send guidance to a native OMP subagent",
        "<id> <message>",
    ),
    ("subagent-cancel", "Cancel a native OMP subagent", "<id>"),
    (
        "bash",
        "Run a shell command and include the result in OMP context",
        "<command>",
    ),
    ("bash-stop", "Cancel OMP shell execution", ""),
    ("next-model", "Cycle to the next native OMP model", ""),
    (
        "next-thinking",
        "Cycle through the model's native OMP thinking levels",
        "",
    ),
    (
        "handoff",
        "Hand off with an OMP summary, or save a brief without a model call",
        "[--local | instructions]",
    ),
    (
        "clear",
        "Clear the conversation context in place, keeping the session",
        "",
    ),
    (
        "fork",
        "Fork the native conversation into a new Passession agent",
        "[entry id]",
    ),
];

pub(super) fn slash(text: &str) -> Option<(&str, &str)> {
    let text = text.trim().strip_prefix('/')?;
    let (name, args) = text
        .split_once(|c: char| c.is_whitespace() || c == ':')
        .unwrap_or((text, ""));
    Some((name, args.trim()))
}

pub(super) fn operator_slash(prompt: &Value) -> Option<(&str, &str)> {
    slash(crate::providers::prompt::operator_text(prompt)?)
}

pub(super) fn standalone(prompt: &Value) -> bool {
    prompt.is_string()
        || (prompt.as_array().is_some_and(|blocks| blocks.len() == 1)
            && crate::providers::prompt::operator_text(prompt).is_some())
}

pub(in crate::providers::pi_omp) fn reload_name(name: &str) -> Option<&'static str> {
    ["reload", "refresh", "reload-plugins"]
        .into_iter()
        .find(|candidate| name.eq_ignore_ascii_case(candidate))
}

pub(super) struct Reload {
    name: &'static str,
    tree: bool,
    keep: bool,
}

impl Reload {
    pub(super) fn parse(name: &str, args: &str) -> Option<Result<Self>> {
        let name = reload_name(name)?;
        let mut reload = Self {
            name,
            tree: false,
            keep: name == "reload-plugins",
        };
        for word in args.split_whitespace() {
            if name == "reload-plugins" {
                return Some(Err(anyhow!("Usage: /reload-plugins")));
            } else if word.eq_ignore_ascii_case("tree") {
                reload.tree = true;
            } else if word.eq_ignore_ascii_case("keep") {
                reload.keep = true;
            } else {
                return Some(Err(anyhow!("Usage: /reload [tree] [keep]")));
            }
        }
        Some(Ok(reload))
    }

    pub(super) async fn message(&self, runtime: &Transport) -> Result<&'static str> {
        // 19.7.1 advertises `refresh` as an alias, not a command. Never
        // translate `keep` or `tree` to a legacy command that ignores them.
        let name = Inner::require_omp_builtin(runtime, self.name).await?;
        Ok(match (name, self.tree, self.keep) {
            ("reload", true, true) => "/reload tree keep",
            ("reload", true, false) => "/reload tree",
            ("reload", false, true) => "/reload keep",
            ("reload", false, false) => "/reload",
            ("reload-plugins", _, _) => "/reload-plugins",
            ("refresh", false, false) => "/refresh",
            _ => bail!("This OMP version supports /refresh without arguments only."),
        })
    }
}

pub(in crate::providers::pi_omp) fn identity_block(name: &str, args: &str) -> Option<&'static str> {
    match name.to_ascii_lowercase().as_str() {
        "resume" if args.is_empty() => None,
        "resume" | "new" | "delete" | "branch" | "rewind" | "tree" => Some(
            "This OMP command can replace the conversation behind this agent. Open or import another Passession agent instead.",
        ),
        "move" | "cd" | "wt" | "worktree" => Some(
            "This OMP command would move the session outside this agent's working directory. Open a Passession agent in the target folder or worktree instead.",
        ),
        "kiro-login" => Some(
            "Sign in privately in Settings → Providers on a direct owner connection, or use /kiro-login in standalone OMP. Shared sessions cannot handle device codes.",
        ),
        "fresh" => Some(
            "OMP /fresh changes the native session identity behind this agent. Use a new Passession agent instead.",
        ),
        "session" => {
            let verb = args.split_whitespace().next().unwrap_or("");
            (!matches!(verb, "" | "info" | "pin")).then_some(
                "Use /session info or the Account picker. Replacing or deleting the native OMP session here is unsafe.",
            )
        }
        name if name.starts_with("psess-account-") || name.starts_with("psess-catalog-") => {
            Some("This is an internal Passession command.")
        }
        _ => None,
    }
}

// Reserve the flag even when mixed with instructions. Passing those through
// as a normal handoff would call a model and replace the conversation context.
fn local_handoff(name: &str, args: &str) -> bool {
    name.eq_ignore_ascii_case("handoff")
        && args.split_whitespace().any(|word| {
            let flag = word.split_once('=').map_or(word, |(flag, _)| flag);
            flag.eq_ignore_ascii_case("--local")
        })
}

pub(super) fn todo_edit(name: &str, args: &str) -> bool {
    name.eq_ignore_ascii_case("todo")
        && args
            .split_whitespace()
            .next()
            .is_some_and(|verb| verb.eq_ignore_ascii_case("edit"))
}

pub(super) fn side_command(name: &str, args: &str) -> bool {
    local_handoff(name, args)
        || [
            "btw",
            "btw-reply",
            "btw-history",
            "btw-stop",
            "pause",
            "resume",
        ]
        .iter()
        .any(|cmd| name.eq_ignore_ascii_case(cmd))
}

pub(super) fn is_control(name: &str, args: &str) -> bool {
    identity_block(name, args).is_some()
        || matches!(name, "compact-cancel" | "pause" | "resume")
        || COMMANDS.iter().any(|(command, _, _)| *command == name)
        || todo_edit(name, args)
}

pub(super) fn running_builtin<'a>(catalog: &'a Value, name: &str, args: &str) -> Result<&'a str> {
    let canonical = rows(catalog, "commands")?.iter().find_map(|entry| {
        let canonical = entry["name"].as_str()?;
        (entry["source"] == "builtin"
            && (canonical.eq_ignore_ascii_case(name)
                || entry["aliases"].as_array().is_some_and(|aliases| {
                    aliases.iter().filter_map(Value::as_str).any(|alias| alias.eq_ignore_ascii_case(name))
                }))).then_some(canonical)
    }).with_context(|| format!("OMP did not advertise /{name} as a built-in command. Wait for the current turn to finish."))?;
    // Resolve aliases before applying the same identity and host-control
    // restrictions as the operator's spelling.
    if let Some(reason) = identity_block(canonical, args) {
        bail!("{reason}");
    }
    ensure!(
        !is_control(canonical, args)
            && reload_name(canonical).is_none()
            && !matches!(canonical, "compact" | "autocompact" | "steer" | "follow-up"),
        "Use the standalone /{canonical} control."
    );
    Ok(canonical)
}

pub(super) fn refresh_after_command(name: &str, args: &str) -> bool {
    matches!(
        name,
        "kiro-accounts"
            | "kiro-profile"
            | "kiro-profiles"
            | "kiro-model"
            | "kiro-models"
            | "plan"
            | "advisor"
            | "extended-context"
            | "computer"
            | "fast"
    ) || name == "session" && args.split_whitespace().next() == Some("pin")
}

fn rows<'a>(result: &'a Value, key: &str) -> Result<&'a [Value]> {
    result[key]
        .as_array()
        .map(Vec::as_slice)
        .ok_or_else(|| anyhow!("OMP did not report {key}"))
}

fn label(row: &Value, key: &str) -> String {
    row[key]
        .as_str()
        .unwrap_or("unknown")
        .replace(['\r', '\n'], " ")
}

fn take_usage_analytics(snapshot: Value) -> Option<Value> {
    let total = snapshot["totalTokens"].as_u64()?;
    let models = snapshot["models"]
        .as_array()?
        .iter()
        .take(12)
        .filter_map(|row| {
            let name = row["model"].as_str()?;
            let tokens = row["tokens"].as_u64()?;
            (name.len() <= 1024 && tokens <= total)
                .then(|| json!({"model":name.replace(char::is_control, " "), "tokens":tokens}))
        })
        .collect::<Vec<_>>();
    Some(
        json!({"active":snapshot["active"].as_i64(),"models":models,"totalTokens":total,
        "partial":snapshot["partial"] == true,"forked":snapshot["forked"] == true}),
    )
}

fn account_feature(provider: &str, snapshot: &Value) -> Option<Value> {
    let mut options = vec![json!({"id":"automatic","label":"Automatic"})];
    let mut selected = None;
    for account in snapshot["accounts"].as_array()? {
        let (Some(id), Some(label)) = (account["id"].as_u64(), account["label"].as_str()) else {
            continue;
        };
        let option = format!("{provider}/{id}");
        if snapshot["explicit"] == id {
            selected = Some(option.clone());
        }
        options.push(json!({"id":option,"label":label}));
    }
    (options.len() > 1).then(|| json!({"type":"select","id":"oauth_account","label":"Account","description":"Choose the OMP OAuth account for this session and provider.","value":selected.as_deref().unwrap_or("automatic"),"options":options}))
}

impl State {
    fn apply_startup_account(&mut self, mut reply: Value) -> bool {
        let Some(provider) = reply["provider"].as_str() else {
            return false;
        };
        if self.dead
            || !self.account_command_available
            || self.native["sessionId"] != reply["sessionId"]
            || self.native["model"]["provider"] != provider
        {
            return false;
        }
        let provider = provider.to_owned();
        if self.usage_analytics.is_none()
            && let Some(analytics) = reply
                .pointer_mut("/result/usage")
                .and_then(|snapshot| take_usage_analytics(snapshot.take()))
            && let Some(id) = self.native["sessionId"].as_str()
        {
            self.usage_analytics = Some((provider.clone(), id.to_owned(), analytics));
        }
        let Some(feature) = account_feature(&provider, &reply["result"]) else {
            return false;
        };
        self.account = Some((provider, feature));
        self.update_features();
        true
    }
}

impl Inner {
    pub(super) async fn prepare_omp_pastes(&self, mut prompt: Value) -> Result<Value> {
        use super::super::prompt::{is_paste, save_paste};

        if self.spec.family != "omp" || !prompt.as_array().is_some_and(|a| a.iter().any(is_paste)) {
            return Ok(prompt);
        }
        let session = {
            let state = self.state.lock().unwrap();
            ensure!(
                state.account_command_available && state.controls.paste_threshold.is_some(),
                "This OMP session cannot save pasted files."
            );
            state.native["sessionId"].clone()
        };
        let command = self
            .account_command()
            .context("OMP extension is unavailable")?;
        let reply = self
            .extension(&command, json!({"sessionId":session, "pasteRoot":true}))
            .await?;
        let root = reply["result"]
            .as_str()
            .map(Path::new)
            .filter(|dir| dir.is_absolute())
            .context("OMP did not return its local:// directory")?
            .to_owned();
        let home = self.context.home.clone();
        tokio::task::spawn_blocking(move || {
            for block in prompt
                .as_array_mut()
                .unwrap()
                .iter_mut()
                .filter(|b| is_paste(b))
            {
                let reference = save_paste(&home, &root, block)
                    .context("Could not save the pasted text to OMP's local:// directory")?;
                *block = json!({"type":"text","mimeType":"text/plain","text":reference});
            }
            Ok(prompt)
        })
        .await?
    }

    pub(super) fn account_command(&self) -> Option<String> {
        self.assets
            .lock()
            .unwrap()
            .as_ref()?
            .account_command
            .clone()
    }

    pub(super) fn record_omp_commands(&self, commands: &[Value]) {
        self.store_commands(&mut self.state.lock().unwrap(), commands);
    }

    fn store_commands(&self, state: &mut State, commands: &[Value]) {
        let account_command = self.account_command();
        let advertised = |name: Option<&str>| {
            name.is_some_and(|name| {
                commands
                    .iter()
                    .any(|c| c["source"] == "extension" && c["name"] == name)
            })
        };
        state.account_command_available = advertised(account_command.as_deref());
        state.catalog_command_available = advertised(self.catalog_command.as_deref());
        state.commands = Some(catalog::commands(commands, true));
    }

    /// Only a command picker or a missing model in a manual catalog needs the
    /// full list. Never replace an intervening native update or a new runtime.
    pub(super) async fn load_omp_commands(
        &self,
        timeout: Option<std::time::Duration>,
    ) -> Result<()> {
        let generation = self.generation.load(Ordering::Acquire);
        if self.state.lock().unwrap().commands.is_some() {
            return Ok(());
        }
        let runtime = self.runtime()?;
        let request = json!({"type":"get_available_commands"});
        let result = match timeout {
            Some(timeout) => {
                runtime
                    .request_with_timeout(request, Some(timeout))
                    .await?
                    .1
            }
            None => runtime.request(request).await?,
        };
        let mut state = self.state.lock().unwrap();
        ensure!(
            self.generation.load(Ordering::Acquire) == generation && !state.dead,
            "OMP session changed"
        );
        if state.commands.is_none() {
            self.store_commands(&mut state, rows(&result, "commands")?);
        }
        Ok(())
    }

    pub(super) fn install_omp_bridge(self: &Arc<Self>, runtime: &Transport, generation: u64) {
        let mut state = self.state.lock().unwrap();
        state.initializing_omp = false;
        let Some(mut startup) = runtime.take_omp_startup() else {
            return;
        };
        if state.dead || state.native["sessionId"] != startup.controls["sessionId"] {
            return;
        }
        if state.commands.is_none() {
            state.account_command_available = true;
        }
        if !state.account_command_available {
            return;
        }
        state.controls = SessionControls::from_reply(&startup.controls);
        state.update_features();
        if let Ok(reply) = startup.account.try_recv() {
            state.apply_startup_account(reply);
            return;
        }

        // A slow credential reload owns neither the operation gate nor a
        // prompt. A later explicit refresh or handoff drops the pending read.
        let cancel = self.context.cancel.child_token();
        state.pending_account = Some(cancel.clone().drop_guard());
        let weak = Arc::downgrade(self);
        tokio::spawn(async move {
            let reply = tokio::select! {
                _ = cancel.cancelled() => return,
                result = startup.account => result,
            };
            let (Ok(reply), Some(inner)) = (reply, weak.upgrade()) else {
                return;
            };
            let _gate = tokio::select! {
                _ = cancel.cancelled() => return,
                gate = inner.operation.lock() => gate,
            };
            let event = {
                let mut state = inner.state.lock().unwrap();
                if cancel.is_cancelled()
                    || inner.closed.load(Ordering::Acquire)
                    || inner.generation.load(Ordering::Acquire) != generation
                {
                    return;
                }
                state.pending_account = None;
                if !state.apply_startup_account(reply) {
                    return;
                }
                json!({"type":"model_changed","provider":inner.spec.id,
                    "runtimeInfo":state.info(&inner.spec.id)})
            };
            if let Err(error) = inner.emit(event).await {
                tracing::debug!(%error, "Could not publish OMP account picker");
            }
        });
    }

    pub(super) async fn refresh_usage_analytics(&self, epoch: u64) {
        // This query uses the native extension channel, so an in-flight
        // control or a newer turn owns it first.
        let Ok(_gate) = self.operation.try_lock() else {
            return;
        };
        let target = {
            let state = self.state.lock().unwrap();
            if !state.account_command_available
                || state.prompt_epoch != epoch
                || state.active.is_some()
            {
                return;
            }
            state.native["model"]["provider"]
                .as_str()
                .zip(state.native["sessionId"].as_str())
                .map(|(provider, session)| (provider.to_owned(), session.to_owned()))
        };
        let Some(((provider, session), command)) = target.zip(self.account_command()) else {
            return;
        };
        let analytics = self
            .extension(
                &command,
                json!({"provider":provider,"sessionId":session,"readUsage":true}),
            )
            .await
            .ok()
            .and_then(|mut reply| take_usage_analytics(reply["result"].take()));
        let mut state = self.state.lock().unwrap();
        if state.prompt_epoch == epoch
            && state.native["sessionId"] == session
            && state.native["model"]["provider"] == provider
        {
            state.usage_analytics = analytics.map(|analytics| (provider, session, analytics));
        }
    }

    // Only called under the session's operation gate.
    async fn refresh_account(&self, selection: Option<&Value>) -> Result<()> {
        let context = {
            let mut state = self.state.lock().unwrap();
            state.pending_account = None;
            if state.account_command_available {
                state.native["model"]["provider"]
                    .as_str()
                    .zip(state.native["sessionId"].as_str())
                    .map(|(provider, id)| (provider.to_owned(), id.to_owned()))
            } else {
                None
            }
        };
        let Some(((provider, session_id), command)) = context.zip(self.account_command()) else {
            if selection.is_some() {
                bail!("Native OAuth account selection is unavailable for this OMP session");
            }
            let mut state = self.state.lock().unwrap();
            state.account = None;
            state.controls = Default::default();
            state.usage_analytics = None;
            state.update_features();
            return Ok(());
        };
        let mut payload = json!({"provider":provider,"sessionId":session_id});
        if let Some(selection) = selection {
            payload["credentialId"] = if selection == "automatic" {
                Value::Null
            } else {
                let (selected_provider, id) = selection
                    .as_str()
                    .and_then(|s| s.rsplit_once('/'))
                    .context("Invalid OMP account option")?;
                ensure!(
                    selected_provider == provider,
                    "The current OMP provider has changed; choose an account again"
                );
                json!(id.parse::<u64>().context("Invalid OMP credential number")?)
            };
        }
        let mut result = self.extension(&command, payload).await?;
        let feature = account_feature(&provider, &result["result"]);
        let analytics = result
            .pointer_mut("/result/usage")
            .and_then(|snapshot| take_usage_analytics(snapshot.take()));
        if let Some(selection) = selection {
            ensure!(
                feature
                    .as_ref()
                    .is_some_and(|feature| feature["value"] == *selection),
                "OMP did not retain the requested account selection"
            );
        }
        let mut state = self.state.lock().unwrap();
        if state.native["sessionId"] == session_id && state.native["model"]["provider"] == provider
        {
            state.usage_analytics =
                analytics.map(|analytics| (provider.clone(), session_id, analytics));
            state.account = feature.map(|value| (provider, value));
            state.controls = SessionControls::from_reply(&result);
            state.update_features();
        }
        Ok(())
    }

    // Called under the operation gate, including after Stop has unwound the
    // parked loops. Aborting a run does not release OMP's process-wide pause.
    pub(super) async fn release_omp_pause(&self) -> Result<()> {
        if self.state.lock().unwrap().controls.paused == Some(true) {
            self.set_omp_pause(false).await?;
        }
        Ok(())
    }

    async fn set_omp_pause(&self, pause: bool) -> Result<&'static str> {
        let session = {
            let state = self.state.lock().unwrap();
            ensure!(
                state.account_command_available && state.controls.paused.is_some(),
                "This OMP session does not support pause and resume"
            );
            state.native["sessionId"].clone()
        };
        let command = self
            .account_command()
            .context("OMP extension is unavailable")?;
        let reply = self
            .extension(&command, json!({"sessionId":session,"pause":pause}))
            .await?;
        let result = &reply["result"];
        let changed = result["changed"]
            .as_bool()
            .context("Missing OMP pause result")?;
        let event = {
            let mut state = self.state.lock().unwrap();
            ensure!(
                state.native["sessionId"] == session && result["paused"] == pause,
                "OMP did not confirm the requested pause state"
            );
            (state.controls.paused.replace(pause) != Some(pause)).then(|| {
                json!({"type":"model_changed","provider":self.spec.id,"runtimeInfo":state.info(&self.spec.id)})
            })
        };
        if let Some(event) = event {
            self.emit(event).await?;
        }
        Ok(match (pause, changed) {
            (true, true) => {
                "OMP paused new model and tool calls in this session. In-flight work can finish. Use /resume to continue."
            }
            (true, false) => "OMP is already paused. Use /resume to continue.",
            (false, _) if result["held"] == true => {
                "User pause cleared. OMP is still holding new calls."
            }
            (false, true) => "OMP resumed this session.",
            (false, false) => "OMP is not paused.",
        })
    }

    pub(super) async fn set_session_control(&self, name: &str, value: &Value) -> Result<()> {
        let enabled = value
            .as_bool()
            .context("OMP session toggles require a boolean")?;
        let _gate = self.lock_operation().await?;
        let native = self.refresh().await?;
        self.require_idle(&native, "changing OMP session controls")?;
        let command = self
            .account_command()
            .context("OMP session controls unavailable")?;
        {
            let state = self.state.lock().unwrap();
            ensure!(
                state.account_command_available && state.features.iter().any(|f| f["id"] == name),
                "This OMP session does not offer that control"
            );
        }
        let result = self
            .extension(
                &command,
                json!({
                    "sessionId": native["sessionId"], "control":name, "enabled":enabled
                }),
            )
            .await?;
        let mut state = self.state.lock().unwrap();
        ensure!(
            state.native["sessionId"] == native["sessionId"] && result["controls"][name] == enabled,
            "OMP did not confirm the requested session setting"
        );
        state.controls = SessionControls::from_reply(&result);
        state.config["featureValues"][name] = json!(enabled);
        state.update_features();
        Ok(())
    }

    pub(super) async fn set_oauth_account(&self, value: &Value) -> Result<()> {
        let _gate = self.lock_operation().await?;
        let native = self.refresh().await?;
        self.require_idle(&native, "changing accounts")?;
        {
            let state = self.state.lock().unwrap();
            ensure!(
                state
                    .features
                    .iter()
                    .any(|feature| feature["id"] == "oauth_account"
                        && feature["options"].as_array().is_some_and(|options| options
                            .iter()
                            .any(|option| option["id"] == *value))),
                "That OMP account option is no longer available"
            );
        }
        self.refresh_account(Some(value)).await
    }

    // Called under the operation gate. A probe can see rows written by another process;
    // only an opted-in extension can import them into this running OMP catalog.
    pub(super) async fn sync_manual_model_catalog(&self, provider: &str, model_id: &str) -> bool {
        let Some(command) = self.catalog_command.as_deref() else {
            return false;
        };
        if self
            .load_omp_commands(Some(std::time::Duration::from_secs(3)))
            .await
            .is_err()
            || !self.state.lock().unwrap().catalog_command_available
        {
            return false;
        }
        let Ok(native) = self.refresh().await else {
            return false;
        };
        if self.require_idle(&native, "refreshing models").is_err() {
            return false;
        }
        self.extension(command, json!({"provider":provider,"modelId":model_id}))
            .await
            .is_ok_and(|reply| reply["result"]["refreshed"] == true)
    }

    pub(super) async fn refresh_control_state(&self) -> Result<Value> {
        let native = self.refresh().await?;
        self.publish_control_state(&native).await?;
        Ok(native)
    }

    pub(super) async fn publish_control_state(&self, native: &Value) -> Result<()> {
        if self.require_idle(native, "refreshing accounts").is_ok() {
            if let Err(error) = self.refresh_account(None).await {
                let mut state = self.state.lock().unwrap();
                state.account = None;
                state.usage_analytics = None;
                state.update_features();
                tracing::debug!(%error, "OMP account picker unavailable");
            }
        } else {
            self.state.lock().unwrap().refresh_after_prompt = true;
        }
        let event = {
            let mut state = self.state.lock().unwrap();
            let model = catalog::model_id(&state.native["model"]);
            let mut event = json!({"type":"model_changed","provider":self.spec.id,"runtimeInfo":state.info(&self.spec.id)});
            if let Some(model) = model.filter(|model| state.config["model"] != model.as_str()) {
                state.config["model"] = json!(model);
                event["model"] = state.config["model"].clone();
            }
            if state.config["thinkingOptionId"] != *thinking_selector(&state.native) {
                state.config["thinkingOptionId"] = thinking_selector(&state.native).clone();
                event["thinkingOptionId"] = state.config["thinkingOptionId"].clone();
            }
            event
        };
        self.emit(event).await
    }

    async fn refresh_models(&self, force: bool) -> Result<()> {
        let runtime = self.runtime()?;
        let result = runtime
            .request(json!({"type":"get_available_models"}))
            .await?;
        let models =
            catalog::omp_models(&runtime, &self.spec.id, rows(&result, "models")?, false).await?;
        if !force && self.state.lock().unwrap().models.as_ref() == Some(&models) {
            return Ok(());
        }
        // The registry publishes this exact workspace's discovery, including providers
        // that an extension registered only in this process.
        self.emit(json!({"type":"omp_catalog_changed","provider":self.spec.id,"models":models}))
            .await?;
        self.state.lock().unwrap().models = Some(models);
        Ok(())
    }

    pub(super) fn schedule_control_refresh(self: &Arc<Self>, generation: u64, models: bool) {
        // Startup command/config notifications are covered by the verified
        // get_state and bridge announcement. Don't queue a redundant slash
        // command ahead of the first real prompt.
        if self.state.lock().unwrap().initializing_omp {
            return;
        }
        let inner = self.clone();
        tokio::spawn(async move {
            let Ok(_gate) = inner.lock_operation().await else {
                return;
            };
            if inner.generation.load(Ordering::Acquire) != generation
                || inner.closed.load(Ordering::Acquire)
                || inner.state.lock().unwrap().native["sessionId"].is_null()
            {
                return;
            }
            if let Err(error) = inner.refresh_control_state().await {
                tracing::debug!(%error, "Could not refresh OMP session controls");
            }
            if models && let Err(error) = inner.refresh_models(false).await {
                tracing::debug!(%error, "Could not refresh OMP models");
            }
        });
    }

    fn require_no_long_control(&self) -> Result<()> {
        ensure!(
            !self.login_active.load(Ordering::Acquire) && !self.bash_active.load(Ordering::Acquire),
            "Wait for the current OMP login or shell command to end"
        );
        Ok(())
    }

    pub(super) fn require_idle(&self, native: &Value, action: &str) -> Result<()> {
        self.require_no_long_control()?;
        ensure!(
            self.state.lock().unwrap().active.is_none()
                && native["isStreaming"] != true
                && native["isCompacting"] != true,
            "Wait for the current OMP turn to end before {action}"
        );
        Ok(())
    }

    async fn after_authentication(&self) -> Result<()> {
        let (state, models) = tokio::join!(self.refresh_control_state(), self.refresh_models(true));
        state?;
        models
    }
}

/// The runtime must not be reconfigured or reaped while one of these controls
/// awaits the operator. Unlike the operation gate, this does not block responses.
struct LongControl<'a>(&'a std::sync::atomic::AtomicBool);

impl Drop for LongControl<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

impl Session {
    // COMPAT(ompLocalHandoff): added in v0.13.81, remove after 2027-06-19 once the OMP floor is 19.8.3.
    // That release introduced both this state bit and the local RPC. Earlier
    // runtimes silently ignore `local` and compact instead.
    fn has_local_handoff_rpc(&self) -> bool {
        self.inner.state.lock().unwrap().native["planModeEnabled"].is_boolean()
    }

    pub(super) fn legacy_local_handoff(&self, name: &str, args: &str) -> bool {
        name.eq_ignore_ascii_case("handoff") && args == "--local" && !self.has_local_handoff_rpc()
    }

    pub(super) async fn command(&self, name: &str, args: &str) -> Result<()> {
        if let Some(reason) = identity_block(name, args) {
            bail!("{reason}");
        }
        self.inner.require_no_login()?;
        // A mode handoff can replace the runtime while a control waits for
        // the operation gate. Resolve it only after admission.
        let usage = || {
            let hint = COMMANDS
                .iter()
                .find(|(command, _, _)| *command == name)
                .map(|(_, _, hint)| *hint)
                .unwrap_or("");
            anyhow!(
                "Usage: /{}{}",
                name,
                if hint.is_empty() {
                    String::new()
                } else {
                    format!(" {hint}")
                }
            )
        };
        let mut words = [""; 5];
        let mut count = 0;
        for (index, word) in args.split_whitespace().take(words.len()).enumerate() {
            words[index] = word;
            count = index + 1;
        }
        let words = &words[..count];
        let output = match (name, words) {
            ("login", []) => {
                let providers = self
                    .inner
                    .runtime()?
                    .request(json!({"type":"get_login_providers"}))
                    .await?;
                let mut output = "OMP OAuth providers (use /login <provider>):".to_owned();
                for provider in rows(&providers, "providers")? {
                    use std::fmt::Write as _;
                    write!(
                        output,
                        "\n• {} — {}{}",
                        label(provider, "id"),
                        label(provider, "name"),
                        if provider["available"] == false {
                            " (unavailable)"
                        } else if provider["authenticated"] == true {
                            " (signed in)"
                        } else {
                            ""
                        }
                    )?;
                }
                output
            }
            ("login", [provider]) => {
                let gate = self.inner.lock_operation().await?;
                self.inner.require_no_long_control()?;
                let native = self.inner.refresh().await?;
                self.inner.require_idle(&native, "logging in")?;
                self.inner.login_active.store(true, Ordering::Release);
                let _login = LongControl(&self.inner.login_active);
                self.inner
                    .runtime()?
                    .request_admitted(
                        json!({"type":"login","providerId":provider}),
                        None,
                        Some(gate),
                    )
                    .await?;
                let _gate = self.inner.operation.lock().await;
                drop(_login);
                self.inner
                    .after_authentication()
                    .await
                    .context("Signed in, but could not refresh OMP session data")?;
                format!("Signed in to OMP provider {provider}.")
            }
            ("logout", [] | [_] | [_, _]) => {
                let _gate = self.inner.lock_operation().await?;
                let runtime = self.inner.runtime()?;
                let native = self.inner.refresh().await?;
                let provider = words
                    .first()
                    .copied()
                    .or_else(|| native["model"]["provider"].as_str())
                    .context("No current OMP provider; specify /logout <provider>")?;
                let result = runtime
                    .request(json!({"type":"get_logout_accounts","providerId":provider}))
                    .await?;
                let accounts = rows(&result, "accounts")?;
                if let Some(number) = words.get(1) {
                    self.inner.require_idle(&native, "logging out")?;
                    let id = number.parse::<u64>().map_err(|_| usage())?;
                    let account = accounts.iter().find(|account| account["credentialId"] == id)
                        .ok_or_else(|| anyhow!("No stored account #{id} for OMP provider {provider}; run /logout {provider} to list accounts"))?;
                    let removed = runtime
                        .request(json!({"type":"logout","providerId":provider,"credentialId":id}))
                        .await?;
                    self.inner
                        .after_authentication()
                        .await
                        .context("Signed out, but could not refresh OMP session data")?;
                    let mut output = format!(
                        "Signed out of OMP provider {provider}: {}.",
                        label(account, "label")
                    );
                    // OMP 19.3 revokes the credential at the provider and says when that
                    // failed; the stored credential is removed either way.
                    if let Some(error) = removed["signOutError"].as_str().filter(|e| !e.is_empty())
                    {
                        output.push_str(&format!(
                            " The provider's own sign-out failed, so the login may still be valid there: {error}"
                        ));
                    }
                    if let Some(source) = removed["remainingSource"]
                        .as_str()
                        .filter(|s| !s.is_empty())
                    {
                        output.push_str(&format!(
                            " OMP still authenticates {provider} through {source}."
                        ));
                    }
                    output
                } else if accounts.is_empty() {
                    format!("OMP has no stored credentials for {provider}.")
                } else {
                    use std::fmt::Write as _;
                    let mut output = format!(
                        "OMP credentials for {provider} (use /logout {provider} <account number>):"
                    );
                    for account in accounts {
                        if let Some(id) = account["credentialId"].as_u64() {
                            write!(
                                output,
                                "\n• #{id}: {}{}",
                                label(account, "label"),
                                if account["active"] == true {
                                    " (active)"
                                } else {
                                    ""
                                }
                            )?;
                        }
                    }
                    output
                }
            }
            ("queue", _) => {
                let _gate = self.inner.lock_operation().await?;
                let runtime = self.inner.runtime()?;
                queue_command(&self.inner, &runtime, words).await?
            }
            ("btw" | "btw-reply", [_, ..]) => {
                return self.inner.ask_btw(args, name == "btw-reply").await;
            }
            ("btw-history", [] | [_]) => self.inner.btw_history(words.first().copied()).await?,
            ("btw-stop", [] | [_]) => {
                if self.inner.stop_btw(words.first().copied()).await? {
                    return Ok(()); // The terminal record updates the side answer.
                }
                "No side question is running.".into()
            }
            ("retry-stop", []) => {
                self.inner
                    .runtime()?
                    .request(json!({"type":"abort_retry"}))
                    .await?;
                "OMP retry stop requested.".into()
            }
            ("autoretry", []) => {
                let state = self.inner.refresh().await?;
                let value = state["autoRetryEnabled"].as_bool().or(self
                    .inner
                    .state
                    .lock()
                    .unwrap()
                    .auto_retry);
                match value {
                    Some(value) => format!("OMP automatic retry is {} for this session.", on_off(value)),
                    None => "This session uses OMP's configured retry default. Use /autoretry on or /autoretry off to override it.".into(),
                }
            }
            ("autoretry", ["on" | "off"]) => {
                let _gate = self.inner.lock_operation().await?;
                let enabled = words[0] == "on";
                self.inner
                    .runtime()?
                    .request(json!({"type":"set_auto_retry","enabled":enabled}))
                    .await?;
                self.inner.state.lock().unwrap().auto_retry = Some(enabled);
                format!(
                    "OMP automatic retry is {} for this session.",
                    on_off(enabled)
                )
            }
            ("subagents", []) => {
                let result = self
                    .inner
                    .runtime()?
                    .request(json!({"type":"get_subagents"}))
                    .await?;
                let agents = rows(&result, "subagents")?;
                if agents.is_empty() {
                    "No native OMP subagents are reported for this session.".into()
                } else {
                    use std::fmt::Write as _;
                    let mut output = "OMP subagents:".to_owned();
                    for agent in agents {
                        write!(
                            output,
                            "\n• {} — {} ({})",
                            label(agent, "id"),
                            label(agent, "agent"),
                            label(agent, "status")
                        )?;
                    }
                    output
                }
            }
            ("subagent-steer", [id, _, ..]) => {
                let message = args[id.len()..].trim_start();
                self.inner
                    .runtime()?
                    .request(json!({"type":"steer_subagent","subagentId":id,"message":message}))
                    .await?;
                format!("Guidance sent to OMP subagent {id}.")
            }
            ("subagent-cancel", [id]) => {
                let result = self
                    .inner
                    .runtime()?
                    .request(json!({"type":"cancel_subagent","subagentId":id}))
                    .await?;
                ensure!(
                    result["cancelled"] == true,
                    "OMP did not cancel subagent {id}; it may no longer be running"
                );
                format!("Cancelled OMP subagent {id}.")
            }
            ("bash", [_, ..]) => {
                let gate = self.inner.lock_operation().await?;
                self.inner.require_no_long_control()?;
                self.inner.bash_active.store(true, Ordering::Release);
                let _bash = LongControl(&self.inner.bash_active);
                let (_, result) = self
                    .inner
                    .runtime()?
                    .request_admitted(json!({"type":"bash","command":args}), None, Some(gate))
                    .await?;
                let status = if result["cancelled"] == true {
                    "canceled"
                } else if result["exitCode"].as_i64().is_some_and(|code| code != 0) {
                    "failed"
                } else {
                    "completed"
                };
                let mut event = json!({"type":"timeline","provider":self.inner.spec.id,"item":{
                    "type":"tool_call","callId":format!("omp-bash-{}",uuid::Uuid::new_v4()),"name":"bash","status":status,
                    "daemonOwned":true,
                    "detail":{"type":"shell","command":args,"exitCode":result["exitCode"]},"error":null
                }});
                event["item"]["detail"]["output"] = super::super::events::bash_output(&result);
                return self.inner.emit(event).await;
            }
            ("bash-stop", []) => {
                let gate = self.inner.lock_operation().await?;
                let timeout =
                    launch::timeout(&self.inner.spec, &self.inner.state.lock().unwrap().config);
                self.inner
                    .runtime()?
                    .request_admitted(json!({"type":"abort_bash"}), Some(timeout), Some(gate))
                    .await?;
                "OMP shell stop requested.".into()
            }
            ("next-model" | "next-thinking", []) => {
                let _gate = self.inner.lock_operation().await?;
                let native = self.inner.refresh().await?;
                self.inner
                    .require_idle(&native, "cycling models or thinking levels")?;
                let rpc = if name == "next-model" {
                    "cycle_model"
                } else {
                    ensure!(
                        native["thinkingLevels"]
                            .as_array()
                            .is_none_or(|levels| levels.len() > 1),
                        "The current OMP model has no alternate thinking levels"
                    );
                    "cycle_thinking_level"
                };
                let result = self.inner.runtime()?.request(json!({"type":rpc})).await?;
                ensure!(
                    !result.is_null(),
                    "OMP did not report an available alternative"
                );
                let state = self.inner.refresh_control_state().await?;
                if name == "next-model" {
                    format!(
                        "OMP model: {}.",
                        catalog::model_id(&state["model"])
                            .context("OMP did not report the new model")?
                    )
                } else {
                    format!(
                        "OMP thinking level: {}.",
                        thinking_selector(&state)
                            .as_str()
                            .context("OMP did not report the new thinking level")?
                    )
                }
            }
            ("pause" | "resume", []) => {
                let _gate = self.inner.lock_operation().await?;
                self.inner.set_omp_pause(name == "pause").await?.into()
            }
            ("compact-cancel", []) => {
                let _gate = self.inner.lock_operation().await?;
                let native = self.inner.refresh().await?;
                self.inner
                    .require_idle(&native, "cancelling queued compaction")?;
                let supported = {
                    let state = self.inner.state.lock().unwrap();
                    state.account_command_available && state.controls.cancel_compaction
                };
                let command = self
                    .inner
                    .account_command()
                    .filter(|_| supported)
                    .context("This OMP session cannot cancel queued compaction")?;
                let reply = self
                    .inner
                    .extension(
                        &command,
                        json!({"sessionId":native["sessionId"],"cancelCompaction":true}),
                    )
                    .await?;
                match reply["result"].as_bool() {
                    Some(true) => "Cancelled the compaction queued for the next OMP prompt.".into(),
                    Some(false) => "No compaction is queued for the next OMP prompt.".into(),
                    None => bail!("OMP did not confirm whether compaction was cancelled"),
                }
            }
            ("handoff", ["--local"]) => self.save_local_handoff().await?,
            ("handoff", _) if local_handoff(name, args) => return Err(usage()),
            ("handoff", _) => return self.native_handoff(args).await,
            ("clear", []) => return self.native_clear().await,
            ("fork", [] | [_]) => return self.native_fork(words.first().copied()).await,
            ("todo", [verb, ..]) if verb.eq_ignore_ascii_case("edit") => {
                let edit = args
                    .split_once(char::is_whitespace)
                    .map_or("", |(_, rest)| rest.trim());
                self.edit_todo(edit).await?
            }
            _ => return Err(usage()),
        };
        self.inner.out_of_band_message(output).await
    }

    /// OMP's `/clear`: the model's context starts empty while the session, its settings and
    /// its transcript stay, so the conversation shown here keeps its rows above a marker.
    async fn native_clear(&self) -> Result<()> {
        let _gate = self.inner.lock_operation().await?;
        let native = self.inner.refresh().await?;
        self.inner.require_idle(&native, "clearing the context")?;
        self.inner
            .runtime()?
            .request(json!({"type":"clear_context"}))
            .await
            .context("Failed to clear the OMP context")?;
        self.inner.emit(json!({"type":"timeline","provider":self.inner.spec.id,"item":{"type":"compaction","status":"completed","trigger":"clear"}})).await?;
        let after = self
            .inner
            .refresh()
            .await
            .context("OMP cleared its context, but the session state could not be read")?;
        self.inner.publish_control_state(&after).await?;
        self.inner.poll_usage(None).await;
        Ok(())
    }

    async fn save_local_handoff(&self) -> Result<String> {
        let _gate = self.inner.lock_operation().await?;
        // A queued command may have crossed a runtime replacement.
        ensure!(
            self.has_local_handoff_rpc(),
            "This OMP runtime does not support the local handoff RPC."
        );
        let result = self
            .inner
            .runtime()?
            .request(json!({"type":"handoff","local":true}))
            .await
            .context("Failed to save the local OMP handoff")?;
        if result.is_null() {
            return Ok("No recorded task to hand off.".into());
        }
        let path = result["savedPath"]
            .as_str()
            .filter(|path| !path.trim().is_empty() && !path.contains(char::is_control))
            .context("OMP did not report a valid local handoff path")?;
        Ok(format!("Local handoff: {path}"))
    }

    async fn native_handoff(&self, instructions: &str) -> Result<()> {
        let _gate = self.inner.lock_operation().await?;
        let runtime = self.inner.runtime()?;
        {
            let mut state = self.inner.state.lock().unwrap();
            state.operator_stopped = false;
            state.live = true;
        }
        let seen = self.inner.compaction_end_count();
        let mut command = json!({"type":"handoff"});
        if !instructions.is_empty() {
            command["customInstructions"] = json!(instructions);
        }
        let result = runtime.request_with_timeout(command, None).await;
        let after = self.inner.refresh().await;
        if let Err(error) = result {
            // A compacting handoff already showed its outcome with OMP's reason.
            if !self.inner.native_compaction_settled(seen).await {
                bail!("Failed to hand off the OMP conversation: {error}");
            }
        }
        let after = after.context("OMP handed off, but the session state could not be read")?;
        self.inner.publish_control_state(&after).await?;
        self.inner.poll_usage(None).await;
        Ok(())
    }

    async fn edit_todo(&self, args: &str) -> Result<String> {
        let _gate = self.inner.lock_operation().await?;
        let mut native = self.inner.refresh().await?;
        let mut phases = native["todoPhases"].take();
        let phases_list = phases
            .as_array_mut()
            .context("This OMP runtime did not report its native todo list")?;
        if args.is_empty() {
            use std::fmt::Write as _;
            let mut listing =
                "OMP todos — rename a task with /todo edit <phase.task> <new text>:".to_owned();
            for (p, phase) in phases_list.iter().enumerate() {
                for (t, task) in rows(phase, "tasks")?.iter().enumerate() {
                    write!(
                        listing,
                        "\n{}.{} [{}] {}: {}",
                        p + 1,
                        t + 1,
                        label(task, "status"),
                        label(phase, "name"),
                        label(task, "content")
                    )?;
                }
            }
            return Ok(listing);
        }
        self.inner.require_idle(&native, "editing todos")?;
        let (address, text) = args
            .split_once(char::is_whitespace)
            .map(|(address, text)| (address, text.trim()))
            .filter(|(_, text)| !text.is_empty())
            .context("Usage: /todo edit <phase.task> <new text>")?;
        let ordinal = |n: &str| n.parse::<usize>().ok().and_then(|n| n.checked_sub(1));
        let (p, t) = address
            .split_once('.')
            .and_then(|(p, t)| ordinal(p).zip(ordinal(t)))
            .context("Use the phase.task number from /todo edit")?;
        let task = phases_list
            .get_mut(p)
            .and_then(|phase| phase["tasks"].get_mut(t))
            .filter(|task| task["content"].is_string())
            .context("That OMP todo does not exist")?;
        task["content"] = json!(text);
        let mut result = self
            .inner
            .runtime()?
            .request(json!({"type":"set_todos","phases":phases}))
            .await?;
        let phases = result["todoPhases"].take();
        ensure!(
            phases[p]["tasks"][t]["content"] == text,
            "OMP did not retain the requested todo edit"
        );
        if let Some(todo) = super::history::todo_from_phases(&phases) {
            self.inner
                .emit(json!({"type":"timeline","provider":self.inner.spec.id,"item":todo}))
                .await?;
        }
        self.inner.state.lock().unwrap().native["todoPhases"] = phases;
        Ok(format!("Updated OMP todo {address}."))
    }

    async fn native_fork(&self, entry: Option<&str>) -> Result<()> {
        let _gate = self.inner.lock_operation().await?;
        let source = self.inner.refresh().await?;
        self.inner
            .require_idle(&source, "forking the conversation")?;
        ensure!(
            source["isSettled"] == true,
            "OMP has not settled the native session. Wait for native work to finish before forking"
        );
        let original = source["sessionFile"]
            .as_str()
            .map(Path::new)
            .filter(|path| path.is_absolute())
            .context("Fork requires a persisted OMP session file")?;
        let revision = crate::providers::api::native_file_revision(original)
            .await
            .context("Could not verify the OMP source transcript")?;
        let source_id = source["sessionId"]
            .as_str()
            .context("OMP did not report its source session id")?;
        let runtime = self.inner.runtime()?;
        let lease = runtime
            .request(json!({"type":"get_session_lease","sessionIds":[source_id]}))
            .await?;
        ensure!(
            rows(&lease, "held")?.iter().any(|id| id == source_id),
            "OMP could not verify the source session lease; not opening a second writer"
        );
        let config = self.inner.state.lock().unwrap().config.clone();
        let original_name = original
            .to_str()
            .context("Invalid OMP source transcript path")?;
        let stage = tempfile::Builder::new()
            .prefix(".passession-fork-")
            .tempdir_in(original.parent().context("Invalid OMP session directory")?)?;
        let (fork, mut events) = Transport::spawn(
            launch::command(
                &self.inner.spec,
                &config,
                &self.inner.context,
                Some(launch::Source::Fork(original_name, stage.path())),
                None,
            )?,
            launch::timeout(&self.inner.spec, &config),
            self.inner.context.cancel.child_token(),
        )
        .await?;
        let drain = tokio::spawn(async move { while events.recv().await.is_some() {} });
        let result = async {
            fork.negotiate(launch::resume_timeout(&self.inner.spec, &config)).await?;
            let initial = fork.request(json!({"type":"get_state"})).await?;
            let snapshot = ForkJournal::from_state(&initial, stage.path())?;
            ensure!(snapshot.id != source_id, "OMP reused the source session id");
            ensure!(
                initial["messageCount"] == source["messageCount"],
                "The OMP session file does not match the live transcript yet; the source was not forked"
            );
            let cut = if let Some(entry) = entry {
                let response = fork.request(json!({"type":"fork","entryId":entry})).await?;
                ensure!(response["cancelled"] == false, "OMP did not complete the native fork");
                let state = fork.request(json!({"type":"get_state"})).await?;
                let cut = ForkJournal::from_state(&state, stage.path())?;
                ensure!(
                    cut.id != source_id && cut.id != snapshot.id && cut.path != snapshot.path,
                    "OMP did not create a separate entry fork"
                );
                Some(cut)
            } else {
                None
            };
            fork.finish_omp().await?;
            Ok::<_, anyhow::Error>((snapshot, cut))
        }
        .await;
        let close = fork.close().await;
        drain.abort();
        let (snapshot, cut) = result?;
        close?;
        let still_original = self.inner.refresh().await?;
        ensure!(
            still_original["sessionId"] == source_id
                && still_original["sessionFile"] == original_name
                && crate::providers::api::native_file_revision(original)
                    .await
                    .as_ref()
                    == Some(&revision),
            "The OMP source transcript changed while forking; the fork was not imported"
        );
        let file = snapshot.publish(original, source_id, cut.as_ref()).await?;
        self.inner
            .emit(json!({"type":"omp_fork_ready","provider":self.inner.spec.id,"sessionFile":file}))
            .await
    }
}

fn on_off(enabled: bool) -> &'static str {
    if enabled { "on" } else { "off" }
}

/// OMP restores unread input to the terminal editor on Escape. A remote
/// session may have many composers: never insert a draft or resend on its own.
pub(super) fn withdrawn_messages(queue: &Value) -> Option<Value> {
    use std::fmt::Write;
    let mut body = String::new();
    let mut session_message = false;
    let mut images = queue["imagesDropped"] == true;
    for key in ["steering", "followUp"] {
        for entry in queue[key].as_array().into_iter().flatten() {
            images |= entry["images"]
                .as_array()
                .is_some_and(|images| !images.is_empty());
            if let Some(text) = entry["text"].as_str().filter(|s| !s.is_empty()) {
                if text.starts_with("<psess-system") || text.starts_with("<paseo-system") {
                    session_message = true;
                } else {
                    let _ = write!(body, "\n• {text}");
                }
            }
        }
    }
    let truncated = queue["truncated"] == true;
    if body.is_empty() && !images && !session_message && !truncated {
        return None;
    }
    // Only the first line is UI copy. Keep the user's multiline text once,
    // verbatim, below the fallback heading for CLI and older clients.
    let mut message = String::from(
        "Stopped before OMP read the queued messages. Resend any you still want to use.",
    );
    if session_message {
        message.push_str(" A queued session message was withdrawn.");
    }
    if images {
        message.push_str(" Reattach any images when resending.");
    }
    if truncated {
        message.push_str(" OMP could not return all of the withdrawn messages.");
    }
    message.push_str(&body);
    Some(json!({
        "type":"notification","level":"warning","message":message,
        "metadata":{"ompQueueWithdrawal":{"images":images,"truncated":truncated,"sessionMessage":session_message}}
    }))
}

async fn queue_command(inner: &Inner, runtime: &Transport, words: &[&str]) -> Result<String> {
    if let [
        "mode",
        queue @ ("steering" | "follow-up"),
        mode @ ("all" | "one"),
    ] = words
    {
        let method = if *queue == "steering" {
            "set_steering_mode"
        } else {
            "set_follow_up_mode"
        };
        let mode = if *mode == "one" {
            "one-at-a-time"
        } else {
            "all"
        };
        runtime.request(json!({"type":method,"mode":mode})).await?;
        return Ok(format!("OMP {queue} queue delivery: {mode}."));
    }
    ensure!(
        matches!(words, [] | ["remove" | "promote", _]),
        "Usage: /queue [remove <n>|promote <n>|mode <steering|follow-up> <all|one>]"
    );
    let state = runtime.request(json!({"type":"get_state"})).await?;
    let queued = &state["queuedMessages"];
    let steering = rows(queued, "steering")?;
    let follow = rows(queued, "followUp")?;
    let claimed = queued["liveSteered"].as_u64().unwrap_or(0) as usize;
    let listing = || {
        use std::fmt::Write as _;
        let mut output = format!(
            "OMP queue (steering: {}, follow-up: {}):",
            label(&state, "steeringMode"),
            label(&state, "followUpMode")
        );
        if steering.is_empty() && follow.is_empty() {
            output.push_str(" empty");
        }
        for (i, text) in steering.iter().chain(follow).enumerate() {
            let kind = if i < claimed {
                "steering, already delivering"
            } else if i < steering.len() {
                "steering"
            } else {
                "follow-up"
            };
            let text = text.as_str().unwrap_or_default().replace('\n', " ");
            let _ = write!(output, "\n{}. [{kind}] {text}", i + 1);
        }
        output
    };
    let [action, n] = words else {
        inner.state.lock().unwrap().shown_queue = Some(queued.clone());
        return Ok(listing());
    };
    let index = n
        .parse::<usize>()
        .ok()
        .and_then(|n| n.checked_sub(1))
        .context("Queue entries are numbered starting from 1")?;
    ensure!(
        inner
            .state
            .lock()
            .unwrap()
            .shown_queue
            .as_ref()
            .is_none_or(|last| last == queued),
        "The OMP queue changed since it was listed; run /queue to refresh the entry numbers"
    );
    let (queue, contents, selected) = if index < steering.len() {
        ensure!(
            index >= claimed,
            "OMP is already delivering that steering entry"
        );
        ("steering", steering, &steering[index])
    } else {
        let selected = follow
            .get(index - steering.len())
            .context("No such OMP queue entry; run /queue to refresh the list")?;
        ("followUp", follow, selected)
    };
    if *action == "promote" && queue != "followUp" {
        bail!("Only follow-up entries can be promoted to steering");
    }
    // OMP's RPC only targets the first matching text in a queue. Refuse an
    // ambiguous edit instead of silently changing a different entry or image.
    ensure!(
        contents
            .iter()
            .filter(|message| *message == selected)
            .take(2)
            .count()
            == 1,
        "OMP cannot distinguish entries with identical text in this queue; no entry was changed"
    );
    let (rpc, key) = if *action == "remove" {
        ("remove_queued_message", "removed")
    } else {
        ("promote_queued_message", "promoted")
    };
    let mut command = json!({"type":rpc,"message":selected});
    if *action == "remove" {
        command["queue"] = json!(queue);
    }
    let result = runtime.request(command).await?;
    ensure!(
        result[key] == true,
        "That OMP queue entry is no longer editable; run /queue again"
    );
    if *action == "remove" && queue == "steering" {
        inner
            .state
            .lock()
            .unwrap()
            .mapper
            .remove_omp_steer(selected.as_str().context("Invalid OMP queue entry")?);
    }
    Ok(format!("OMP queue entry {n} {key}."))
}

#[cfg(all(test, unix))]
pub(crate) mod tests;
