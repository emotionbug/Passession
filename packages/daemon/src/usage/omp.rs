//! Usage CLI for OMP's own accounts, not the omp-kiro HTTP store.
mod analytics;
mod normalize;
pub(super) mod resets;

use super::{
    DiscoveredAccounts, UsageContext,
    common::{UsageAccount, UsageRuntime, UsageScope, hash_account_key},
};
use crate::providers::pi_omp::{config_root, lexical_path, session_profile_flag};
use anyhow::{Result, anyhow, bail};
use psess_client::process::{self, CommandOutput, CommandSpec};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    io::{self, Read},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    sync::{OnceCell, watch},
    time::Instant,
};
use tokio_util::sync::CancellationToken;

const MAX_OUTPUT: usize = 4 * 1024 * 1024;
const USAGE_TIMEOUT: Duration = Duration::from_secs(12);
const ACCOUNTS_TIMEOUT: Duration = Duration::from_secs(4);
const INVALIDATION_TIMEOUT: Duration = Duration::from_secs(6);
const BATCH_TTL: Duration = Duration::from_secs(300);
const INVALIDATION_FAILED: &str = "The OMP usage command could not refresh its cached quota.";

#[derive(Clone, Default)]
pub(super) struct Runtime(Arc<Launches>);

#[derive(Default)]
struct Launches {
    global: Vec<Arc<Launch>>,
    agents: HashMap<String, (Arc<Launch>, String)>,
    by_id: HashMap<String, Arc<Launch>>,
    selected_agent: Option<String>,
    selected_credential: Option<i64>,
    oauth_targets: HashSet<String>,
    analytics: bool,
    cache: Arc<BatchCache>,
    force: bool,
}

struct Launch {
    id: String,
    command: CommandSpec,
    present: bool,
    namespace: String,
    batch: OnceCell<Batch>,
    provider_batches: Mutex<HashMap<String, Arc<OnceCell<Batch>>>>,
}

struct Collected {
    observed_at: String,
    rows: normalize::Rows,
    inventory_error: Option<&'static str>,
    history: OnceCell<Option<analytics::History>>,
}

type Batch = Result<Arc<Collected>, &'static str>;
type Completed = Option<(Instant, Batch)>;
type Subscriber = watch::Receiver<Completed>;

#[derive(Clone, PartialEq, Eq)]
enum Refresh {
    Cached,
    Provider(String),
    All,
}

struct Slot {
    refresh: Refresh,
    receiver: Subscriber,
}

#[derive(Default)]
pub(super) struct BatchCache {
    slots: Mutex<HashMap<String, Slot>>,
}

impl BatchCache {
    async fn load(
        &self,
        launch: &Arc<Launch>,
        refresh: Refresh,
        cancel: &CancellationToken,
    ) -> Batch {
        if cancel.is_cancelled() {
            return Err("The OMP usage request was cancelled.");
        }
        let mut receiver = {
            let mut slots = self.slots.lock().unwrap();
            slots.retain(|_, slot| match &*slot.receiver.borrow() {
                Some((at, outcome)) => {
                    at.elapsed() < BATCH_TTL
                        && outcome
                            .as_ref()
                            .is_ok_and(|batch| batch.inventory_error.is_none())
                }
                None => slot.receiver.has_changed().is_ok(),
            });
            if let Some(slot) = slots.get(&launch.id).filter(|slot| {
                refresh == Refresh::Cached
                    || (slot.receiver.borrow().is_none()
                        && (slot.refresh == Refresh::All || slot.refresh == refresh))
            }) {
                slot.receiver.clone()
            } else {
                let (sender, receiver) = watch::channel(None);
                slots.insert(
                    launch.id.clone(),
                    Slot {
                        refresh: refresh.clone(),
                        receiver: receiver.clone(),
                    },
                );
                let launch = launch.clone();
                // Any subscriber can leave without cancelling another subscriber's CLI.
                tokio::spawn(async move {
                    let batch = launch.collect(&refresh, &CancellationToken::new()).await;
                    sender.send_replace(Some((Instant::now(), batch)));
                });
                receiver
            }
        };
        loop {
            if let Some((_, batch)) = &*receiver.borrow_and_update() {
                return batch.clone();
            }
            tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err("The OMP usage request was cancelled."),
                result = receiver.changed() => {
                    if result.is_err() {
                        return Err("The OMP usage batch ended without a report.");
                    }
                }
            }
        }
    }
}

