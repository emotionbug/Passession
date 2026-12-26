//! Native built-in counterparts of plugins/*-usage-source and UsageSourceRegistry.
mod claude;
mod codex;
mod common;
mod copilot;
mod cursor;
mod grok;
mod kimi;
mod kiro;
mod minimax;
mod muse;
mod omp;
mod opencode_go;
mod report;
mod zai;
pub(crate) use omp::resets::handle as handle_omp_resets;
use report::validate as validate_report;
#[cfg(test)]
mod tests;

use crate::providers::api::ProviderSpec;
use anyhow::{Result, anyhow, bail};
use chrono::{SecondsFormat, Utc};
use common::{UsageAccount, UsageRuntime, UsageScope, hash_account_key};
use futures_util::{
    StreamExt,
    stream::{FuturesOrdered, FuturesUnordered},
};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    hash::{BuildHasher, RandomState},
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::sync::{mpsc, watch};
use tokio_util::sync::CancellationToken;

/// `sessions` contains usage snapshots; OMP includes its launch command, cwd and family.
/// An existing agent without a usage session is represented by `{agentId}`.
pub struct UsageContext {
    pub env: BTreeMap<String, String>,
    pub user_home: Option<PathBuf>,
    pub provider_specs: Vec<ProviderSpec>,
    pub enabled_provider_ids: HashSet<String>,
    pub sessions: Vec<Value>,
    pub muse_providers: Vec<Arc<crate::providers::muse::MuseProvider>>,
    pub plugins: Option<Arc<crate::plugins::PluginService>>,
}

struct DiscoveryContext<'a> {
    runtime: &'a UsageRuntime,
    scope: &'a UsageScope,
    agent: Option<(&'a str, &'a Value)>,
}

struct DiscoveredAccounts {
    accounts: Vec<UsageAccount>,
    failed_omp_launches: HashSet<String>,
    invalid_accounts: bool,
}

impl DiscoveredAccounts {
    fn new(mut accounts: Vec<UsageAccount>, failed_omp_launches: HashSet<String>) -> Self {
        let count = accounts.len();
        accounts.retain(valid_account);
        Self {
            invalid_accounts: accounts.len() != count,
            accounts,
            failed_omp_launches,
        }
    }
}

impl From<Vec<UsageAccount>> for DiscoveredAccounts {
    fn from(accounts: Vec<UsageAccount>) -> Self {
        Self::new(accounts, HashSet::new())
    }
}

macro_rules! sources {
    ($( $variant:ident => ($module:ident, $id:literal, $label:literal $(,$icon:literal)? ) ),+ $(,)?) => {
        #[derive(Clone, PartialEq, Eq, Hash)]
        enum Source {
            $( $variant ),+,
            Plugin { id:String, label:String, icon:Option<String>, plugin_id:String, generation:String },
        }
        impl Source {
            const ALL: &'static [Self] = &[$( Self::$variant ),+];
            fn id(&self) -> &str { match self { $(Self::$variant => $id),+, Self::Plugin {id,..} => id } }
            fn label(&self) -> &str { match self { $(Self::$variant => $label),+, Self::Plugin {label,..} => label } }
            fn icon(&self) -> Option<&str> { match self { $(Self::$variant => sources!(@icon $($icon)?)),+, Self::Plugin {icon,..} => icon.as_deref() } }
            fn generation(&self) -> Option<&str> { match self { Self::Plugin {generation,..} => Some(generation), _ => None } }
            fn current(&self, rt:&UsageRuntime) -> bool {
                match self {
                    Self::Plugin {id,plugin_id,generation,..} => rt.plugins.as_ref().is_some_and(|plugins|
                        plugins.registered_usage_sources().iter().any(|source|
                            source["id"] == *id && source["pluginId"] == *plugin_id && source["generation"] == *generation)),
                    _ => true,
                }
            }
            async fn discover(&self, rt: &UsageRuntime, scope: &UsageScope) -> Result<DiscoveredAccounts> {
                match self {
                    $(Self::$variant => $module::discover(rt,scope).await.map(Into::into)),+,
                    Self::Plugin {id,..} => {
                        if !self.current(rt) { bail!("Usage source is no longer registered"); }
                        // Original AgentUsageSession.provider is the harness family ("codex"),
                        // not a custom provider ID that extends it.
                        let mut scope_value = json!({"kind":"global"});
                        if let Some(provider) = &scope.provider {
                            scope_value = json!({"kind":"session","provider":provider,"env":scope.env});
                            if let Some(model) = &scope.model { scope_value["model"] = json!(model); }
                        }
                        let result = rt.plugins.as_ref().ok_or_else(||anyhow!("Plugin runtime is unavailable"))?
                            .discover_usage(id,scope_value,rt.cancel.clone()).await?;
                        plugin_discovered_accounts(result)
                    }
                }
            }
            async fn fetch(&self, rt: &UsageRuntime, input: &Value) -> Result<Value> {
                match self {
                    $(Self::$variant => $module::fetch(rt,input).await),+,
                    Self::Plugin {id,..} => {
                        if !self.current(rt) { bail!("Usage source is no longer registered"); }
                        rt.plugins.as_ref().ok_or_else(||anyhow!("Plugin runtime is unavailable"))?
                            .fetch_usage(id,input.clone(),rt.cancel.clone()).await
                    }
                }
            }
        }
    };
    (@icon $icon:literal) => { Some(include_str!($icon)) };
    (@icon) => { None };
}
sources! {
    Claude => (claude,"claude","Claude","../../../plugins/claude-usage-source/icon.svg"),
    Codex => (codex,"codex","Codex","../../../plugins/codex-usage-source/icon.svg"),
    Copilot => (copilot,"copilot","GitHub Copilot","../../../plugins/copilot-usage-source/icon.svg"),
    Cursor => (cursor,"cursor","Cursor","../../../plugins/cursor-usage-source/icon.svg"),
    Grok => (grok,"grok","Grok","../../../plugins/grok-usage-source/icon.svg"),
    Kimi => (kimi,"kimi","Kimi","../../../plugins/kimi-usage-source/icon.svg"),
    Kiro => (kiro,"kiro","Kiro HTTP","../../../plugins/kiro-usage-source/icon.svg"),
    MiniMax => (minimax,"minimax","MiniMax","../../../plugins/minimax-usage-source/icon.svg"),
    Muse => (muse,"muse","Muse Code","../../../plugins/muse-provider/icon.svg"),
    Omp => (omp,"omp","OMP"),
    OpenCodeGo => (opencode_go,"opencode-go","OpenCode Go","../../../plugins/opencode-go-usage-source/icon.svg"),
    Zai => (zai,"zai","Z.ai","../../../plugins/zai-usage-source/icon.svg"),
}

fn plugin_discovered_accounts(result: Value) -> Result<DiscoveredAccounts> {
    let Value::Array(rows) = result else {
        bail!("Invalid usage accounts");
    };
    let mut accounts = Vec::with_capacity(rows.len());
    let mut invalid_accounts = false;
    for row in rows {
        if ["label", "harness"]
            .iter()
            .any(|field| row.get(*field).is_some_and(|value| !value.is_string()))
        {
            invalid_accounts = true;
            continue;
        }
        match serde_json::from_value::<UsageAccount>(row) {
            Ok(account) => accounts.push(account),
            Err(_) => invalid_accounts = true,
        }
    }
    let mut discovered = DiscoveredAccounts::from(accounts);
    discovered.invalid_accounts |= invalid_accounts;
    Ok(discovered)
}

fn registered_sources(rt: &UsageRuntime) -> Result<Vec<Source>> {
    let mut sources = Source::ALL.to_vec();
    if let Some(plugins) = &rt.plugins {
        for row in plugins.registered_usage_sources() {
            let field = |key: &str| {
                row.get(key)
                    .and_then(Value::as_str)
                    .filter(|value| !value.is_empty())
                    .map(str::to_owned)
                    .ok_or_else(|| anyhow!("Invalid plugin usage source {key}"))
            };
            let id = field("id")?;
            if sources.iter().any(|source| source.id() == id) {
                bail!("Duplicate usage source: {id}");
            }
            sources.push(Source::Plugin {
                id,
                label: field("label")?,
                icon: row.get("icon").and_then(Value::as_str).map(str::to_owned),
                plugin_id: field("pluginId")?,
                generation: field("generation")?,
            });
        }
    }
    Ok(sources)
}

#[derive(Clone)]
struct Login {
    input: Value,
    harness: String,
}
#[derive(Clone)]
struct KnownReport {
    source: Source,
    label: Option<String>,
    logins: Vec<Login>,
}
type Reports = Vec<(String, KnownReport)>;
struct AgentReports {
    signature: Value,
    reports: Reports,
    complete: bool,
}
struct CacheEntry {
    at: Instant,
    entry: Value,
}
#[derive(Default)]
struct State {
    // Expose equality within this daemon, never login locators or a stable
    // fingerprint of an environment containing credentials.
    quota_scopes: RandomState,
    defaults: Reports,
    by_agent: Vec<(String, AgentReports)>,
    sessions: HashMap<String, Value>,
    cache: HashMap<String, CacheEntry>,
    successful: HashMap<String, Value>,
    pending: HashMap<String, watch::Sender<Option<Value>>>,
}
struct Inner {
    home: PathBuf,
    http: reqwest::Client,
    endpoints: BTreeMap<String, String>,
    omp_batches: Arc<omp::BatchCache>,
    omp_settings_write: tokio::sync::Mutex<()>,
    state: Mutex<State>,
}

#[derive(Clone)]
pub struct UsageService {
    inner: Arc<Inner>,
}

pub struct UsageReports {
    pub entries: Value,
    pub unavailable_sources: Vec<String>,
}
impl UsageService {
    pub fn new(home: PathBuf) -> Self {
        Self::with_http_client(home, reqwest::Client::new(), BTreeMap::new())
    }

    /// Endpoint-prefix substitution and client injection support offline HTTP fixtures.
    pub fn with_http_client(
        home: PathBuf,
        http: reqwest::Client,
        endpoints: BTreeMap<String, String>,
    ) -> Self {
        Self {
            inner: Arc::new(Inner {
                home,
                http,
                endpoints,
                omp_batches: Arc::default(),
                omp_settings_write: tokio::sync::Mutex::new(()),
                state: Mutex::new(State::default()),
            }),
        }
    }