impl Runtime {
    pub(super) fn new(
        context: &UsageContext,
        home: &Path,
        selected_agent: Option<&str>,
        cache: Arc<BatchCache>,
        force: bool,
    ) -> Self {
        let mut by_id = HashMap::<String, Arc<Launch>>::new();
        let mut stores = HashSet::new();
        let mut present_providers = HashSet::new();
        let global = context
            .provider_specs
            .iter()
            .filter(|spec| spec.family == "omp" && context.enabled_provider_ids.contains(&spec.id))
            .filter_map(|spec| {
                let mut env = context.env.clone();
                env.extend(spec.env.clone());
                let launch = Launch::new(&spec.command, env, home.into(), home, None);
                if !launch.present {
                    return None;
                }
                present_providers.insert(spec.id.as_str());
                stores.insert(launch.namespace.clone()).then(|| {
                    let launch = Arc::new(launch);
                    by_id.insert(launch.id.clone(), launch.clone());
                    launch
                })
            })
            .collect();
        let agents = context
            .sessions
            .iter()
            .filter(|session| {
                session["providerFamily"] == "omp" && session["_runtimeUnavailable"] != true
            })
            .filter_map(|session| {
                let agent = session["agentId"].as_str()?;
                if selected_agent.is_some_and(|id| id != agent)
                    || (selected_agent.is_none()
                        && !session["provider"]
                            .as_str()
                            .is_some_and(|id| present_providers.contains(id)))
                {
                    return None;
                }
                let provider = session["model"].as_str()?.split_once('/')?.0;
                if !native_provider(provider) {
                    return None;
                }
                // These are the live session's command prefix, cwd and environment,
                // not the current provider registry's configuration.
                let command = serde_json::from_value::<Vec<String>>(session["command"].clone())
                    .ok()
                    .filter(|argv| !argv.is_empty())?;
                let env = session["env"]
                    .as_object()?
                    .iter()
                    .filter_map(|(key, value)| Some((key.clone(), value.as_str()?.to_owned())))
                    .collect();
                let cwd = PathBuf::from(session["cwd"].as_str()?);
                let launch = Launch::new(&command, env, cwd, home, session["sessionFile"].as_str());
                if selected_agent.is_none() && !launch.present {
                    return None;
                }
                let launch = by_id
                    .entry(launch.id.clone())
                    .or_insert_with(|| Arc::new(launch))
                    .clone();
                Some((agent.to_owned(), (launch, provider.to_owned())))
            })
            .collect();
        let session = selected_agent.and_then(|id| {
            context
                .sessions
                .iter()
                .find(|session| session["agentId"] == id)
        });
        let selected_credential =
            session.and_then(|session| session["activeUsageCredential"].as_i64());
        let oauth_targets = session
            .and_then(|session| session["oauthTargets"].as_array())
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect();
        Self(Arc::new(Launches {
            global,
            agents,
            by_id,
            selected_agent: selected_agent.map(str::to_owned),
            selected_credential,
            oauth_targets,
            analytics: false,
            cache,
            force,
        }))
    }

    pub(super) fn enable_analytics(&mut self) {
        Arc::get_mut(&mut self.0)
            .expect("usage runtime not shared yet")
            .analytics = true;
    }

    pub(super) fn has_scoped_launch(&self) -> bool {
        self.0
            .selected_agent
            .as_ref()
            .is_some_and(|id| self.0.agents.contains_key(id))
    }

    async fn rows(
        &self,
        launch: &Arc<Launch>,
        cancel: &CancellationToken,
    ) -> Result<Arc<Collected>> {
        launch
            .batch
            .get_or_init(|| {
                let refresh = if !self.0.force {
                    Refresh::Cached
                } else if let Some((_, provider)) = self
                    .0
                    .selected_agent
                    .as_ref()
                    .and_then(|id| self.0.agents.get(id))
                {
                    Refresh::Provider(provider.clone())
                } else {
                    Refresh::All
                };
                self.0.cache.load(launch, refresh, cancel)
            })
            .await
            .clone()
            .map_err(|message| anyhow!(message))
    }

    pub(super) fn visible_global_login(&self, input: &Value) -> bool {
        input["launchId"]
            .as_str()
            .and_then(|id| self.0.by_id.get(id))
            .is_some_and(|launch| {
                self.0
                    .global
                    .iter()
                    .all(|global| global.namespace != launch.namespace || global.id == launch.id)
            })
    }
}

fn native_provider(provider: &str) -> bool {
    !provider.is_empty()
        && !provider.starts_with("kiro-")
        && provider
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
}

fn command_args(prefix: &[String]) -> (Vec<String>, Option<&str>, Option<&str>) {
    let mut args = Vec::with_capacity(prefix.len() + 2);
    let mut explicit_profile = None;
    let mut resume = None;
    let mut subcommand = true;
    let mut prefix = prefix.iter().map(String::as_str).peekable();
    while let Some(arg) = prefix.next() {
        let (flag, inline) = arg
            .split_once('=')
            .map_or((arg, None), |(k, v)| (k, Some(v)));
        match flag {
            "launch" if subcommand && inline.is_none() => subcommand = false,
            "--profile" => {
                args.push(arg.to_owned());
                explicit_profile = inline.or_else(|| {
                    let value = prefix.next()?;
                    args.push(value.to_owned());
                    Some(value)
                });
            }
            "--mode" if matches!(inline, Some("rpc" | "rpc-ui")) => {}
            "--mode"
                if inline.is_none()
                    && prefix
                        .peek()
                        .is_some_and(|mode| matches!(*mode, "rpc" | "rpc-ui")) =>
            {
                prefix.next();
            }
            "--session" | "--resume" | "-r" | "--restore" => {
                // These options belong to a session launch. In particular, a
                // bare --resume would consume "usage" as its optional value.
                let value = match inline {
                    Some("") => continue,
                    Some(value) => Some(value),
                    None if prefix
                        .peek()
                        .is_some_and(|value| !value.is_empty() && !value.starts_with('-')) =>
                    {
                        prefix.next()
                    }
                    None => None,
                };
                if value.is_some() || flag != "--restore" {
                    resume = value;
                }
            }
            "--system-prompt" | "--append-system-prompt" | "--system-prompt-template"
                if inline.is_none() =>
            {
                subcommand = false;
                args.push(arg.to_owned());
                args.extend(prefix.next().map(str::to_owned));
            }
            "--" if inline.is_none() => {
                args.push(arg.to_owned());
                args.extend(prefix.map(str::to_owned));
                break;
            }
            _ => {
                subcommand = false;
                args.push(arg.to_owned());
            }
        }
    }
    (args, explicit_profile, resume)
}

fn profile_name(value: &str) -> Option<&str> {
    let name = value.trim();
    (!matches!(name, "" | "default")).then_some(name)
}