    fn runtime(
        &self,
        context: &UsageContext,
        cancel: CancellationToken,
        agent_id: Option<&str>,
        force: bool,
    ) -> UsageRuntime {
        let home = context.user_home.as_ref().unwrap_or(&self.inner.home);
        UsageRuntime {
            home: home.clone(),
            disabled_providers: Arc::new(
                context
                    .provider_specs
                    .iter()
                    .filter(|spec| !context.enabled_provider_ids.contains(&spec.id))
                    .map(|spec| spec.id.clone())
                    .collect(),
            ),
            env: context.env.clone(),
            http: self.inner.http.clone(),
            cancel,
            endpoints: self.inner.endpoints.clone(),
            muse_providers: context.muse_providers.clone(),
            omp: omp::Runtime::new(
                context,
                home,
                agent_id,
                self.inner.omp_batches.clone(),
                force,
            ),
            kiro: kiro::Runtime::new(context),
            plugins: context.plugins.clone(),
        }
    }

    /// Returns the report entries, not a wire envelope. The wire adapter emits one
    /// `usage.list_reports.update` per entry followed by its terminal response.
    pub async fn list_reports(
        &self,
        request: &Value,
        context: &UsageContext,
        cancel: CancellationToken,
    ) -> Result<Value> {
        Ok(self
            .list_reports_inner(request, context, cancel, None)
            .await?
            .entries)
    }

    /// Streams report entries as each account finishes; sender values are bare entries.
    pub async fn list_reports_streaming(
        &self,
        request: &Value,
        context: &UsageContext,
        cancel: CancellationToken,
        updates: mpsc::Sender<Value>,
    ) -> Result<UsageReports> {
        self.list_reports_inner(request, context, cancel, Some(updates))
            .await
    }

    async fn list_reports_inner(
        &self,
        request: &Value,
        context: &UsageContext,
        cancel: CancellationToken,
        updates: Option<mpsc::Sender<Value>>,
    ) -> Result<UsageReports> {
        let request = request.get("payload").unwrap_or(request);
        let agent_id = request
            .get("agentId")
            .map(|id| id.as_str().ok_or_else(|| anyhow!("Invalid agentId")))
            .transpose()?;
        let report_ids = request
            .get("reportIds")
            .map(|ids| ids.as_array().ok_or_else(|| anyhow!("Invalid reportIds")))
            .transpose()?
            .map(|ids| {
                ids.iter()
                    .map(|id| {
                        id.as_str()
                            .map(str::to_owned)
                            .ok_or_else(|| anyhow!("Invalid reportIds"))
                    })
                    .collect::<Result<Vec<_>>>()
            })
            .transpose()?;
        if agent_id.is_some() && report_ids.is_some() {
            bail!("agentId and reportIds cannot be combined");
        }
        let force = request
            .get("forceRefresh")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let mut rt = self.runtime(context, cancel.clone(), agent_id, force);
        if request["analytics"] == true {
            rt.omp.enable_analytics();
        }
        let sources = registered_sources(&rt)?;
        {
            let mut state = self.inner.state.lock().unwrap();
            // A report can merge the same account from several harnesses.
            // Remove disabled login routes before even an explicit ID refresh
            // can reuse the old cache or fall back to an inactive credential.
            state.defaults.retain_mut(|(_, report)| {
                if !sources.contains(&report.source) {
                    return false;
                }
                if matches!(report.source, Source::Claude | Source::Codex) {
                    report.logins.retain(|login| {
                        let store = &login.input["route"]["store"];
                        let provider = if store == "keychain" {
                            "claude"
                        } else {
                            store.as_str().unwrap_or_default()
                        };
                        !rt.disabled_providers.contains(provider)
                    });
                }
                !report.logins.is_empty()
            });
            state.by_agent.retain(|(_, mapping)| {
                mapping
                    .reports
                    .iter()
                    .all(|(_, report)| sources.contains(&report.source))
            });
            state.sessions = context
                .sessions
                .iter()
                .filter(|session| {
                    !session["provider"]
                        .as_str()
                        .is_some_and(|id| rt.disabled_providers.contains(id))
                })
                .filter_map(|session| {
                    session
                        .get("agentId")
                        .and_then(Value::as_str)
                        .map(|id| (id.to_owned(), session_signature(session)))
                })
                .collect();
            let State {
                sessions, by_agent, ..
            } = &mut *state;
            by_agent.retain(|(id, mapping)| sessions.get(id) == Some(&mapping.signature));
            prune_cache(&mut state);
        }
        let reports = if let Some(agent_id) = agent_id {
            let session = context
                .sessions
                .iter()
                .find(|session| session.get("agentId").and_then(Value::as_str) == Some(agent_id))
                .ok_or_else(|| anyhow!("Unknown agent: {agent_id}"))?;
            if session["_runtimeUnavailable"] == true {
                bail!("Agent usage state is temporarily unavailable: {agent_id}");
            }
            if session["provider"]
                .as_str()
                .is_none_or(|id| rt.disabled_providers.contains(id))
            {
                let mut state = self.inner.state.lock().unwrap();
                state.by_agent.retain(|(id, _)| id != agent_id);
                prune_cache(&mut state);
                return Ok(UsageReports {
                    entries: json!([]),
                    unavailable_sources: Vec::new(),
                });
            }
            let refresh_omp =
                rt.omp.has_scoped_launch() || (force && session["providerFamily"] == "omp");
            let signature = session_signature(session);
            let cached = {
                let state = self.inner.state.lock().unwrap();
                state
                    .by_agent
                    .iter()
                    .find(|(id, mapping)| {
                        id == agent_id
                            && mapping.signature == signature
                            && mapping.complete
                            && !refresh_omp
                    })
                    .map(|(_, mapping)| mapping.reports.clone())
            };
            if let Some(cached) = cached {
                cached
            } else {
                let provider = session["provider"].as_str().unwrap();
                let family = context
                    .provider_specs
                    .iter()
                    .find(|spec| spec.id == provider)
                    .map(|spec| spec.family.as_str());
                let family = session["providerFamily"]
                    .as_str()
                    .or(family)
                    .unwrap_or(provider);
                let scope = UsageScope {
                    provider: Some(family.to_owned()),
                    model: session
                        .get("model")
                        .and_then(Value::as_str)
                        .map(str::to_owned),
                    env: session
                        .get("env")
                        .and_then(Value::as_object)
                        .map(|env| {
                            env.iter()
                                .filter_map(|(key, value)| {
                                    value.as_str().map(|value| (key.clone(), value.to_owned()))
                                })
                                .collect()
                        })
                        .unwrap_or_default(),
                };
                return self
                    .discover_and_fetch(
                        DiscoveryContext {
                            runtime: &rt,
                            scope: &scope,
                            agent: Some((agent_id, &signature)),
                        },
                        &sources,
                        force,
                        &cancel,
                        updates.as_ref(),
                    )
                    .await;
            }
        } else if let Some(ids) = report_ids {
            let known = merged_reports(&self.inner.state.lock().unwrap());
            let mut seen = HashSet::new();
            ids.into_iter()
                .filter(|id| seen.insert(id.clone()))
                .filter_map(|id| known.iter().find(|(known_id, _)| *known_id == id).cloned())
                .collect()
        } else {
            // Each source discovers and fetches independently. A slow credential
            // store or plugin must not hold already-discovered accounts behind it.
            let scope = UsageScope {
                provider: None,
                model: None,
                env: context.env.clone(),
            };
            return self
                .discover_and_fetch(
                    DiscoveryContext {
                        runtime: &rt,
                        scope: &scope,
                        agent: None,
                    },
                    &sources,
                    force,
                    &cancel,
                    updates.as_ref(),
                )
                .await;
        };
        Ok(UsageReports {
            entries: self
                .fetch_reports(reports, force, &rt, &cancel, updates.as_ref())
                .await?,
            unavailable_sources: Vec::new(),
        })
    }