/// OMP's CLI profile flag takes precedence over OMP_PROFILE, then PI_PROFILE.
fn store_namespace(
    explicit_profile: Option<&str>,
    env: &BTreeMap<String, String>,
    cwd: &Path,
    home: &Path,
) -> String {
    let value = |key: &str| {
        env.get(key)
            .map(String::as_str)
            .filter(|value| !value.is_empty())
    };
    let profile = explicit_profile
        .or_else(|| {
            env.get("OMP_PROFILE")
                .or_else(|| env.get("PI_PROFILE"))
                .map(String::as_str)
        })
        .and_then(profile_name);
    let base = config_root(env, cwd, home);
    let profile_root = |base: &Path, profile: Option<&str>| {
        profile.map_or_else(
            || base.to_owned(),
            |profile| base.join("profiles").join(profile),
        )
    };
    let default_agent = profile_root(&base, profile).join("agent");
    let inherited_profile_dir = value("OMP_PROFILE")
        .and_then(profile_name)
        .or_else(|| value("PI_PROFILE").and_then(profile_name))
        .map(|profile| profile_root(&base, Some(profile)).join("agent"));
    let override_dir = value("PI_CODING_AGENT_DIR")
        .filter(|path| Some(Path::new(path)) != inherited_profile_dir.as_deref())
        .map(|path| lexical_path(&cwd.join(path)));
    let mut agent = if profile.is_none() {
        override_dir.unwrap_or_else(|| default_agent.clone())
    } else {
        default_agent.clone()
    };
    let broker = broker_namespace(env, cwd, &agent, &profile_root(&base, profile));
    // OMP redirects default agent storage only after the XDG root has been created.
    if cfg!(any(target_os = "linux", target_os = "macos"))
        && agent == default_agent
        && let Some(data) = value("XDG_DATA_HOME")
    {
        let xdg = profile_root(&lexical_path(&cwd.join(data).join("omp")), profile);
        if xdg.exists() {
            agent = xdg;
        }
    }
    let db = agent.join("agent.db");
    let path = db
        .canonicalize()
        .unwrap_or_else(|_| agent.canonicalize().unwrap_or(agent).join("agent.db"));
    // With a broker OMP still reads device-bound and otherwise unserved logins
    // from the profile's local DB. The remote endpoint alone is not a store.
    match broker {
        Some(broker) => hash_account_key(&json!(["hybrid", path, broker]).to_string()),
        None => hash_account_key(&json!(["local", path]).to_string()),
    }
}

fn broker_namespace(
    env: &BTreeMap<String, String>,
    cwd: &Path,
    agent: &Path,
    profile_root: &Path,
) -> Option<String> {
    let value = |name: &str| env.get(name).map(String::as_str).filter(|v| !v.is_empty());
    let url_env = value("OMP_AUTH_BROKER_URL");
    let token_env = value("OMP_AUTH_BROKER_TOKEN");
    let config = if url_env.is_none() || token_env.is_none() {
        ["config.yml", "config.yaml"]
            .into_iter()
            .find_map(|name| {
                let path = agent.join(name);
                // OMP reads the first present file, not a merge of both.
                path.exists().then(|| {
                    read_identity_file(&path)
                        .and_then(|raw| serde_yaml::from_str::<serde_yaml::Value>(&raw).ok())
                })
            })
            .flatten()
    } else {
        None
    };
    let field = |name: &str, dotted: &str| {
        let config = config.as_ref()?;
        config
            .get("auth")
            .and_then(|auth| auth.get("broker"))
            .and_then(|broker| broker.get(name))
            .or_else(|| config.get(dotted))?
            .as_str()
            .filter(|v| !v.is_empty())
    };
    let resolve = |setting: &str| value(setting).unwrap_or(setting).to_owned();
    let url = url_env
        .map(str::to_owned)
        .or_else(|| field("url", "auth.broker.url").map(resolve))?;
    let token = token_env
        .map(str::to_owned)
        .or_else(|| field("token", "auth.broker.token").map(resolve))
        .or_else(|| {
            read_identity_file(&profile_root.join("auth-broker.token"))
                .map(|raw| raw.trim().to_owned())
        });
    let pool = value("OMP_AUTH_BROKER_ACCOUNT_POOL_FILE").map(|path| {
        let path = cwd.join(path.trim());
        path.canonicalize().unwrap_or(path)
    });
    // A command-resolved broker value is opaque to the daemon. Keep its settings
    // location and execution context distinct rather than evaluating that command.
    let dynamic =
        url.starts_with('!') || token.as_deref().is_some_and(|token| token.starts_with('!'));
    let dynamic_context = dynamic.then(|| json!([agent, cwd, env]));
    Some(hash_account_key(
        &json!(["broker", url, token, pool, dynamic_context]).to_string(),
    ))
}