    async fn fetch_reports(
        &self,
        reports: Reports,
        force: bool,
        rt: &UsageRuntime,
        cancel: &CancellationToken,
        updates: Option<&mpsc::Sender<Value>>,
    ) -> Result<Value> {
        let mut pending = FuturesUnordered::new();
        for (index, (id, known)) in reports.into_iter().enumerate() {
            let rt = rt.clone();
            let cancel = cancel.clone();
            pending.push(async move {
                self.fetch_id(id, known, force, rt, cancel)
                    .await
                    .map(|entry| (index, entry))
            });
        }
        let mut entries = Vec::new();
        while let Some(result) = pending.next().await {
            let (index, entry) = result?;
            if let Some(updates) = &updates {
                tokio::select! {
                    _ = cancel.cancelled() => bail!("Usage request cancelled"),
                    result = updates.send(entry.clone()) => result.map_err(|_|anyhow!("Usage update consumer closed"))?,
                }
            }
            entries.push((index, entry));
        }
        entries.sort_by_key(|(index, _)| *index);
        Ok(Value::Array(
            entries.into_iter().map(|(_, entry)| entry).collect(),
        ))
    }

    async fn discover_and_fetch(
        &self,
        context: DiscoveryContext<'_>,
        sources: &[Source],
        force: bool,
        cancel: &CancellationToken,
        updates: Option<&mpsc::Sender<Value>>,
    ) -> Result<UsageReports> {
        let DiscoveryContext {
            runtime: rt,
            scope,
            agent,
        } = context;
        let mut pending = FuturesUnordered::new();
        for (index, source) in sources.iter().enumerate() {
            pending.push(async move {
                let previous = {
                    let state = self.inner.state.lock().unwrap();
                    let reports = match agent {
                        Some((id, signature)) => state
                            .by_agent
                            .iter()
                            .find(|(key, mapping)| key == id && &mapping.signature == signature)
                            .map(|(_, mapping)| mapping.reports.as_slice())
                            .unwrap_or(&[]),
                        None => state.defaults.as_slice(),
                    };
                    reports
                        .iter()
                        .filter(|(_, known)| known.source == *source)
                        .cloned()
                        .collect::<Reports>()
                };
                let (discovered, failed) = tokio::select! {
                    _ = cancel.cancelled() => bail!("Usage request cancelled"),
                    result = discover_source(rt, scope, &previous, source) => result,
                };
                let reports = {
                    let mut state = self.inner.state.lock().unwrap();
                    if let Some((id, signature)) = agent {
                        if state.sessions.get(id) != Some(signature) {
                            bail!("Agent usage session changed during discovery");
                        }
                        let position = match state.by_agent.iter().position(|(key, _)| key == id) {
                            Some(position) => position,
                            None => {
                                state.by_agent.push((
                                    id.to_owned(),
                                    AgentReports {
                                        signature: signature.clone(),
                                        reports: Vec::new(),
                                        complete: false,
                                    },
                                ));
                                state.by_agent.len() - 1
                            }
                        };
                        let mapping = &mut state.by_agent[position].1;
                        if &mapping.signature != signature {
                            mapping.signature = signature.clone();
                            mapping.reports.clear();
                        }
                        mapping.complete = false;
                        mapping.reports.retain(|(_, known)| known.source != *source);
                        mapping.reports.extend(discovered);
                        mapping
                            .reports
                            .iter()
                            .filter(|(_, known)| known.source == *source)
                            .cloned()
                            .collect()
                    } else {
                        state.defaults.retain(|(_, known)| known.source != *source);
                        state.defaults.extend(discovered);
                        merged_reports(&state)
                            .into_iter()
                            .filter(|(_, known)| known.source == *source)
                            .filter_map(|(id, mut known)| {
                                if *source == Source::Omp {
                                    known
                                        .logins
                                        .retain(|login| rt.omp.visible_global_login(&login.input));
                                }
                                (!known.logins.is_empty()).then_some((id, known))
                            })
                            .collect()
                    }
                };
                let entries = self
                    .fetch_reports(reports, force, rt, cancel, updates)
                    .await?;
                Ok::<_, anyhow::Error>((index, entries, failed.then(|| source.id().to_owned())))
            });
        }
        let mut completed = Vec::new();
        let mut unavailable_sources = Vec::new();
        while let Some(result) = pending.next().await {
            let (index, entries, failed) = result?;
            completed.push((index, entries));
            if let Some(id) = failed {
                unavailable_sources.push(id);
            }
        }
        {
            let mut state = self.inner.state.lock().unwrap();
            if let Some((id, signature)) = agent
                && let Some((_, mapping)) = state
                    .by_agent
                    .iter_mut()
                    .find(|(key, mapping)| key == id && &mapping.signature == signature)
            {
                mapping.complete = unavailable_sources.is_empty();
            }
            prune_cache(&mut state);
        }
        completed.sort_by_key(|(index, _)| *index);
        let entries = completed
            .into_iter()
            .flat_map(|(_, entries)| match entries {
                Value::Array(entries) => entries,
                _ => unreachable!(),
            })
            .collect::<Vec<_>>();
        Ok(UsageReports {
            entries: Value::Array(entries),
            unavailable_sources,
        })
    }

    async fn fetch_id(
        &self,
        id: String,
        known: KnownReport,
        force: bool,
        mut rt: UsageRuntime,
        cancel: CancellationToken,
    ) -> Result<Value> {
        let key = cache_identity(&id, &known);
        // OMP's batch cache owns refresh and single-flight semantics. The report
        // cache must not return a different batch (including an older in-flight one).
        if known.source == Source::Omp {
            let fetched_at = now_iso();
            let outcome = fetch_with_fallback(&rt, &known).await;
            let mut state = self.inner.state.lock().unwrap();
            let entry = report_entry(&id, &known, outcome, fetched_at, &state, &key);
            if active_cache_keys(&state).contains(&key) {
                remember_success(&mut state, &key, &entry);
            }
            return Ok(entry);
        }
        let (mut receiver, owner) = {
            let mut state = self.inner.state.lock().unwrap();
            if let Some(pending) = state.pending.get(&key) {
                (pending.subscribe(), false)
            } else if !force
                && let Some(cached) = state
                    .cache
                    .get(&key)
                    .filter(|cached| cached.at.elapsed() < Duration::from_secs(300))
            {
                return Ok(cached.entry.clone());
            } else {
                let (sender, receiver) = watch::channel(None);
                state.pending.insert(key.clone(), sender);
                (receiver, true)
            }
        };
        if owner {
            // A cancelled subscriber must not cancel another subscriber's shared fetch.
            rt.cancel = CancellationToken::new();
            let inner = self.inner.clone();
            tokio::spawn(async move {
                let fetched_at = now_iso();
                let outcome = fetch_with_fallback(&rt, &known).await;
                let mut state = inner.state.lock().unwrap();
                let entry = report_entry(&id, &known, outcome, fetched_at, &state, &key);
                if known.source.current(&rt) && active_cache_keys(&state).contains(&key) {
                    remember_success(&mut state, &key, &entry);
                    state
                        .cache
                        .retain(|_, cached| cached.at.elapsed() < Duration::from_secs(300));
                    state.cache.insert(
                        key.clone(),
                        CacheEntry {
                            at: Instant::now(),
                            entry: entry.clone(),
                        },
                    );
                }
                if let Some(sender) = state.pending.remove(&key) {
                    sender.send_replace(Some(entry));
                }
            });
        }
        loop {
            if let Some(entry) = receiver.borrow().clone() {
                return Ok(entry);
            }
            tokio::select! {
                _ = cancel.cancelled() => bail!("Usage request cancelled"),
                result = receiver.changed() => result.map_err(|_|anyhow!("Usage fetch task ended without a report"))?,
            }
        }
    }