fn read_identity_file(path: &Path) -> Option<String> {
    const MAX_CONFIG: u64 = 256 * 1024;
    let metadata = path.metadata().ok()?;
    if !metadata.is_file() || metadata.len() > MAX_CONFIG {
        return None;
    }
    let mut raw = String::new();
    std::fs::File::open(path)
        .ok()?
        .take(MAX_CONFIG + 1)
        .read_to_string(&mut raw)
        .ok()?;
    (raw.len() <= MAX_CONFIG as usize).then_some(raw)
}

fn resolve_program(program: &str, env: &BTreeMap<String, String>, cwd: &Path) -> (String, bool) {
    let path = env.get("PATH");
    if let Ok(resolved) = which::which_in(program, path, cwd) {
        return (resolved.to_string_lossy().into_owned(), true);
    }
    // An existing but non-executable file is a broken configured launch, not
    // an absent optional CLI. Fall through to process::run for its error.
    let present = |path: &Path| match path.metadata() {
        Ok(metadata) => metadata.is_file(),
        Err(error) => error.kind() == io::ErrorKind::PermissionDenied,
    };
    let candidate = Path::new(program);
    let found = if candidate.components().count() > 1 || candidate.is_absolute() {
        present(&cwd.join(candidate))
    } else {
        path.is_some_and(|path| {
            std::env::split_paths(path).any(|dir| present(&cwd.join(dir).join(candidate)))
        })
    };
    (program.to_owned(), found)
}

struct Standalone<'a> {
    command: CommandSpec,
    present: bool,
    explicit_profile: Option<&'a str>,
    resume: Option<&'a str>,
}

impl<'a> Standalone<'a> {
    fn new(prefix: &'a [String], mut env: BTreeMap<String, String>, cwd: PathBuf) -> Self {
        // Match pi_omp::launch::external_env; none of the runtime control flags
        // should propagate to a standalone OMP command.
        for key in [
            "PSESS_NODE_ENV",
            "PSESS_DESKTOP_MANAGED",
            "PSESS_SUPERVISED",
            "ELECTRON_RUN_AS_NODE",
            "ELECTRON_NO_ATTACH_CONSOLE",
            "ESBUILD_BINARY_PATH",
            "PSESS_AGENT_ID",
            "PSESS_AGENT_CWD",
            "PSESS_OMP_INITIAL_CONTROLS",
            "PSESS_OMP_CATALOG_COMMAND",
            "PSESS_SOURCE_CHECKOUT_PATH",
            "PSESS_ROOT_PATH",
            "PSESS_WORKTREE_PATH",
            "PSESS_BRANCH_NAME",
            "PSESS_WORKTREE_PORT",
        ] {
            env.remove(key);
        }
        let (program, prefix_args) = if let Some((program, args)) = prefix.split_first() {
            (program.as_str(), args)
        } else {
            (
                crate::providers::pi_omp::default_program("omp", &env),
                &[][..],
            )
        };
        let (args, explicit_profile, resume) = command_args(prefix_args);
        let (program, present) = resolve_program(program, &env, &cwd);
        Self {
            command: CommandSpec {
                program,
                args,
                cwd: Some(cwd),
                env,
                clear_env: true,
            },
            present,
            explicit_profile,
            resume,
        }
    }
}