    pub async fn list_legacy(
        &self,
        context: &UsageContext,
        cancel: CancellationToken,
    ) -> Result<Value> {
        let entries = self.list_reports(&json!({}), context, cancel).await?;
        let entries = entries
            .as_array()
            .ok_or_else(|| anyhow!("Invalid usage report list"))?;
        let fetched_at = entries
            .iter()
            .filter_map(|entry| entry["fetchedAt"].as_str())
            .min()
            .map(str::to_owned)
            .unwrap_or_else(now_iso);
        let providers: Vec<_> = entries.iter().map(|entry| {
            let report = &entry["report"];
            let available = report["status"] == "available";
            let label = entry["sourceLabel"].as_str().unwrap_or_default();
            let name = entry["account"]["label"].as_str().filter(|label| !label.is_empty())
                .map(|account|format!("{label} ({account})")).unwrap_or_else(||label.to_owned());
            json!({"providerId":entry["sourceId"],"displayName":name,"status":report["status"],
                "planLabel":if available { report.get("planLabel").cloned().unwrap_or(Value::Null) } else { Value::Null },
                "windows":if available { report["windows"].clone() } else { json!([]) },
                "balances":if available { report.get("balances").cloned().unwrap_or_else(||json!([])) } else { json!([]) },
                "details":if available { report.get("details").cloned().unwrap_or_else(||json!([])) } else { json!([]) },
                "error":legacy_error(report)})
        }).collect();
        Ok(json!({"fetchedAt":fetched_at,"providers":providers}))
    }
}

/// Active OMP sessions' observed tokens, not provider quota or billing. Forks
/// can contain inherited calls and are never added to cross-session totals.
pub(crate) fn measured_usage(context: &UsageContext, agent: Option<&str>) -> Option<Value> {
    let mut models = BTreeMap::<&str, u64>::new();
    let mut projects = BTreeMap::<&str, u64>::new();
    let mut sessions = Vec::new();
    let mut seen = HashSet::new();
    let mut partial = false;
    for session in &context.sessions {
        let id = session["agentId"].as_str().unwrap_or_default();
        if agent.is_some_and(|agent| id != agent) || session["_runtimeUnavailable"] == true {
            continue;
        }
        let analytics = &session["usageAnalytics"];
        let Some(tokens) = analytics["totalTokens"]
            .as_u64()
            .filter(|tokens| *tokens > 0)
        else {
            continue;
        };
        let Some(native) = session["nativeUsageSession"].as_str() else {
            continue;
        };
        if !seen.insert(native) {
            continue;
        }
        let project = session["cwd"].as_str().unwrap_or_default();
        let label = session["usageTitle"]
            .as_str()
            .filter(|title| !title.trim().is_empty())
            .unwrap_or(id);
        partial |= analytics["partial"] == true;
        sessions.push((label, tokens));
        if agent.is_none() && analytics["forked"] == true {
            partial = true;
            continue;
        }
        if !project.is_empty() {
            let total = projects.entry(project).or_default();
            *total = total.saturating_add(tokens);
        }
        if let Some(rows) = analytics["models"].as_array() {
            for row in rows {
                if let Some((model, tokens)) = row["model"].as_str().zip(row["tokens"].as_u64()) {
                    let total = models.entry(model).or_default();
                    *total = total.saturating_add(tokens);
                }
            }
        }
    }
    if sessions.is_empty() {
        return None;
    }
    let top = |mut rows: Vec<(&str, u64)>| {
        rows.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
        rows.into_iter().take(8).map(|(label, tokens)| {
            json!({"label":label.replace(char::is_control, " "), "tokens":tokens})
        }).collect::<Vec<_>>()
    };
    Some(
        json!({"sessions":top(sessions),"models":top(models.into_iter().collect()),
        "projects":top(projects.into_iter().collect()),"partial":partial}),
    )
}