impl Launch {
    fn new(
        prefix: &[String],
        env: BTreeMap<String, String>,
        cwd: PathBuf,
        home: &Path,
        session_file: Option<&str>,
    ) -> Self {
        let Standalone {
            mut command,
            present,
            explicit_profile,
            resume,
        } = Standalone::new(prefix, env, cwd);
        let cwd = command
            .cwd
            .as_deref()
            .expect("standalone OMP working directory");
        // OMP infers a named profile from the resumed file before launching.
        // usage has no session argument; carry the inferred profile explicitly.
        let inferred_flag = if explicit_profile.is_none() {
            session_file
                .or_else(|| {
                    resume.filter(|file| file.contains(['/', '\\']) || file.ends_with(".jsonl"))
                })
                .and_then(|file| session_profile_flag(file, &command.env, cwd, home))
        } else {
            None
        };
        let namespace = if present {
            let profile = explicit_profile.or_else(|| {
                inferred_flag
                    .as_deref()
                    .and_then(|flag| flag.strip_prefix("--profile="))
            });
            store_namespace(profile, &command.env, cwd, home)
        } else {
            String::new()
        };
        command.args.extend(inferred_flag);
        // Store paths and the executable are already resolved against cwd.
        // Keep directory-sensitive wrappers/configs separate, but don't give
        // every conversation its own quota cache just because its cwd differs.
        let mut args = command.args.iter();
        let mut relative = !present;
        while let Some(arg) = args.next() {
            if arg == "--profile" {
                args.next();
            } else if !arg.starts_with("--profile=") && !Path::new(arg).is_absolute() {
                relative = true;
                break;
            }
        }
        let scope = relative.then_some(cwd);
        let id = hash_account_key(
            &json!([command.program, command.args, scope, command.env, namespace]).to_string(),
        );
        command.args.push("usage".into());
        Self {
            id,
            present,
            command,
            batch: OnceCell::new(),
            provider_batches: Mutex::default(),
            namespace,
        }
    }

    async fn output(
        &self,
        args: &[&str],
        timeout: Duration,
        cancel: &CancellationToken,
    ) -> Result<CommandOutput, &'static str> {
        let mut command = self.command.clone();
        command
            .args
            .extend(args.iter().map(|arg| (*arg).to_owned()));
        process::run(command, MAX_OUTPUT, timeout, cancel.clone())
            .await
            .map_err(|error| {
                if cancel.is_cancelled() {
                    "The OMP usage request was cancelled."
                } else if error.chain().any(|cause| {
                    cause
                        .downcast_ref::<io::Error>()
                        .is_some_and(|e| e.kind() == io::ErrorKind::NotFound)
                }) {
                    "The configured OMP command was not found."
                } else if error
                    .chain()
                    .any(|cause| cause.to_string().contains("subprocess command timed out"))
                {
                    "The OMP usage command timed out."
                } else if error
                    .chain()
                    .any(|cause| cause.to_string().contains("stdout exceeded output limit"))
                {
                    "The OMP usage command exceeded its output limit."
                } else {
                    "The configured OMP usage command could not be run."
                }
            })
    }

    async fn report<T: DeserializeOwned>(
        &self,
        args: &[&str],
        timeout: Duration,
        cancel: &CancellationToken,
    ) -> Result<T, &'static str> {
        let output = self.output(args, timeout, cancel).await?;
        if output.status != 0 {
            return Err(
                "The OMP usage command failed. Check that the configured OMP supports `usage --json`.",
            );
        }
        // Never forward stderr, provider errors, or a malformed JSON payload.
        serde_json::from_slice(&output.stdout)
            .map_err(|_| "OMP did not return recognized usage JSON. Update the configured OMP if it is older.")
    }

    async fn usage<'a>(
        &self,
        refresh: &'a Refresh,
        cancel: &CancellationToken,
    ) -> Result<(normalize::Usage, Option<&'a str>), &'static str> {
        // Re-running `usage --json` alone still reads OMP's persisted usage cache.
        let args = ["invalidate", "--no-extensions"];
        let scoped;
        let invalidate = match refresh {
            Refresh::Cached => None,
            Refresh::All => Some(args.as_slice()),
            Refresh::Provider(provider) => {
                scoped = [args[0], args[1], "--provider", provider.as_str()];
                Some(scoped.as_slice())
            }
        };
        let failed_provider = if let Some(args) = invalidate
            && self
                .output(args, INVALIDATION_TIMEOUT, cancel)
                .await?
                .status
                != 0
        {
            if let Refresh::Provider(provider) = refresh {
                Some(provider.as_str())
            } else {
                return Err(INVALIDATION_FAILED);
            }
        } else {
            None
        };
        let usage = self
            .report(&["--json", "--no-extensions"], USAGE_TIMEOUT, cancel)
            .await?;
        Ok((usage, failed_provider))
    }

    async fn collect(&self, refresh: &Refresh, cancel: &CancellationToken) -> Batch {
        let observed_at = super::now_iso();
        let (usage, accounts) = tokio::join!(
            self.usage(refresh, cancel),
            self.report(
                &["accounts", "--json", "--no-extensions"],
                ACCOUNTS_TIMEOUT,
                cancel
            ),
        );
        let (usage, failed_provider) = usage?;
        let (accounts, inventory_error) = match accounts {
            Ok(accounts) => (Some(accounts), None),
            Err(_) if cancel.is_cancelled() => return Err("The OMP usage request was cancelled."),
            Err(error) => {
                tracing::warn!(%error, "OMP OAuth account inventory unavailable");
                (None, Some(error))
            }
        };
        let rows = normalize::project(usage, accounts, &self.namespace);
        // A targeted invalidate also exits nonzero if OMP no longer knows
        // the provider (for example after logout). A complete list with no
        // rows for it can remove the old accounts without claiming a refresh.
        if let Some(provider) = failed_provider
            && (inventory_error.is_some()
                || rows
                    .values()
                    .any(|row| row.provider.eq_ignore_ascii_case(provider)))
        {
            return Err(INVALIDATION_FAILED);
        }
        Ok(Arc::new(Collected {
            observed_at,
            rows,
            inventory_error,
            history: OnceCell::new(),
        }))
    }
}

pub(super) async fn discover(rt: &UsageRuntime, scope: &UsageScope) -> Result<DiscoveredAccounts> {
    let (launches, provider) = if let Some(family) = &scope.provider {
        if family != "omp" {
            return Ok(Vec::new().into());
        }
        let Some((launch, provider)) = rt
            .omp
            .0
            .selected_agent
            .as_ref()
            .and_then(|id| rt.omp.0.agents.get(id))
        else {
            return Ok(Vec::new().into());
        };
        (std::slice::from_ref(launch), Some(provider.as_str()))
    } else {
        (rt.omp.0.global.as_slice(), None)
    };
    let batches = futures_util::future::join_all(
        launches
            .iter()
            .map(|launch| async move { (launch, rt.omp.rows(launch, &rt.cancel).await) }),
    )
    .await;
    let mut discovered = Vec::new();
    let mut failed_omp_launches = HashSet::new();
    for result in batches {
        let (launch, rows) = result;
        let rows = match rows {
            Ok(rows) => rows,
            Err(error) => {
                tracing::warn!(%error, "OMP usage launch discovery failed");
                failed_omp_launches.insert(launch.id.clone());
                continue;
            }
        };
        if rows.inventory_error.is_some() {
            failed_omp_launches.insert(launch.id.clone());
        }
        discovered.extend(
            rows.rows
                .iter()
                .filter(|(_, row)| provider.is_none_or(|id| row.provider.eq_ignore_ascii_case(id)))
                .map(|(key, row)| UsageAccount {
                    key: key.clone(),
                    label: Some(row.label.clone()),
                    harness: None,
                    input: json!({"launchId":launch.id,"accountKey":key,"provider":row.provider}),
                }),
        );
    }
    Ok(DiscoveredAccounts::new(discovered, failed_omp_launches))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Input<'a> {
    launch_id: &'a str,
    account_key: &'a str,
    provider: &'a str,
}