fn now_iso() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}
fn session_signature(session: &Value) -> Value {
    json!([
        session.get("provider"),
        session.get("providerFamily"),
        session.get("model"),
        session.get("sessionKey")
    ])
}
fn canonical(value: &Value) -> Value {
    match value {
        Value::Object(object) => {
            let sorted: BTreeMap<_, _> = object
                .iter()
                .map(|(key, value)| (key.clone(), canonical(value)))
                .collect();
            Value::Object(sorted.into_iter().collect())
        }
        Value::Array(values) => Value::Array(values.iter().map(canonical).collect()),
        value => value.clone(),
    }
}
fn login_key(login: &Login) -> String {
    canonical(&json!({"input":login.input,"harness":login.harness})).to_string()
}
fn cache_identity(id: &str, known: &KnownReport) -> String {
    let identity = json!([
        known.label,
        known.logins.iter().map(login_key).collect::<Vec<_>>()
    ]);
    let hash = hash_account_key(&identity.to_string());
    match known.source.generation() {
        Some(generation) => format!("{id}:{generation}:{hash}"),
        None => format!("{id}:{hash}"),
    }
}
fn merged_reports(state: &State) -> Reports {
    let mut merged: Reports = Vec::new();
    for (id, report) in state.defaults.iter().chain(
        state
            .by_agent
            .iter()
            .flat_map(|(_, mapping)| mapping.reports.iter()),
    ) {
        if let Some((_, known)) = merged.iter_mut().find(|(known_id, _)| known_id == id) {
            for login in &report.logins {
                let key = login_key(login);
                if !known
                    .logins
                    .iter()
                    .any(|existing| login_key(existing) == key)
                {
                    known.logins.push(login.clone());
                }
            }
        } else {
            merged.push((id.clone(), report.clone()));
        }
    }
    merged
}
fn active_cache_keys(state: &State) -> HashSet<String> {
    merged_reports(state)
        .iter()
        .chain(state.defaults.iter())
        .chain(
            state
                .by_agent
                .iter()
                .flat_map(|(_, mapping)| mapping.reports.iter()),
        )
        .map(|(id, known)| cache_identity(id, known))
        .collect()
}
fn prune_cache(state: &mut State) {
    let active = active_cache_keys(state);
    state.cache.retain(|key, _| active.contains(key));
    state.successful.retain(|key, _| active.contains(key));
}
async fn discover_source(
    rt: &UsageRuntime,
    scope: &UsageScope,
    previous: &[(String, KnownReport)],
    source: &Source,
) -> (Reports, bool) {
    // Use the same source-operation deadline as fetch, not a global barrier.
    let discovered = tokio::time::timeout(Duration::from_secs(20), source.discover(rt, scope))
        .await
        .map_err(|_| anyhow!("Usage discovery timed out"))
        .and_then(|result| result);
    match discovered {
        Ok(DiscoveredAccounts {
            mut accounts,
            failed_omp_launches,
            invalid_accounts,
        }) => {
            if invalid_accounts {
                tracing::warn!(
                    source_id = source.id(),
                    "Usage source returned invalid accounts"
                );
            }
            let incomplete = invalid_accounts || !failed_omp_launches.is_empty();
            for (id, report) in previous {
                for login in &report.logins {
                    if login.input["launchId"]
                        .as_str()
                        .is_some_and(|id| failed_omp_launches.contains(id))
                    {
                        accounts.push(UsageAccount {
                            key: id.strip_prefix("omp:").expect("OMP report id").to_owned(),
                            label: report.label.clone(),
                            harness: Some(login.harness.clone()),
                            input: login.input.clone(),
                        });
                    }
                }
            }
            let mut reports: Reports = Vec::new();
            for account in accounts {
                let id = format!("{}:{}", source.id(), account.key);
                let login = Login {
                    input: account.input,
                    harness: account.harness.unwrap_or_else(|| source.label().to_owned()),
                };
                if let Some((_, known)) = reports.iter_mut().find(|(known_id, _)| *known_id == id) {
                    let key = login_key(&login);
                    if !known
                        .logins
                        .iter()
                        .any(|existing| login_key(existing) == key)
                    {
                        known.logins.push(login);
                    }
                } else {
                    reports.push((
                        id,
                        KnownReport {
                            source: source.clone(),
                            label: account.label,
                            logins: vec![login],
                        },
                    ));
                }
            }
            (reports, incomplete)
        }
        Err(_) => {
            // Never include store contents, token-bearing request URLs, or raw errors in logs.
            tracing::warn!(source_id = source.id(), "Usage source discovery failed");
            (
                previous
                    .iter()
                    .filter(|(_, known)| known.source == *source)
                    .cloned()
                    .collect(),
                true,
            )
        }
    }
}
fn valid_account(account: &UsageAccount) -> bool {
    !account.key.is_empty()
        && account.key.len() <= 128
        && account
            .key
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
        && account
            .harness
            .as_ref()
            .is_none_or(|harness| !harness.is_empty())
}
async fn fetch_with_fallback(rt: &UsageRuntime, known: &KnownReport) -> FetchedReport {
    let mut attempts = FuturesOrdered::new();
    for login in &known.logins {
        attempts.push_back(async move {
            let deadline = if known.source == Source::Omp { 25 } else { 20 };
            let mut observed_at = None;
            let (report, measured_at, analytics) = match tokio::time::timeout(
                Duration::from_secs(deadline),
                known.source.fetch(rt, &login.input),
            )
            .await
            {
                Ok(Ok(mut report)) => {
                    let (measured_at, analytics) = if known.source == Source::Omp {
                        let at = report["fetchedAt"].as_str().map(str::to_owned);
                        observed_at = report
                            .as_object_mut()
                            .and_then(|report| report.remove("observedAt"));
                        let analytics = report
                            .as_object_mut()
                            .and_then(|report| report.remove("analytics"));
                        (at, analytics)
                    } else {
                        (None, None)
                    };
                    (
                        validate_report(report).unwrap_or_else(
                            |error| json!({"status":"error","error":error.to_string()}),
                        ),
                        measured_at,
                        analytics,
                    )
                }
                Ok(Err(error)) => (
                    json!({"status":"error","error":error.to_string()}),
                    None,
                    None,
                ),
                Err(_) => (
                    json!({"status":"error","error":"Usage fetch timed out"}),
                    None,
                    None,
                ),
            };
            (
                login.harness.clone(),
                report,
                measured_at,
                analytics,
                observed_at,
            )
        });
    }
    let mut errors = Vec::new();
    let mut last = None;
    while let Some((harness, report, measured_at, analytics, observed_at)) = attempts.next().await {
        let outcome = FetchedReport {
            report,
            measured_at,
            analytics,
            observed_at,
            login_errors: None,
        };
        if outcome.report["status"] == "available" {
            return outcome;
        }
        errors.push(json!({"harness":harness,"report":outcome.report}));
        last = Some(outcome);
    }
    let mut outcome = last.unwrap_or_else(|| FetchedReport {
        report: json!({"status":"error","error":"Usage account has no login"}),
        measured_at: None,
        analytics: None,
        observed_at: None,
        login_errors: None,
    });
    outcome.login_errors = Some(errors);
    outcome
}