pub(super) async fn fetch(rt: &UsageRuntime, input: &Value) -> Result<Value> {
    let input =
        Input::deserialize(input).map_err(|_| anyhow!("Invalid OMP usage account locator."))?;
    let Some(launch) = rt.omp.0.by_id.get(input.launch_id) else {
        bail!("The configured OMP usage launch is no longer available.");
    };
    let rows = if let Some(batch) = launch.batch.get() {
        // Discovery already fetched this request's global or agent-scoped batch.
        batch.clone()
    } else if rt.omp.0.force {
        // A Settings row refresh carries an existing, daemon-owned locator.
        // Group its accounts by provider without clearing other providers' quota.
        let cell = {
            let mut batches = launch.provider_batches.lock().unwrap();
            batches
                .entry(input.provider.to_owned())
                .or_default()
                .clone()
        };
        cell.get_or_init(|| {
            rt.omp.0.cache.load(
                launch,
                Refresh::Provider(input.provider.to_owned()),
                &rt.cancel,
            )
        })
        .await
        .clone()
    } else {
        Ok(rt.omp.rows(launch, &rt.cancel).await?)
    }
    .map_err(|message| anyhow!(message))?;
    if let Some(row) = rows.rows.get(input.account_key) {
        let mut report = row.report.clone();
        report["observedAt"] = json!(rows.observed_at);
        if rt.omp.0.analytics {
            let active = rt.omp.0.selected_credential.is_some_and(|credential| {
                row.credentials.contains(&credential)
                    && !rows.rows.values().any(|other| {
                        !std::ptr::eq(other, row)
                            && other.provider == row.provider
                            && other.credentials.contains(&credential)
                    })
            });
            let history = if report["status"] == "available" && row.identity.is_some() {
                rows.history
                    .get_or_init(|| async {
                        // History reads local or broker snapshots only. Cache even
                        // an unsupported command for this batch; never retry per row.
                        launch
                            .report(
                                &["--history", "--days", "7", "--json", "--no-extensions"],
                                ACCOUNTS_TIMEOUT,
                                &rt.cancel,
                            )
                            .await
                            .ok()
                    })
                    .await
                    .as_ref()
                    .map(|history| {
                        analytics::series(row, history, chrono::Utc::now().timestamp_millis())
                    })
            } else {
                None
            };
            let windows = report
                .as_object_mut()
                .and_then(|report| report.remove("windowMetadata"));
            let capacity = report
                .as_object_mut()
                .and_then(|report| report.remove("poolCapacity"));
            // A quota report may include API keys or credentials from an
            // account that can no longer accept requests. Only advertise
            // target IDs the live session currently offers for OAuth.
            let switch_targets = row
                .credentials
                .iter()
                .filter(|_| !rt.omp.0.oauth_targets.is_empty() && report["authFailure"] != true)
                .map(|id| format!("{}/{id}", row.provider))
                .filter(|target| rt.omp.0.oauth_targets.contains(target))
                .collect::<Vec<_>>();
            report["analytics"] = json!({
                "active":active,
                "authFailure":report["authFailure"] == true,
                "switchTargets":switch_targets,
                "provider":row.provider,
                "windows":windows,
                "poolCapacity":capacity,
                "history":history,
                "measuredAtKnown":report["fetchedAt"].is_string(),
            });
        }
        Ok(report)
    } else if let Some(error) = rows.inventory_error {
        Err(anyhow!(error))
    } else {
        Ok(normalize::no_quota("OMP no longer lists this account."))
    }
}

#[cfg(test)]
mod tests;