struct FetchedReport {
    report: Value,
    observed_at: Option<Value>,
    measured_at: Option<String>,
    analytics: Option<Value>,
    login_errors: Option<Vec<Value>>,
}

fn report_entry(
    id: &str,
    known: &KnownReport,
    outcome: FetchedReport,
    started_at: String,
    state: &State,
    key: &str,
) -> Value {
    let mut account = json!({});
    if let Some(label) = &known.label {
        account["label"] = json!(label);
    }
    // A reread of the same OMP batch must not outrank a newer refresh.
    let observed_at = outcome
        .observed_at
        .as_ref()
        .and_then(Value::as_str)
        .unwrap_or(&started_at);
    let fetched_at = outcome.measured_at.as_deref().unwrap_or(observed_at);
    let quota_scope = format!("{:016x}", state.quota_scopes.hash_one(key));
    // Discovery knows the provider even for failed refreshes without analytics.
    let omp_label = (known.source == Source::Omp).then(|| {
        let provider = known
            .logins
            .first()
            .and_then(|login| login.input["provider"].as_str())
            .unwrap_or_default();
        psess_protocol::providers::omp_usage_label(provider)
    });
    let source_label = omp_label.as_deref().unwrap_or_else(|| known.source.label());
    let mut entry = json!({"id":id,"sourceId":known.source.id(),"sourceLabel":source_label,
        "account":account,"fetchedAt":fetched_at,"observedAt":observed_at,
        "quotaScope":quota_scope,"report":outcome.report});
    if let Some(analytics) = outcome.analytics {
        entry["analytics"] = analytics;
    }
    if let Some(icon) = known.source.icon() {
        entry["icon"] = json!(icon);
    }
    if let Some(errors) = outcome.login_errors {
        entry["loginErrors"] = Value::Array(errors);
    }
    if entry["report"]["status"] == "available" {
        entry["successfulAt"] = if known.source == Source::Omp {
            json!(fetched_at)
        } else {
            json!(now_iso())
        };
    } else if let Some(previous) = state.successful.get(key) {
        entry["lastSuccessful"] = previous.clone();
    }
    entry
}

fn remember_success(state: &mut State, key: &str, entry: &Value) {
    if let Some(success) = entry.get("successfulAt") {
        state.successful.insert(
            key.to_owned(),
            json!({"fetchedAt":success,"report":entry["report"]}),
        );
    }
}
fn legacy_error(report: &Value) -> Option<String> {
    match report["status"].as_str()? {
        "error" => report["error"].as_str().map(str::to_owned),
        "unavailable" => {
            let problem = &report["problem"];
            let remedy = problem["refreshedBy"]
                .as_str()
                .filter(|by| !by.is_empty())
                .map(|by| format!("Run {by} to refresh it."))
                .unwrap_or_else(|| "Sign in again.".into());
            match problem["kind"].as_str()? {
                "no_quota" => problem["detail"].as_str().map(str::to_owned),
                "rejected" => Some(format!(
                    "Login rejected (HTTP {}). {remedy}",
                    problem["status"]
                )),
                "expired" => {
                    let elapsed = problem["expiresAt"]
                        .as_str()
                        .and_then(|date| chrono::DateTime::parse_from_rfc3339(date).ok())
                        .map(|date| {
                            (Utc::now().timestamp_millis() - date.timestamp_millis()).max(0)
                        })
                        .unwrap_or(0);
                    let ago = if elapsed >= 86_400_000 {
                        format!("{}d ago", elapsed / 86_400_000)
                    } else if elapsed >= 3_600_000 {
                        format!("{}h ago", elapsed / 3_600_000)
                    } else if elapsed >= 60_000 {
                        format!("{}m ago", elapsed / 60_000)
                    } else {
                        "just now".into()
                    };
                    Some(format!("Login expired {ago}. {remedy}"))
                }
                _ => None,
            }
        }
        _ => None,
    }
}
