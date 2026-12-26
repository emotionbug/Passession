//! Per-panel composer logic (the non-rendering half of Flutter `_AgentPanelState` for the
//! composer): target/draft identity, provider catalog and agent configuration, submission,
//! queue actions, delivery checks, attachments, autocomplete and forge auto-attach. The
//! widget in `ui/panel.rs` owns one controller per mounted instance.

use super::agent_form::*;
use super::attachments::*;
use super::autocomplete::*;
use super::drafts::*;
use super::forge::*;
use super::i18n::t;
use super::json::*;
use super::model_picks::{MODEL_PICKS_KEY, ModelPicks, ModelRef, record_recent, toggle_favorite};
use super::ops::UploadFile;
use super::service::{self, PanelNotice, SendJob, SendOrigin};
use crate::common::usage::UsageQuery;
use crate::common::{UiContext, UiEffect};
use makepad_widgets::makepad_draw::text::layouter::EditorChange;
use psess_gui_core::{CoreError, CoreEvent};
use serde_json::{Value, json};
use std::collections::{HashMap, VecDeque};
use std::rc::Rc;
use std::sync::Arc;

#[cfg(not(target_arch = "wasm32"))]
fn upload_file(file: SelectedFile) -> UploadFile {
    let mime = mime_type_for_path(&file.name).to_owned();
    UploadFile::from_path(file.path, file.name, mime, file.size)
}

#[cfg(target_arch = "wasm32")]
fn upload_file(file: SelectedFile) -> UploadFile {
    UploadFile::from(file)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum ComposerKind {
    #[default]
    Agent,
    Draft,
    ProviderSubagent,
}

#[derive(Clone, Debug, PartialEq, Default)]
pub struct ComposerTarget {
    pub kind: ComposerKind,
    pub host_id: String,
    pub workspace_id: String,
    pub cwd: String,
    /// Agent id, or the draft tab id for `Draft`.
    pub id: String,
    pub tab_key: String,
    pub data: Value,
}

impl ComposerTarget {
    pub fn draft_key(&self) -> String {
        let id = if self.id.is_empty() {
            "draft"
        } else {
            &self.id
        };
        draft_key(&self.host_id, &self.workspace_id, id)
    }
}

#[derive(Clone, Debug, Default)]
pub struct AgentSnapshot {
    pub agent: Arc<Value>,
    pub running: bool,
    pub execution_authorized: bool,
    pub has_pending_permissions: bool,
    pub(crate) reply_activity: Option<super::suggestions::Activity>,
}

impl AgentSnapshot {
    pub(crate) fn with_reply_context(mut self, timeline: &[Rc<Value>]) -> Self {
        if !self.running && !self.has_pending_permissions {
            self.reply_activity = super::suggestions::recent_activity(timeline);
        }
        self
    }
}

pub(in crate::features) fn can_recover_model(agent: &Value) -> bool {
    let preparation = get(agent, "preparation");
    get(preparation, "status") == "failed" && get(preparation, "recovery") == "select_model"
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ComposerCommand {
    Focus,
    Send,
    CycleMode,
    Interrupt,
}

/// What each panel-issued request was for.
#[derive(Clone, Debug)]
pub enum Tag {
    DaemonConfig,
    Providers,
    Commands {
        generation: u64,
    },
    Directory {
        generation: u64,
        query: String,
    },
    DraftFeatures {
        generation: u64,
    },
    CheckoutStatus,
    CheckoutForge,
    ForgeAuto {
        lookup: u64,
        index: usize,
        cwd: String,
    },
    ForgePicker {
        generation: u64,
    },
    AgentConfig {
        kind: String,
    },
    OmpPause,
    Archive {
        fresh: bool,
        config: Value,
    },
    Upload,
    Usage {
        refresh: Option<Value>,
    },
}

impl Tag {
    /// These reads are refreshed on reconnect. A send or a configuration
    /// change, in contrast, may already have taken effect on the old link.
    fn connection_read(&self) -> bool {
        matches!(
            self,
            Self::DaemonConfig
                | Self::Providers
                | Self::Commands { .. }
                | Self::DraftFeatures { .. }
        )
    }
}

/// Platform requests (clipboard, pickers, open URL).
#[derive(Clone, Debug)]
pub enum PlatformTag {
    Paste { silent: bool },
    Pick { images: bool },
    OpenUrl,
}

pub enum EditorInsert {
    Text(String),
    #[cfg(not(target_arch = "wasm32"))]
    FilePaths(String),
}

/// UI effects the widget applies after a controller call.
#[derive(Default)]
pub struct Outputs {
    /// This panel published its own text, so its editor is already current.
    pub edited: bool,
    /// Replace the editor text and put the caret at this byte offset.
    pub set_editor: Option<(Arc<str>, usize)>,
    /// Insert text at the caret.
    pub insert: Option<EditorInsert>,
    pub focus: bool,
    pub prompt_submitted: Option<String>,
    pub reload_agent: Option<String>,
    pub start_file_debounce: bool,
    pub start_forge_debounce: Option<bool>,
    pub redraw: bool,
}

pub struct Controller {
    pub panel: u64,
    pub target: ComposerTarget,
    pub key: String,
    pub agent: AgentSnapshot,
    pub initialized: bool,
    pub selected: bool,
    pub daemon_config: Value,
    /// Shared: the toolbar, the model sheet and control menus read it on every draw, and a
    /// catalog can hold hundreds of models.
    pub providers: Rc<[Value]>,
    pub providers_loaded: bool,
    pub profiles: Vec<Value>,
    pub commands: Vec<Value>,
    pub(super) command_provider: String,
    pub draft_features: Vec<Value>,
    draft_feature_config: Value,
    draft_paste_threshold: Option<u64>,
    pub command_generation: u64,
    pub feature_generation: u64,
    pub remote_url: Option<String>,
    pub forge: String,
    forge_loading: bool,
    pub autocomplete: ComposerAutocomplete,
    pub forge_auto: ForgeAutoAttach,
    /// Transient failure (Flutter `error` / `_showFailure`).
    pub error: Option<String>,
    pub checking: bool,
    /// The name of the file uploading now (Flutter `uploadName`), shown on one pending pill.
    pub uploading: Vec<String>,
    upload_request: Option<String>,
    /// Files of the selection still to upload, the outcomes so far and the draft they
    /// attach to.
    upload_queue: VecDeque<UploadFile>,
    upload_paste: Option<Arc<str>>,
    upload_errors: Vec<String>,
    upload_key: String,
    pub requests: HashMap<String, Tag>,
    pub platform_requests: HashMap<u64, PlatformTag>,
    /// Blob tokens → whether they came from a drop (images join the tray either way).
    pub blob_tokens: HashMap<u64, bool>,
    /// The editor text the controller last synced (Flutter `_syncingEditor` guard).
    pub editor_text: Arc<str>,
    pub fullscreen_open: bool,
    pub usage_reports: Vec<Value>,
    usage_seen: Vec<Value>,
    pub usage_settled: bool,
    pub usage_error: Option<String>,
    pub usage_refreshing: Vec<Value>,
    pub usage_refresh_failed: Vec<Value>,
    pub forge_picker_items: Rc<[Value]>,
    pub forge_picker_error: Option<String>,
    pub forge_picker_fetching: bool,
    forge_picker_generation: u64,
    providers_request_pending: bool,
    pending_forge_searches: Vec<ForgeSearch>,
    /// A send-now that first needed an exact receipt check (Flutter awaited it).
    pending_queue_now: Option<(Value, u64)>,
}

fn behavior_pref(ui: &UiContext) -> String {
    let saved = ui
        .preference("sendBehavior")
        .and_then(Value::as_str)
        .unwrap_or("steer");
    if matches!(saved, "interrupt" | "steer" | "queue") {
        saved.to_owned()
    } else {
        "steer".to_owned()
    }
}

impl Controller {
    pub fn new(panel: u64) -> Self {
        Self {
            panel,
            target: ComposerTarget::default(),
            key: String::new(),
            agent: AgentSnapshot::default(),
            initialized: false,
            selected: true,
            daemon_config: json!({}),
            providers: Rc::from([]),
            providers_loaded: false,
            profiles: Vec::new(),
            commands: Vec::new(),
            command_provider: String::new(),
            draft_features: Vec::new(),
            draft_feature_config: Value::Null,
            draft_paste_threshold: None,
            command_generation: 0,
            feature_generation: 0,
            remote_url: None,
            forge: "github".into(),
            forge_loading: false,
            autocomplete: ComposerAutocomplete::new(),
            forge_auto: ForgeAutoAttach::default(),
            error: None,
            checking: false,
            uploading: Vec::new(),
            upload_request: None,
            upload_queue: VecDeque::new(),
            upload_paste: None,
            upload_errors: Vec::new(),
            upload_key: String::new(),
            requests: HashMap::new(),
            platform_requests: HashMap::new(),
            blob_tokens: HashMap::new(),
            editor_text: Arc::default(),
            fullscreen_open: false,
            usage_reports: Vec::new(),
            usage_seen: Vec::new(),
            usage_settled: false,
            usage_error: None,
            usage_refreshing: Vec::new(),
            usage_refresh_failed: Vec::new(),
            forge_picker_items: Rc::from([]),
            forge_picker_error: None,
            forge_picker_fetching: false,
            forge_picker_generation: 0,
            providers_request_pending: false,
            pending_forge_searches: Vec::new(),
            pending_queue_now: None,
        }
    }

    pub fn is_draft(&self) -> bool {
        self.target.kind == ComposerKind::Draft
    }

    pub fn is_subagent(&self) -> bool {
        self.target.kind == ComposerKind::ProviderSubagent
    }

    pub fn is_sheet(&self) -> bool {
        s(get(&self.target.data, "paneHost")) == "sheet"
    }

    pub fn host(&self) -> &str {
        &self.target.host_id
    }

    pub fn connected(&self) -> bool {
        service::with(|svc| svc.connected(&self.target.host_id))
    }

    pub fn server_info(&self) -> Value {
        service::with(|svc| svc.server_info(&self.target.host_id))
    }

    pub fn supports(&self, feature: &str) -> bool {
        service::with(|svc| svc.supports(&self.target.host_id, feature))
    }

    pub fn draft(&self) -> Draft {
        service::with(|svc| svc.drafts.draft(&self.key).clone())
    }

    pub(super) fn draft_fields(&self) -> Rc<Value> {
        service::with(|svc| svc.drafts.draft(&self.key).fields.clone())
    }

    pub fn sending(&self) -> bool {
        service::with(|svc| svc.is_sending(&self.key))
    }

    pub fn active_send(&self) -> Option<String> {
        service::with(|svc| svc.active_send(&self.key).map(str::to_owned))
    }

    pub fn running(&self) -> bool {
        !self.is_draft() && (self.agent.running || self.sending())
    }

    pub(super) fn cancelling(&self) -> bool {
        !self.is_draft() && service::with(|svc| svc.stopping(self.host(), &self.target.id))
    }

    fn stop_generation(&self) -> u64 {
        service::with(|svc| svc.stop_generation(self.host(), &self.target.id))
    }

    fn can_follow_send(&self, draft: &Value) -> bool {
        if !self.running() {
            return false;
        }
        let awaiting_admission = |message: &Value| {
            let id = s(&message["messageId"]);
            !id.is_empty()
                && matches!(
                    s(&draft["receipts"][id]["phase"]),
                    "queued" | "preparing" | "dispatching" | "submitted"
                )
        };
        self.sending()
            || awaiting_admission(&draft["pending"])
            || list_ref(&draft["queue"]).iter().any(|q| {
                q["sendNext"] == true || (q["state"] == "unacknowledged" && awaiting_admission(q))
            })
    }

    fn awaiting_draft_features(&self) -> bool {
        self.is_draft() && self.draft_features.is_empty() && self.requests.values().any(
            |tag| matches!(tag, Tag::DraftFeatures { generation } if *generation == self.feature_generation)
        )
    }

    fn needs_feature_values(&self, ui: &UiContext, draft: &Value) -> bool {
        let config = &draft["config"];
        let provider = s(&config["provider"]);
        non_empty_obj(&config["featureValues"])
            || ui.preference(FORM_PREFERENCES_KEY).is_some_and(|prefs| {
                non_empty_obj(&prefs["providerPreferences"][provider]["featureValues"])
            })
    }

    pub(super) fn submission_blocked(&self, ui: &UiContext, draft: &Value) -> bool {
        !self.initialized
            || !self.connected()
            || self.execution_blocked()
            || (self.awaiting_draft_features() && self.needs_feature_values(ui, draft))
            || self.cancelling()
            || self.uploading()
            || non_empty_obj(&draft["failedMessage"])
            || ((self.sending()
                || non_empty_obj(&draft["pending"])
                || list_ref(&draft["queue"])
                    .iter()
                    .any(|q| q["state"] == "unacknowledged"))
                && !self.can_follow_send(draft))
    }

    /// Saved history stays readable while the provider prepares; sending waits for a live,
    /// ready agent.
    pub fn execution_blocked(&self) -> bool {
        !self.is_draft() && !self.agent.execution_authorized
    }

    pub(super) fn model_recovery(&self) -> bool {
        self.execution_blocked() && can_recover_model(&self.agent.agent)
    }

    /// input/state.ts resolveActiveSendBehavior.
    pub fn behavior(&self, ui: &UiContext) -> String {
        // A permission prompt holds the queue; it must not turn Queue into Interrupt.
        behavior_pref(ui)
    }

    pub fn form_preferences(&self, ui: &UiContext) -> Value {
        parse_form_preferences(ui.preference(FORM_PREFERENCES_KEY).unwrap_or(&Value::Null))
    }

    fn remember_preferences(&self, ui: &mut UiContext, next: Value) {
        ui.push(UiEffect::SetPreference {
            key: FORM_PREFERENCES_KEY.into(),
            value: next,
        });
    }

    /// This host's favorite and recent models (model sheet).
    pub fn model_picks(&self, ui: &UiContext) -> ModelPicks {
        ModelPicks::read(
            ui.preference(MODEL_PICKS_KEY).unwrap_or(&Value::Null),
            self.host(),
        )
    }

    pub fn toggle_favorite_model(&self, ui: &mut UiContext, model: &ModelRef) {
        let next = toggle_favorite(
            ui.preference(MODEL_PICKS_KEY).unwrap_or(&Value::Null),
            self.host(),
            model,
        );
        ui.push(UiEffect::SetPreference {
            key: MODEL_PICKS_KEY.into(),
            value: next,
        });
    }

    /// A model chosen in the sheet moves to the front of this host's recents; `previous`, the
    /// model in use until now, stays listed behind it.
    pub fn record_recent_model(
        &self,
        ui: &mut UiContext,
        previous: Option<&ModelRef>,
        model: &ModelRef,
    ) {
        let next = record_recent(
            ui.preference(MODEL_PICKS_KEY).unwrap_or(&Value::Null),
            self.host(),
            previous,
            model,
        );
        ui.push(UiEffect::SetPreference {
            key: MODEL_PICKS_KEY.into(),
            value: next,
        });
    }

    fn request(&mut self, ui: &mut UiContext, message: Value, response: &str, tag: Tag) -> String {
        let id = ui.core.request(&self.target.host_id, message, response);
        self.requests.insert(id.clone(), tag);
        id
    }

    fn fail(&mut self, message: impl Into<String>) {
        self.error = Some(message.into());
    }

    fn update_draft(&self, fields: Value) {
        service::with(|svc| {
            svc.drafts.update(&self.key, fields);
            svc.after_mutation();
        });
    }

    // ----- lifecycle -----

    pub fn set_target(&mut self, ui: &mut UiContext, target: ComposerTarget) -> Outputs {
        let mut out = Outputs::default();
        if target == self.target {
            return out;
        }
        let same_identity = target.host_id == self.target.host_id
            && target.workspace_id == self.target.workspace_id
            && target.id == self.target.id
            && target.kind == self.target.kind;
        let intent_changed =
            get(&target.data, "attachmentIntentId") != get(&self.target.data, "attachmentIntentId");
        if target.host_id != self.target.host_id {
            self.requests.retain(|_, tag| !tag.connection_read());
            self.daemon_config = json!({});
            self.profiles.clear();
        }
        let provider_scope_changed = target.host_id != self.target.host_id
            || provider_scope(&target.cwd) != provider_scope(&self.target.cwd);
        let directory_changed = self.target.cwd != target.cwd;
        if !same_identity || directory_changed {
            self.requests.retain(|_, tag| {
                !matches!(
                    tag,
                    Tag::Directory { .. }
                        | Tag::CheckoutStatus
                        | Tag::CheckoutForge
                        | Tag::ForgeAuto { .. }
                        | Tag::ForgePicker { .. }
                )
            });
            self.forge_auto = ForgeAutoAttach::default();
            self.pending_forge_searches.clear();
            self.remote_url = None;
            self.forge_loading = false;
            "github".clone_into(&mut self.forge);
            self.clear_forge_picker();
            if same_identity {
                self.autocomplete.can_load_files = !target.cwd.trim().is_empty();
                out.start_file_debounce = self.autocomplete.refresh_token();
                out.redraw = true;
            }
        }
        if provider_scope_changed || !same_identity {
            self.requests.retain(|_, tag| {
                !matches!(
                    tag,
                    Tag::Providers | Tag::DraftFeatures { .. } | Tag::Commands { .. }
                )
            });
            self.providers_request_pending = false;
            self.draft_feature_config = Value::Null;
            self.draft_features.clear();
            self.commands.clear();
            self.autocomplete.set_commands(Vec::new(), false, None);
            self.providers = Rc::from([]);
            self.providers_loaded = false;
        }
        self.target = target;
        self.key = self.target.draft_key();
        if same_identity {
            if intent_changed {
                self.target_attachments();
            }
            if provider_scope_changed && self.initialized {
                self.reload_providers(ui);
                self.load_commands(ui);
            }
            if directory_changed && self.initialized {
                self.load_remote_url(ui);
            }
            return out;
        }
        // Another window may still be consuming this usage stream.
        self.requests.retain(|_, tag| {
            !matches!(tag, Tag::OmpPause | Tag::Usage { .. })
                && !matches!(tag, Tag::AgentConfig { kind } if kind == "oauth_account")
        });
        self.agent = AgentSnapshot::default();
        self.pending_queue_now = None;
        self.checking = false;
        self.usage_seen.clear();
        self.usage_reports.clear();
        self.usage_settled = false;
        self.usage_error = None;
        self.usage_refresh_failed.clear();
        self.usage_refreshing.clear();
        // A picker or pending drop must never deliver client paths to another host.
        self.platform_requests.clear();
        self.blob_tokens.clear();
        self.cancel_uploads();
        self.initialized = false;
        self.autocomplete = ComposerAutocomplete::new();
        self.autocomplete.is_draft = self.is_draft();
        self.autocomplete.can_load_files = !self.target.cwd.trim().is_empty();
        self.error = None;
        self.initialize(ui, &mut out);
        if !self.initialized {
            self.sync_editor(&mut out);
        }
        // Equal bytes in another workspace must not carry over selection,
        // composition or an undo group owned by the previous editor.
        out.set_editor
            .get_or_insert_with(|| (self.editor_text.clone(), self.editor_text.len()));
        out
    }

    /// Flutter `_initialize`.
    fn initialize(&mut self, ui: &mut UiContext, out: &mut Outputs) {
        let loaded = service::with(|svc| svc.drafts.is_loaded());
        if !loaded {
            return;
        }
        let initial = self.draft();
        let draft = &initial.fields;
        if self.is_draft() && get(draft, "draft") != &Value::Bool(true) {
            // Only seed a new draft; reopening a deliberately cleared editor must
            // not resurrect the reviewed handoff text kept in the layout target.
            let mut fields = json!({"draft": true});
            if let Some(prompt) = get(&self.target.data, "reviewedPrompt").as_str() {
                fields["text"] = json!(prompt);
                if let Some(id) = self.target.data["handoffFrom"].as_str() {
                    fields["handoffFrom"] = json!(id);
                }
            }
            self.update_draft(fields);
        }
        if !non_empty_obj(get(draft, "config")) && get(&self.target.data, "config").is_object() {
            self.update_draft(json!({"config": get(&self.target.data, "config")}));
        }
        if initial.text().is_empty()
            && let Some(prompt) = get(&self.target.data, "initialPrompt").as_str()
        {
            self.update_draft(json!({"text": prompt}));
        }
        self.target_attachments();
        self.take_attachments();
        self.initialized = true;
        self.sync_editor(out);
        if let Some(error) = get(&self.target.data, "submissionError")
            .as_str()
            .map(str::to_owned)
        {
            self.fail(error);
        }
        self.load_host_metadata(ui);
    }

    fn load_host_metadata(&mut self, ui: &mut UiContext) {
        if !self.initialized || self.target.host_id.is_empty() || !self.connected() {
            return;
        }
        self.reload_daemon_config(ui);
        self.reload_providers(ui);
        // An unresolved draft will request commands with the selected model
        // when its catalog arrives, not once before and once after resolution.
        if !self.is_draft() || self.draft_fields()["configResolved"] == true {
            self.load_commands(ui);
        }
        if self.remote_url.is_none() {
            self.load_remote_url(ui);
        }
    }

    /// Called when drafts finish loading after the panel mounted.
    pub fn ensure_initialized(&mut self, ui: &mut UiContext) -> Outputs {
        let mut out = Outputs::default();
        if !self.initialized && !self.key.is_empty() {
            self.initialize(ui, &mut out);
        }
        out
    }

    fn target_attachments(&mut self) {
        let attachments = maps(get(&self.target.data, "attachments"));
        if attachments.is_empty() {
            return;
        }
        let intent = get(&self.target.data, "attachmentIntentId")
            .as_str()
            .map(str::to_owned)
            .unwrap_or_else(|| {
                format!(
                    "{}:{}",
                    self.target.tab_key,
                    serde_json::to_string(&attachments).unwrap_or_default()
                )
            });
        service::with(|svc| {
            svc.drafts
                .add_draft_attachments(&self.key, attachments, Some(&intent));
            svc.after_mutation();
        });
    }

    pub fn take_attachments(&mut self) {
        if self.is_subagent() || !self.selected {
            return;
        }
        service::with(|svc| {
            svc.drafts
                .take_attachments(&self.target.host_id, &self.target.workspace_id, &self.key);
            svc.after_mutation();
        });
    }

    /// Flutter `_draftChanged`: the editor follows external draft changes (restore, ACK,
    /// queued edit), never its own keystrokes.
    pub fn sync_editor(&mut self, out: &mut Outputs) {
        let text = service::with(|svc| svc.drafts.draft(&self.key).text_snapshot());
        if Arc::ptr_eq(&text, &self.editor_text) {
            return;
        }
        if text != self.editor_text {
            // An external replacement (including send) invalidates both
            // command and file completion ranges from the previous draft.
            self.autocomplete.update("", 0);
            self.forge_auto.invalidate_text();
            out.set_editor = Some((text.clone(), text.len()));
            out.redraw = true;
        }
        self.editor_text = text;
    }

    fn record_editor(&mut self, text: Arc<str>) {
        self.editor_text = text;
        service::with(|svc| {
            svc.drafts.edit_text(&self.key, self.editor_text.clone());
            svc.after_mutation();
        });
    }

    /// Flutter `_editorChanged`: the user's own edit.
    pub fn editor_changed(
        &mut self,
        text: Arc<str>,
        cursor: usize,
        change: Option<EditorChange>,
    ) -> Outputs {
        let unchanged = Arc::ptr_eq(&text, &self.editor_text)
            || match change {
                Some(edit) => {
                    text[edit.range(text.len())]
                        == self.editor_text[edit.range(self.editor_text.len())]
                }
                None => text == self.editor_text,
            };
        if unchanged {
            return self.cursor_moved(cursor);
        }
        self.record_editor(text);
        let mut out = self.cursor_moved(cursor);
        out.edited = true;
        self.sync_forge_auto_attach(&mut out, change);
        out
    }

    pub fn cursor_moved(&mut self, cursor: usize) -> Outputs {
        let mut out = Outputs::default();
        if self.autocomplete.update(&self.editor_text, cursor) {
            out.start_file_debounce = true;
        }
        out.redraw = true;
        out
    }

    // ----- configuration -----

    /// Flutter `_config`.
    pub fn config(&self) -> Value {
        if self.is_draft() {
            let draft = self.draft_fields();
            return merged(get(&draft, "config"), &json!({"cwd": self.target.cwd}));
        }
        let agent = &*self.agent.agent;
        let mut out = serde_json::Map::new();
        out.insert("provider".into(), get(agent, "provider").clone());
        out.insert("cwd".into(), json!(self.target.cwd));
        let runtime = &agent["runtimeInfo"];
        let live = &runtime["extra"]["ompThinkingOptions"];
        let known_session = live.is_array()
            && !self.model_recovery()
            && (agent["model"].is_null() || runtime["model"] == agent["model"]);
        let source = if known_session { runtime } else { agent };
        if source["model"].is_string() {
            out.insert("model".into(), source["model"].clone());
        }
        if known_session {
            out.insert("_ompThinkingOptions".into(), live.clone());
        }
        if runtime["extra"]["ompModelPreset"].is_string() {
            out.insert(
                "_ompModelPreset".into(),
                runtime["extra"]["ompModelPreset"].clone(),
            );
        }
        if !get(agent, "currentModeId").is_null() {
            out.insert("modeId".into(), get(agent, "currentModeId").clone());
        }
        if source["thinkingOptionId"].is_string() {
            out.insert(
                "thinkingOptionId".into(),
                source["thinkingOptionId"].clone(),
            );
        }
        let mut features = serde_json::Map::new();
        for feature in list_ref(&agent["features"]) {
            features.insert(owned(&feature["id"]), feature["value"].clone());
        }
        out.insert("featureValues".into(), Value::Object(features));
        Value::Object(out)
    }

    pub fn modes(&self) -> Vec<Value> {
        if !self.is_draft() {
            return maps(get(&self.agent.agent, "availableModes"));
        }
        let config = self.config();
        provider_entry(&self.providers, s(get(&config, "provider")))
            .map(|entry| maps(get(entry, "modes")))
            .unwrap_or_default()
    }

    pub fn features(&self) -> Vec<Value> {
        if self.is_draft() {
            self.draft_features.clone()
        } else {
            let mut features = maps(get(&self.agent.agent, "features"));
            for feature in &mut features {
                let (label, tip) = match s(&feature["id"]) {
                    "omp_plan_mode" => ("agentControls.omp.plan", "agentControls.omp.planHint"),
                    "fast_mode" if feature["value"] == true => {
                        let status = &self.agent.agent["runtimeInfo"]["extra"]["ompSession"];
                        let hint = if status["fastModeActive"] == false {
                            "agentControls.omp.fastInactive"
                        } else if status["fastModeSupported"] == false {
                            "agentControls.omp.fastForced"
                        } else {
                            continue;
                        };
                        feature["tooltip"] = json!(t(hint));
                        continue;
                    }
                    "precise_mode" => {
                        ("agentControls.omp.precise", "agentControls.omp.preciseHint")
                    }
                    "text_tool_calls" => (
                        "agentControls.omp.textToolCalls",
                        "agentControls.omp.textToolCallsHint",
                    ),
                    "wait_watchdog" => (
                        "agentControls.omp.watchdog",
                        "agentControls.omp.watchdogHint",
                    ),
                    _ => continue,
                };
                feature["label"] = json!(t(label));
                feature["tooltip"] = json!(t(tip));
            }
            features
        }
    }

    /// The host's agent profiles (daemon config); refetched when the model sheet opens so
    /// profiles saved in settings show up.
    pub fn reload_daemon_config(&mut self, ui: &mut UiContext) {
        if !self.connected()
            || self
                .requests
                .values()
                .any(|t| matches!(t, Tag::DaemonConfig))
        {
            return;
        }
        self.request(
            ui,
            json!({"type": "get_daemon_config_request"}),
            "get_daemon_config_response",
            Tag::DaemonConfig,
        );
    }

    pub fn reload_providers(&mut self, ui: &mut UiContext) {
        if self.providers_request_pending || !self.connected() {
            return;
        }
        self.providers_request_pending = true;
        let id = service::with(|svc| {
            svc.request_providers(&ui.core, &self.target.host_id, &self.target.cwd)
        });
        self.requests.insert(id, Tag::Providers);
    }

    /// use-providers-snapshot.ts refetchIfStale on selector open.
    pub fn refetch_if_loading(&mut self, ui: &mut UiContext) {
        let config = self.config();
        let entry = provider_entry(&self.providers, s(get(&config, "provider")));
        if entry.is_none_or(|e| s(get(e, "status")) == "loading") {
            self.reload_providers(ui);
        }
    }

    fn set_providers(&mut self, ui: &mut UiContext, providers: Vec<Value>) {
        let selected = s(&self.draft_feature_config["provider"]);
        if !selected.is_empty()
            && provider_entry(&self.providers, selected) != provider_entry(&providers, selected)
        {
            self.draft_feature_config = Value::Null;
        }
        self.providers = providers.into();
        self.providers_loaded = true;
        if self.is_draft() {
            self.resolve_draft_config(ui);
            self.refresh_draft_features(ui);
        }
    }

    /// use-agent-form-state.ts: a draft's selection resolves once the catalog is known.
    fn resolve_draft_config(&mut self, ui: &mut UiContext) {
        let draft = self.draft_fields();
        if draft["configResolved"] == true {
            return;
        }
        let resolved = resolve_initial_agent_config(
            get(&draft, "config"),
            &self.form_preferences(ui),
            &self.providers,
        );
        let selected = resolved["provider"].is_string();
        self.update_draft(json!({"config": merged(&resolved, &json!({"cwd": self.target.cwd})), "configResolved": selected}));
        self.load_commands(ui);
    }

    /// Flutter `_saveConfig`.
    pub fn save_config(&mut self, ui: &mut UiContext, value: Value) -> Outputs {
        let mut out = Outputs::default();
        let preferences = self.form_preferences(ui);
        let previous = self.config();
        if self.is_draft() {
            let mut next = value.clone();
            let provider = s(get(&value, "provider"));
            if !provider.is_empty()
                && (get(&value, "provider") != get(&previous, "provider")
                    || get(&value, "model") != get(&previous, "model"))
            {
                next = merged(
                    &apply_user_model_choice(
                        &previous,
                        provider,
                        s(get(&value, "model")),
                        &preferences,
                        &self.providers,
                    ),
                    &json!({"cwd": self.target.cwd}),
                );
            }
            self.update_draft(json!({"config": next, "configResolved": true}));
            self.remember_preferences(ui, remember_user_selection(&preferences, &previous, &next));
            self.refresh_draft_features(ui);
            self.load_commands(ui);
            out.redraw = true;
            return out;
        }
        let provider = owned(get(&self.agent.agent, "provider"));
        if s(get(&value, "provider")) != provider {
            self.fail("A running session cannot change provider. Fork into a new session instead.");
            out.redraw = true;
            return out;
        }
        let mut remembered = preferences.clone();
        let mut requests: Vec<(&str, Value)> = Vec::new();
        let model = owned(get(&value, "model"));
        let recovery = self.model_recovery();
        if self.execution_blocked() && (!recovery || model.is_empty() || !self.connected()) {
            return out;
        }
        if get(&value, "model") != get(&previous, "model") {
            if !model.is_empty() {
                remembered = merge_provider_preferences(
                    &remembered,
                    &provider,
                    ProviderPrefsUpdate {
                        model: Some(&model),
                        ..Default::default()
                    },
                );
            }
            requests.push(("set_agent_model", json!({"modelId": get(&value, "model")})));
        }
        if !recovery && get(&value, "modeId") != get(&previous, "modeId") {
            let mode = owned(get(&value, "modeId"));
            remembered = merge_provider_preferences(
                &remembered,
                &provider,
                ProviderPrefsUpdate {
                    mode: (!mode.is_empty()).then_some(mode.as_str()),
                    ..Default::default()
                },
            );
            requests.push(("set_agent_mode", json!({"modeId": mode})));
        }
        // The picker omits the previous model's effort. Only an explicit
        // selection (including null) should override the provider's choice.
        if !recovery
            && (value["model"] == previous["model"] || value.get("thinkingOptionId").is_some())
            && get(&value, "thinkingOptionId") != get(&previous, "thinkingOptionId")
        {
            let thinking = owned(get(&value, "thinkingOptionId"));
            let runtime_model = owned(get(get(&self.agent.agent, "runtimeInfo"), "model"));
            let active_model = s_or(get(&value, "model"), &runtime_model).to_owned();
            if !active_model.is_empty() {
                let mut map = serde_json::Map::new();
                map.insert(active_model.clone(), json!(thinking));
                remembered = merge_provider_preferences(
                    &remembered,
                    &provider,
                    ProviderPrefsUpdate {
                        model: Some(&active_model),
                        thinking_by_model: Some(map),
                        ..Default::default()
                    },
                );
            }
            requests.push((
                "set_agent_thinking",
                json!({"thinkingOptionId": get(&value, "thinkingOptionId")}),
            ));
        }
        let before = obj(get(&previous, "featureValues"));
        if let Some(after) = get(&value, "featureValues")
            .as_object()
            .filter(|_| !recovery)
        {
            for (id, feature_value) in after {
                if before.get(id) == Some(feature_value) {
                    continue;
                }
                if !matches!(
                    id.as_str(),
                    "omp_plan_mode" | "precise_mode" | "text_tool_calls" | "wait_watchdog"
                ) {
                    let mut map = serde_json::Map::new();
                    map.insert(id.clone(), feature_value.clone());
                    remembered = merge_provider_preferences(
                        &remembered,
                        &provider,
                        ProviderPrefsUpdate {
                            feature_values: Some(map),
                            ..Default::default()
                        },
                    );
                }
                requests.push((
                    "set_agent_feature",
                    json!({"featureId": id, "value": feature_value}),
                ));
            }
        }
        if requests.is_empty() {
            return out;
        }
        if recovery {
            service::with(|svc| svc.hold_queue(self.host(), &self.target.id));
        }
        self.remember_preferences(ui, remembered);
        for (kind, fields) in requests {
            let message = merged(
                &fields,
                &json!({"type": format!("{kind}_request"), "agentId": self.target.id}),
            );
            self.request(
                ui,
                message,
                &format!("{kind}_response"),
                Tag::AgentConfig { kind: kind.into() },
            );
        }
        out.redraw = true;
        out
    }

    /// Flutter `_applyProfile`.
    pub fn apply_profile(&mut self, ui: &mut UiContext, profile: &Value) -> Outputs {
        let mut out = Outputs::default();
        let preferences = self.form_preferences(ui);
        let mut materialized = serde_json::Map::new();
        for key in ["provider", "model", "modeId", "thinkingOptionId"] {
            materialized.insert(key.into(), json!(s(get(profile, key)).trim()));
        }
        materialized.insert(
            "featureValues".into(),
            Value::Object(obj(get(profile, "featureValues"))),
        );
        let materialized = Value::Object(materialized);
        if self.is_draft() {
            let previous = self.config();
            let next = merged(
                &apply_profile_choice(&materialized, &preferences, &self.providers),
                &json!({"cwd": self.target.cwd}),
            );
            self.update_draft(json!({"config": next, "configResolved": true}));
            self.remember_preferences(
                ui,
                remember_profile_selection(
                    &preferences,
                    s(get(&previous, "provider")),
                    &self.providers,
                    &next,
                    get(&materialized, "featureValues"),
                ),
            );
            self.refresh_draft_features(ui);
            self.load_commands(ui);
            out.redraw = true;
            return out;
        }
        if self.execution_blocked() {
            return out;
        }
        let provider = owned(get(&self.agent.agent, "provider"));
        let Some(entry) = provider_entry(&self.providers, &provider) else {
            return out;
        };
        if s(get(&materialized, "provider")) != provider {
            return out;
        }
        let model = owned(get(&materialized, "model"));
        let mut mode = owned(get(&materialized, "modeId"));
        if !mode.is_empty()
            && !list_ref(get(entry, "modes"))
                .iter()
                .any(|m| s(get(m, "id")) == mode)
        {
            mode.clear();
        }
        let thinking = owned(get(&materialized, "thinkingOptionId"));
        let features = obj(get(&materialized, "featureValues"));
        let mut thinking_map = serde_json::Map::new();
        if !model.is_empty() && !thinking.is_empty() {
            thinking_map.insert(model.clone(), json!(thinking));
        }
        self.remember_preferences(
            ui,
            merge_provider_preferences(
                &preferences,
                &provider,
                ProviderPrefsUpdate {
                    model: (!model.is_empty()).then_some(model.as_str()),
                    clear_mode: mode.is_empty(),
                    mode: (!mode.is_empty()).then_some(mode.as_str()),
                    thinking_by_model: (!thinking_map.is_empty()).then_some(thinking_map),
                    feature_values: (!features.is_empty()).then(|| features.clone()),
                },
            ),
        );
        let mut config = serde_json::Map::new();
        if !model.is_empty() {
            config.insert("modelId".into(), json!(model));
        }
        if !mode.is_empty() {
            config.insert("modeId".into(), json!(mode));
        }
        if !thinking.is_empty() {
            config.insert("thinkingOptionId".into(), json!(thinking));
        }
        if !features.is_empty() {
            config.insert("featureValues".into(), Value::Object(features));
        }
        self.request(
            ui,
            json!({"type": "agent.config.apply.request", "agentId": self.target.id, "config": config}),
            "agent.config.apply.response",
            Tag::AgentConfig { kind: "agent.config.apply".into() },
        );
        out.redraw = true;
        out
    }

    /// Flutter `_cycleMode` (message-input.mode-cycle).
    pub fn cycle_mode(&mut self, ui: &mut UiContext) -> Outputs {
        let modes = self.modes();
        if modes.is_empty() {
            self.fail(t("composer.errors.noModes"));
            return Outputs {
                redraw: true,
                ..Default::default()
            };
        }
        let config = self.config();
        let default = provider_entry(&self.providers, s(&config["provider"]))
            .map(|entry| s(&entry["defaultModeId"]))
            .unwrap_or_default();
        let index = selected_mode(&modes, s(&config["modeId"]), default)
            .and_then(|selected| modes.iter().position(|m| m["id"] == selected["id"]));
        let next = &modes[index.map(|i| (i + 1) % modes.len()).unwrap_or(0)];
        self.save_config(ui, merged(&config, &json!({"modeId": get(next, "id")})))
    }

    /// use-draft-agent-features.ts: features for the draft's effective selection.
    pub fn refresh_draft_features(&mut self, ui: &mut UiContext) {
        let config = self.config();
        if s(&config["provider"]).is_empty() || !self.connected() {
            self.feature_generation += 1;
            self.draft_feature_config = Value::Null;
            self.draft_features.clear();
            return;
        }
        let mut effective = effective_submit_config(&config, &self.providers);
        remove(&mut effective, "featureValues");
        // An empty feature list is a valid response, not a cache miss.
        if self.draft_feature_config == effective {
            return;
        }
        self.draft_features.clear();
        self.draft_paste_threshold = None;
        self.draft_feature_config = effective;
        self.feature_generation += 1;
        let generation = self.feature_generation;
        self.request(
            ui,
            json!({"type": "list_provider_features_request", "draftConfig": self.draft_feature_config}),
            "list_provider_features_response",
            Tag::DraftFeatures { generation },
        );
    }

    /// use-agent-commands-query.
    pub fn load_commands(&mut self, ui: &mut UiContext) {
        self.command_generation += 1;
        if self.is_subagent() || !self.connected() || self.execution_blocked() {
            return;
        }
        let config = self.config();
        let provider = s(get(&config, "provider"));
        if self.command_provider != provider {
            self.command_provider = provider.to_owned();
            self.commands.clear();
        }
        let empty_provider = provider.is_empty();
        self.autocomplete.is_draft = self.is_draft();
        self.autocomplete.draft_empty_key = (self.is_draft() && empty_provider)
            .then_some("agentAutocomplete.chooseModelForCommands");
        if self.is_draft() && empty_provider {
            self.autocomplete.set_commands(Vec::new(), false, None);
            return;
        }
        let commands = self.commands.clone();
        let loading = commands.is_empty();
        self.autocomplete.set_commands(commands, loading, None);
        let generation = self.command_generation;
        let mut message = json!({"type": "list_commands_request", "agentId": if self.is_draft() { "draft".to_owned() } else { self.target.id.clone() }});
        if self.is_draft() {
            set(&mut message, "draftConfig", config);
        }
        self.request(
            ui,
            message,
            "list_commands_response",
            Tag::Commands { generation },
        );
    }

    /// The 180ms debounce for the @mention lookup elapsed.
    pub fn fetch_files(&mut self, ui: &mut UiContext) {
        let Some((generation, query)) = self.autocomplete.pending_file_fetch() else {
            return;
        };
        self.request(
            ui,
            json!({"type": "directory_suggestions_request", "cwd": self.target.cwd, "query": query, "limit": 50, "includeFiles": true, "includeDirectories": true}),
            "directory_suggestions_response",
            Tag::Directory { generation, query },
        );
    }

    /// An autocomplete row was chosen.
    pub fn apply_autocomplete(
        &mut self,
        ui: &mut UiContext,
        option: &AutocompleteOption,
    ) -> Outputs {
        let draft = self.draft_fields();
        let has_attachments =
            non_empty_list(get(&draft, "attachments")) || non_empty_list(get(&draft, "images"));
        if option.client_command && !has_attachments && !self.is_draft() {
            return self.client_command(ui, &format!("/{}", option.id));
        }
        let mut out = Outputs::default();
        if let Some((next, caret)) = self.autocomplete.applied(&self.editor_text, option) {
            self.autocomplete.update("", 0);
            self.record_editor(next.into());
            out.edited = true;
            out.set_editor = Some((self.editor_text.clone(), caret));
            self.sync_forge_auto_attach(&mut out, None);
            out.focus = true;
            out.redraw = true;
        }
        out
    }

    // ----- forge -----

    fn load_remote_url(&mut self, ui: &mut UiContext) {
        let cwd = self.target.cwd.trim().to_owned();
        if self.is_subagent() || cwd.is_empty() || !self.connected() {
            return;
        }
        self.request(
            ui,
            json!({"type": "checkout_status_request", "cwd": cwd}),
            "checkout_status_response",
            Tag::CheckoutStatus,
        );
    }

    pub fn ensure_forge(&mut self, ui: &mut UiContext) {
        if self.forge_loading || self.target.cwd.trim().is_empty() || !self.connected() {
            return;
        }
        self.forge_loading = true;
        self.request(
            ui,
            json!({"type": "checkout_pr_status_request", "cwd": self.target.cwd}),
            "checkout_pr_status_response",
            Tag::CheckoutForge,
        );
    }

    fn sync_forge_auto_attach(&mut self, out: &mut Outputs, change: Option<EditorChange>) {
        if self.is_subagent() || !self.initialized {
            return;
        }
        let draft = self.draft_fields();
        let effects = self.forge_auto.update(ForgeInput {
            text: &self.editor_text,
            change,
            remote_url: self.remote_url.as_deref(),
            attachments: list_ref(&draft["attachments"]),
            connected: self.connected(),
            server_id: &self.target.host_id,
            cwd: &self.target.cwd,
        });
        self.apply_forge_effects(effects, out);
    }

    fn apply_forge_effects(&mut self, effects: ForgeEffects, out: &mut Outputs) {
        if effects.start_timer {
            out.start_forge_debounce = Some(true);
        } else if effects.cancel_timer {
            out.start_forge_debounce = Some(false);
        }
        for item in effects.attach {
            self.auto_attach_forge(&item);
            out.redraw = true;
        }
        self.pending_forge_searches.extend(effects.searches);
    }

    /// forge-auto-attach.ts drainOutcomes → toggleForgeAttachment.
    fn auto_attach_forge(&mut self, item: &Value) {
        let current = maps(get(&self.draft_fields(), "attachments"));
        let key = forge_item_key(item);
        if current
            .iter()
            .any(|a| forge_attachment_key(a).as_deref() == Some(key.as_str()))
        {
            return;
        }
        let legacy = uses_legacy_forge(&self.server_info());
        let mut next = current;
        next.push(forge_attachment(item, legacy));
        self.update_draft(json!({"attachments": next}));
    }

    pub fn forge_timer_fired(&mut self, ui: &mut UiContext) -> Outputs {
        let mut out = Outputs::default();
        let effects = self.forge_auto.timer_fired();
        self.apply_forge_effects(effects, &mut out);
        self.issue_forge_searches(ui);
        out
    }

    fn issue_forge_searches(&mut self, ui: &mut UiContext) {
        let legacy = uses_legacy_forge(&self.server_info());
        for search in std::mem::take(&mut self.pending_forge_searches) {
            let (message, response) = forge_search_request(legacy, &search.cwd, &search.query);
            self.request(
                ui,
                message,
                response,
                Tag::ForgeAuto {
                    lookup: search.lookup,
                    index: search.index,
                    cwd: search.cwd,
                },
            );
        }
    }

    fn clear_forge_picker(&mut self) {
        self.forge_picker_generation += 1;
        self.forge_picker_items = Rc::from([]);
        self.forge_picker_fetching = false;
        self.forge_picker_error = None;
    }

    /// Retire both visible results and in-flight requests before the debounce.
    pub(super) fn start_forge_picker(&mut self) {
        self.clear_forge_picker();
        self.forge_picker_fetching = !self.target.cwd.trim().is_empty();
    }

    pub fn search_forge_picker(&mut self, ui: &mut UiContext, query: &str) {
        if !self.forge_picker_fetching {
            return;
        }
        let legacy = uses_legacy_forge(&self.server_info());
        let (message, response) = forge_search_request(legacy, &self.target.cwd, query);
        let generation = self.forge_picker_generation;
        self.request(ui, message, response, Tag::ForgePicker { generation });
    }

    /// handleToggleGithubItem: choosing an attached item removes it, otherwise attaches.
    pub fn toggle_forge_item(&mut self, item: &Value) -> Outputs {
        let key = forge_item_key(item);
        let mut current = maps(get(&self.draft_fields(), "attachments"));
        let index = current
            .iter()
            .position(|a| forge_labels(a).is_some() && forge_item_key(a) == key);
        match index {
            Some(index) => {
                let removed = current.remove(index);
                self.forge_auto.mark_removed(&removed);
            }
            None => current.push(forge_attachment(
                item,
                uses_legacy_forge(&self.server_info()),
            )),
        }
        self.update_draft(json!({"attachments": current}));
        Outputs {
            focus: true,
            redraw: true,
            ..Default::default()
        }
    }

    pub fn attached_forge_keys(&self) -> Vec<String> {
        list_ref(&self.draft_fields()["attachments"])
            .iter()
            .filter(|a| forge_labels(a).is_some())
            .map(forge_item_key)
            .collect()
    }

    // ----- attachments -----

    pub fn remove_image(&mut self, index: usize) {
        let mut images = maps(get(&self.draft_fields(), "images"));
        if index < images.len() {
            images.remove(index);
            self.update_draft(json!({"images": images}));
        }
    }

    pub fn remove_attachment(&mut self, index: usize) {
        let mut attachments = maps(get(&self.draft_fields(), "attachments"));
        if index < attachments.len() {
            // markForgeAttachmentRemoved: a removed reference never re-attaches.
            let removed = attachments.remove(index);
            self.forge_auto.mark_removed(&removed);
            self.update_draft(json!({"attachments": attachments}));
        }
    }

    pub fn add_images(&mut self, images: Vec<Value>) {
        if images.is_empty() {
            return;
        }
        let mut current = maps(get(&self.draft_fields(), "images"));
        current.extend(images);
        self.update_draft(json!({"images": current}));
    }

    /// Leave the event with TextInput unless this exact composer can take
    /// ownership of the paste. Neither keystrokes nor IME edits come here.
    pub(super) fn paste_text(
        &mut self,
        ui: &mut UiContext,
        event: &makepad_widgets::TextInputEvent,
    ) -> bool {
        if !self.initialized
            || self.is_subagent()
            || !self.connected()
            || !self.supports("ompPasteFiles")
        {
            return false;
        }
        let threshold = if self.is_draft() {
            if self.draft_feature_config.is_null() {
                return false;
            }
            self.draft_paste_threshold
        } else {
            self.agent.agent["runtimeInfo"]["extra"]["ompPasteAutoFileThreshold"].as_u64()
        };
        let Some(file) = UploadFile::from_paste(event, threshold) else {
            return false;
        };
        self.upload(ui, vec![file]);
        true
    }

    /// Ctrl/Cmd+V already delivers text natively, so a missing image is silent.
    pub fn paste_image(&mut self, silent: bool) {
        if let Some(platform) = psess_gui_platform::platform() {
            self.platform_requests.insert(
                platform.read_clipboard_images(),
                PlatformTag::Paste { silent },
            );
        }
    }

    pub fn pick_files(&mut self, images: bool) {
        if let Some(platform) = psess_gui_platform::platform() {
            let id = platform.pick_files(psess_gui_platform::PickFilesOptions {
                multiple: true,
                images_only: images,
                title: None,
            });
            self.platform_requests
                .insert(id, PlatformTag::Pick { images });
        }
    }

    pub fn open_url(&mut self, url: &str) {
        let valid = url.starts_with("https://") || url.starts_with("http://");
        if !valid {
            self.fail(t("composer.errors.attachmentUrl"));
            return;
        }
        if let Some(platform) = psess_gui_platform::platform() {
            let id = platform.open_external(url);
            self.platform_requests.insert(id, PlatformTag::OpenUrl);
        }
    }

    /// composer/index.tsx `useFileDrop(…, { disabled: isSubmitLoadingVisible })`: files
    /// cannot be dropped while a message is submitting (the submit path clears and restores
    /// the attachments) or while files are uploading, counting a drop that is still being
    /// inspected. The host's drop zone refuses the drag then.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn accepts_file_drop(&self) -> bool {
        self.initialized
            && !self.is_subagent()
            && !self.sending()
            && !self.uploading()
            && !self.blob_tokens.values().any(|dropped| *dropped)
    }

    /// Remote drops need inspection before routing to the image tray or upload.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn drop_paths(&mut self, paths: Vec<std::path::PathBuf>) {
        if paths.is_empty() || !self.accepts_file_drop() {
            return;
        }
        let token = service::with(|svc| svc.stat_paths(self.panel, paths));
        self.blob_tokens.insert(token, true);
    }

    /// Picked files: all images (image picker) or all uploads (file picker).
    pub fn picked_files(&mut self, ui: &mut UiContext, files: Vec<SelectedFile>, images: bool) {
        if files.is_empty() {
            return;
        }
        if images {
            let token = service::with(|svc| svc.import_images(self.panel, files));
            self.blob_tokens.insert(token, false);
            return;
        }
        self.upload(ui, files.into_iter().map(upload_file).collect());
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub fn files_stat(&mut self, ui: &mut UiContext, files: Vec<super::blobs::StatFile>) {
        let (images, uploads): (Vec<_>, Vec<_>) = files.into_iter().partition(|f| f.is_image);
        if !images.is_empty() {
            let list = images.into_iter().map(|f| f.file).collect();
            let token = service::with(|svc| svc.import_images(self.panel, list));
            self.blob_tokens.insert(token, true);
        }
        if !uploads.is_empty() {
            self.upload(
                ui,
                uploads.into_iter().map(|f| upload_file(f.file)).collect(),
            );
        }
    }

    /// actions.ts uploadFileAttachments.
    fn upload(&mut self, ui: &mut UiContext, mut files: Vec<UploadFile>) {
        super::ops::keep_uploadable_files(ui, &mut files);
        if files.is_empty() {
            return;
        }
        if !self.connected() {
            ui.toast(t("composer.errors.hostDisconnected"), true);
            return;
        }
        if self.uploading() {
            self.upload_queue.extend(files);
            return;
        }
        self.upload_key = self.key.clone();
        self.upload_queue = files.into();
        self.upload_next(ui);
    }

    /// Upload the next file of the selection (Flutter `_uploadFiles`: one file at a time,
    /// its name on the pending pill).
    fn upload_next(&mut self, ui: &mut UiContext) {
        let Some(job) = self.upload_queue.pop_front() else {
            return;
        };
        self.uploading = vec![job.name.clone()];
        self.upload_paste = job.paste_text();
        let id = ui.core.operation(&self.target.host_id, move |client| {
            super::ops::upload_files(client, vec![job])
        });
        self.upload_request = Some(id.clone());
        self.requests.insert(id, Tag::Upload);
    }

    /// The clipboard may already have changed. Keep the bytes until the
    /// host replies; on cancellation restore them only to their own draft.
    pub(super) fn cancel_uploads(&mut self) {
        let Some(id) = self.upload_request.take() else {
            return;
        };
        self.requests.remove(&id);
        service::with(|svc| {
            if let Some(core) = svc.core() {
                core.cancel_request(&id);
            }
            let pastes = self
                .upload_paste
                .take()
                .into_iter()
                .chain(self.upload_queue.iter().filter_map(UploadFile::paste_text));
            for text in pastes {
                svc.drafts
                    .append_shared(&self.upload_key, &text, vec![], vec![]);
            }
            svc.after_mutation();
        });
        self.uploading.clear();
        self.upload_queue.clear();
        self.upload_errors.clear();
        self.upload_key.clear();
    }

    pub fn uploading(&self) -> bool {
        !self.uploading.is_empty()
    }

    // ----- submission -----

    /// Flutter `_submit`. `retry`: resend this exact failed/unknown message.
    pub fn submit(
        &mut self,
        ui: &mut UiContext,
        retry: Option<Value>,
        override_behavior: Option<&str>,
    ) -> Outputs {
        let mut out = Outputs {
            redraw: true,
            ..Default::default()
        };
        if self.is_subagent()
            || !self.initialized
            || self.uploading()
            || self.cancelling()
            || self.execution_blocked()
        {
            return out;
        }
        let current = self.draft();
        let stale = retry.is_none() && self.editor_text.as_ref() != current.text();
        let draft = current.fields;
        if retry.is_none() && !self.has_message(&draft) {
            return out;
        }
        if stale {
            // Another view submitted or changed this draft before our next draw.
            self.sync_editor(&mut out);
            return out;
        }
        if retry.is_none() && self.submission_blocked(ui, &draft) {
            self.fail(t("composer.delivery.blocked"));
            return out;
        }
        if let Some(retry) = &retry {
            if self.sending() || !self.connected() {
                return out;
            }
            let receipt = get(get(&draft, "receipts"), s(get(retry, "messageId"))).clone();
            if !self.is_draft()
                && self.supports("agentMessageReceipts")
                && !receipt_can_retry(&receipt)
            {
                return out;
            }
        }
        if self.is_draft() {
            let config = self.config();
            let connected = self.connected();
            let needs_features =
                self.needs_feature_values(ui, &draft) && !non_empty_obj(&draft["creationRequest"]);
            if needs_features && self.draft_feature_config.is_null() && self.providers_loaded {
                self.refresh_draft_features(ui);
            }
            if let Some(blocker) = draft_submission_blocker(
                &config,
                &self.providers,
                connected,
                (!self.providers_loaded && connected)
                    || (needs_features && self.awaiting_draft_features()),
            ) {
                self.update_draft(json!({"sendError": t(blocker), "sendErrorMessageId": null}));
                return out;
            }
        }
        if retry.is_none() && !self.is_draft() {
            let has_attachments =
                non_empty_list(get(&draft, "attachments")) || non_empty_list(get(&draft, "images"));
            if let Some(command) = resolve_client_slash_command(&self.editor_text, has_attachments)
            {
                return self.client_command(ui, &format!("/{command}"));
            }
        }
        let choice = override_behavior
            .map(str::to_owned)
            .unwrap_or_else(|| self.behavior(ui));
        let retrying = retry.is_some();
        let message = retry.unwrap_or_else(|| {
            let mut message = service::with(|svc| svc.drafts.snapshot(&self.key));
            message["activeTurnBehavior"] = json!(if choice == "interrupt" {
                "interrupt"
            } else {
                "steer"
            });
            message
        });
        self.error = None;
        if self.running() && !retrying && (choice == "queue" || self.can_follow_send(&draft)) {
            let queue = enqueue(&draft, message, choice != "queue");
            drop(draft);
            self.update_draft(json!({"queue": queue, "text": "", "attachments": [], "images": []}));
            self.sync_editor(&mut out);
            return out;
        }
        drop(draft);
        // Submitted content stays with its exact request, separate from later edits.
        let mut fields = json!({
            "pending": merged(&message, &json!({"createdAt": super::ops::now_rfc3339()})),
            "sendError": null,
            "sendErrorMessageId": null,
        });
        if retrying {
            set(&mut fields, "failedMessage", Value::Null);
        } else {
            set(&mut fields, "text", json!(""));
            set(&mut fields, "attachments", json!([]));
            set(&mut fields, "images", json!([]));
        }
        service::with(|svc| svc.drafts.update(&self.key, fields));
        if self.is_draft() {
            self.create(ui, message);
        } else {
            let job = SendJob {
                host: self.target.host_id.clone(),
                key: self.key.clone(),
                agent_id: self.target.id.clone(),
                message,
                origin: SendOrigin::Pending,
                panel: Some(self.panel),
            };
            service::with(|svc| svc.start_send(job));
        }
        self.sync_editor(&mut out);
        out
    }

    /// Flutter `_create`.
    fn create(&mut self, ui: &mut UiContext, message: Value) {
        let mut config = effective_submit_config(&self.config(), &self.providers);
        let provider = owned(get(&config, "provider"));
        let preferences = self.form_preferences(ui);
        let local = get(&config, "featureValues").clone();
        remove(&mut config, "featureValues");
        let feature_values = resolve_feature_values(
            &self.draft_features,
            &remembered_feature_values(&preferences, &provider),
            &local,
        );
        if non_empty_obj(&feature_values) {
            set(&mut config, "featureValues", feature_values);
        }
        if provider.is_empty() {
            service::with(|svc| {
                svc.drafts.fail_send(
                    &self.key,
                    &message,
                    &t("composer.errors.selectProvider"),
                    true,
                );
                svc.after_mutation();
            });
            return;
        }
        self.remember_preferences(
            ui,
            remember_submitted_selection(&preferences, &config, &self.providers),
        );
        service::with(|svc| {
            svc.start_creation(&self.target, &self.key, Some(self.panel), message, config)
        });
    }

    /// input/state.ts runAlternateSendAction.
    pub fn alternate_send(&mut self, ui: &mut UiContext) -> Outputs {
        if self.behavior(ui) == "queue" {
            self.submit(ui, None, Some("interrupt"))
        } else {
            self.submit(ui, None, Some("queue"))
        }
    }

    /// Flutter `_queueNow` (send-now on a queued row).
    pub fn queue_now(&mut self, ui: &mut UiContext, message: &Value) -> Outputs {
        let out = Outputs {
            redraw: true,
            ..Default::default()
        };
        if self.sending()
            || self.cancelling()
            || !self.connected()
            || self.checking
            || self.execution_blocked()
            || non_empty_obj(&self.draft_fields()["pending"])
        {
            return out;
        }
        let id = owned(get(message, "messageId"));
        if service::with(|svc| svc.drafts.is_dismissed(&self.key, &id)) {
            return out;
        }
        let attempted = get(message, "deliveryAttempted") == &Value::Bool(true)
            || matches!(
                s(get(message, "state")),
                "sending" | "unacknowledged" | "rejected"
            );
        if attempted && self.supports("agentMessageReceipts") {
            let receipt = get(get(&self.draft_fields(), "receipts"), &id).clone();
            if !receipt_can_retry(&receipt) {
                // Check the exact outcome first; continue only when the host says the
                // message was not delivered and may be retried.
                self.pending_queue_now = Some((message.clone(), self.stop_generation()));
                self.check_delivery(message, false);
                return out;
            }
        }
        let mut queue = maps(get(&self.draft_fields(), "queue"));
        let Some(index) = queue.iter().position(|q| s(get(q, "messageId")) == id) else {
            return out;
        };
        if s(get(&queue[index], "state")) == "sending" {
            return out;
        }
        // index.tsx handleSendQueuedNow: steer with the steer preference, else interrupt.
        let behavior = if queue[index]["sendNext"] == true {
            s(&queue[index]["activeTurnBehavior"])
        } else if self.behavior(ui) == "steer" {
            "steer"
        } else {
            "interrupt"
        };
        let sending = queued_message_for_delivery(&queue[index], behavior);
        queue[index] = merged(&sending, &json!({"state": "sending"}));
        service::with(|svc| svc.drafts.update(&self.key, json!({"queue": queue})));
        let job = SendJob {
            host: self.target.host_id.clone(),
            key: self.key.clone(),
            agent_id: self.target.id.clone(),
            message: sending,
            origin: SendOrigin::Queue { drain: false },
            panel: Some(self.panel),
        };
        service::with(|svc| svc.start_send(job));
        out
    }

    /// actions.ts editQueuedComposerMessage.
    pub fn edit_queued(&mut self, message: &Value) -> Outputs {
        let mut out = Outputs {
            redraw: true,
            focus: true,
            ..Default::default()
        };
        let mut queue = maps(get(&self.draft_fields(), "queue"));
        let Some(index) = queue
            .iter()
            .position(|q| get(q, "messageId") == get(message, "messageId"))
        else {
            return out;
        };
        if !matches!(
            s(get(&queue[index], "state")),
            "queued" | "blocked" | "rejected"
        ) {
            return out;
        }
        let item = queue.remove(index);
        self.update_draft(json!({
            "queue": queue,
            "text": get(&item, "text"),
            "attachments": list(get(&item, "attachments")),
            "images": list(get(&item, "images")),
        }));
        self.sync_editor(&mut out);
        out
    }

    /// Remove a queue row: attempted rows go through the host's dismissal.
    pub fn remove_queued(&mut self, message: &Value) -> bool {
        let attempted = get(message, "deliveryAttempted") == &Value::Bool(true)
            || matches!(
                s(get(message, "state")),
                "sending" | "unacknowledged" | "rejected"
            );
        if attempted {
            // Needs the stop-waiting confirmation first.
            return true;
        }
        let id = owned(get(message, "messageId"));
        service::with(|svc| {
            svc.drafts.dismiss(&self.key, &id);
            svc.after_mutation();
        });
        false
    }

    /// Flutter `_checkDelivery` after confirmation (when dismissing).
    pub fn check_delivery(&mut self, message: &Value, dismiss: bool) {
        if self.checking {
            return;
        }
        let id = owned(get(message, "messageId"));
        let remote = !self.is_draft() && self.supports("agentMessageReceipts");
        if remote {
            self.checking = true;
            let host = self.target.host_id.clone();
            let key = self.key.clone();
            let panel = self.panel;
            service::with(|svc| svc.check_receipt(&host, &key, &id, dismiss, Some(panel)));
        } else if dismiss {
            service::with(|svc| {
                svc.drafts.dismiss(&self.key, &id);
                svc.after_mutation();
            });
        }
    }

    pub fn restore_failed(&mut self) -> Outputs {
        let mut out = Outputs {
            redraw: true,
            ..Default::default()
        };
        let draft = self.draft_fields();
        let failed = get(&draft, "failedMessage").clone();
        self.update_draft(json!({
            "text": get(&failed, "text"),
            "attachments": get(&failed, "attachments"),
            "images": get(&failed, "images"),
            "failedMessage": null,
            "sendError": null,
            "sendErrorMessageId": null,
        }));
        self.sync_editor(&mut out);
        out
    }

    pub fn discard_failed(&mut self) {
        self.update_draft(
            json!({"failedMessage": null, "sendError": null, "sendErrorMessageId": null}),
        );
    }

    /// Flutter `_clientCommand` (/exit, /clear).
    pub fn client_command(&mut self, ui: &mut UiContext, command: &str) -> Outputs {
        let mut out = Outputs {
            redraw: true,
            ..Default::default()
        };
        let fresh = command == "/clear" || command == "/new";
        let config = self.config();
        self.update_draft(json!({"text": "", "attachments": [], "images": []}));
        self.sync_editor(&mut out);
        self.request(
            ui,
            json!({"type": "archive_agent_request", "agentId": self.target.id}),
            "agent_archived",
            Tag::Archive { fresh, config },
        );
        out
    }

    /// The live extension reports false when available, not yet paused. An
    /// idle session paused by command must still offer Resume.
    pub(super) fn omp_pause_target(&self) -> Option<bool> {
        if self.target.kind != ComposerKind::Agent || !self.agent.execution_authorized {
            return None;
        }
        let paused = self.agent.agent["runtimeInfo"]["extra"]["ompPaused"].as_bool()?;
        (self.agent.running || paused).then_some(!paused)
    }

    pub(super) fn omp_pause_pending(&self) -> bool {
        self.requests
            .values()
            .any(|tag| matches!(tag, Tag::OmpPause))
    }

    pub(super) fn set_omp_paused(&mut self, ui: &mut UiContext, pause: bool) -> Outputs {
        // Recheck the action the user pressed, not a toggle of a newer host snapshot.
        if self.omp_pause_target() != Some(pause)
            || self.omp_pause_pending()
            || !self.connected()
            || self.cancelling()
        {
            return Outputs::default();
        }
        // Bypass the draft and its send preference. Queueing Resume behind
        // the paused turn would leave the agent waiting for itself.
        self.request(
            ui,
            json!({
                "type":"send_agent_message_request", "agentId":self.target.id,
                "messageId":uuid::Uuid::new_v4().to_string(),
                "text":if pause { "/pause" } else { "/resume" },
                "activeTurnBehavior":"steer", "unarchive":false
            }),
            "send_agent_message_response",
            Tag::OmpPause,
        );
        Outputs {
            redraw: true,
            ..Default::default()
        }
    }

    /// actions.ts cancelComposerAgent.
    pub fn cancel_agent(&mut self, ui: &mut UiContext) -> Outputs {
        let out = Outputs {
            redraw: true,
            focus: true,
            ..Default::default()
        };
        if self.running() && !self.is_subagent() && self.connected() {
            self.pending_queue_now = None;
            super::request_stop(ui, self.host(), &self.target.id, &self.agent.agent);
        }
        out
    }

    /// Agent usage reports for the context window details (usage/queries.ts).
    pub fn load_usage(&mut self, ui: &mut UiContext) {
        self.request_usage(ui, None);
    }

    pub fn refresh_usage(&mut self, ui: &mut UiContext, report_id: &Value) {
        self.request_usage(ui, Some(report_id));
    }

    fn request_usage(&mut self, ui: &mut UiContext, refresh: Option<&Value>) {
        if !self.connected()
            || !self.supports("usageSources")
            || self
                .requests
                .values()
                .any(|tag| matches!(tag, Tag::Usage { .. }))
        {
            return;
        }
        self.usage_seen.clear();
        if let Some(report_id) = refresh {
            self.usage_refreshing.push(report_id.clone());
            self.usage_refresh_failed.retain(|r| r != report_id);
        } else {
            self.usage_settled = false;
            self.usage_error = None;
        }
        let (id, prefix) = ui.request_usage(
            &self.target.host_id,
            UsageQuery::Agent(&self.target.id),
            refresh.is_some(),
            self.supports("usageAnalytics"),
        );
        for report in prefix {
            self.upsert_report(report);
        }
        self.requests.insert(
            id,
            Tag::Usage {
                refresh: refresh.cloned(),
            },
        );
    }

    pub(super) fn switch_usage_account(&mut self, ui: &mut UiContext, account: &str) {
        if self.is_draft()
            || !self.connected()
            || self.running()
            || self.execution_blocked()
            || self
                .requests
                .values()
                .any(|tag| matches!(tag, Tag::AgentConfig { .. }))
        {
            ui.toast(t("usageAnalytics.wait"), true);
            return;
        }
        // Account selections are session-local. Don't write them into the
        // provider preferences inherited by future drafts.
        self.request(
            ui,
            json!({"type":"set_agent_feature_request","agentId":self.target.id,
                "featureId":"oauth_account","value":account}),
            "set_agent_feature_response",
            Tag::AgentConfig {
                kind: "oauth_account".into(),
            },
        );
    }

    fn upsert_report(&mut self, report: Value) {
        self.usage_seen.push(get(&report, "id").clone());
        crate::features::settings::usage_model::upsert(&mut self.usage_reports, report);
    }

    // ----- event processing -----

    /// Apply this panel's responses and host events from the current core batch.
    pub fn handle_batch(&mut self, ui: &mut UiContext) -> Outputs {
        let mut out = Outputs::default();
        let mut responses: Vec<(Tag, Result<Value, CoreError>)> = Vec::new();
        let mut provider_update = None;
        let mut reconnected = false;
        if ui.events.iter().any(|event| {
            matches!(event,
            CoreEvent::Connected { host_id, .. } | CoreEvent::Disconnected { host_id, .. }
                if host_id == &self.target.host_id)
        }) {
            self.requests.retain(|_, tag| !tag.connection_read());
            self.providers_request_pending = false;
            self.providers_loaded = false;
            self.draft_feature_config = Value::Null;
            self.draft_features.clear();
        }
        for event in ui.events.iter() {
            match event {
                CoreEvent::Response {
                    request_id, result, ..
                } => {
                    if let Some(tag) = self.requests.remove(request_id) {
                        responses.push((tag, result.clone()));
                    }
                }
                CoreEvent::HostEvent { host_id, event }
                    if host_id == &self.target.host_id
                        && matches!(
                            s(get(event, "type")),
                            "providers_snapshot_update" | "usage.list_reports.update"
                        ) =>
                {
                    // An update and its terminal response can arrive in the
                    // same batch. Consume updates before removing the tag.
                    if event["type"] == "usage.list_reports.update" {
                        let payload = get(event, "payload");
                        let request = s(get(payload, "requestId"));
                        let report = get(payload, "report");
                        if matches!(self.requests.get(request), Some(Tag::Usage { .. })) {
                            self.upsert_report(report.clone());
                            out.redraw = true;
                        } else {
                            out.redraw |= crate::features::settings::usage_model::sync_quota(
                                &mut self.usage_reports,
                                report,
                            );
                        }
                    } else if provider_scope(s(&event["payload"]["cwd"]))
                        == provider_scope(&self.target.cwd)
                    {
                        provider_update = Some(&event["payload"]);
                    }
                }
                CoreEvent::Connected { host_id, .. } if host_id == &self.target.host_id => {
                    reconnected = true;
                    out.redraw = true;
                }
                CoreEvent::Disconnected { host_id, .. } if host_id == &self.target.host_id => {
                    out.redraw = true
                }
                _ => {}
            }
        }
        // A catalog push is a complete snapshot, not a delta. Expand only the
        // newest one for this directory and never let an older pull replace it.
        let reload = provider_update.is_some();
        let providers = provider_update
            .filter(|p| p.get("entries").is_some() || p.get("compactSnapshot").is_some())
            .map(provider_entries);
        if providers.is_some() {
            self.requests
                .retain(|_, tag| !matches!(tag, Tag::Providers));
            self.providers_request_pending = false;
            responses.retain(|(tag, _)| !matches!(tag, Tag::Providers));
        }
        if reconnected {
            self.load_host_metadata(ui);
        }
        for (tag, result) in responses {
            self.response(ui, tag, result, &mut out);
        }
        if let Some(providers) = providers {
            self.set_providers(ui, providers);
            out.redraw = true;
        } else if reload {
            self.reload_providers(ui);
        }
        out
    }

    fn response(
        &mut self,
        ui: &mut UiContext,
        tag: Tag,
        result: Result<Value, CoreError>,
        out: &mut Outputs,
    ) {
        out.redraw = true;
        if matches!(tag, Tag::Providers) {
            self.providers_request_pending = false;
        }
        // The transport can reject a read before the disconnect event reaches
        // this panel. The host callout owns the outage, not the editor's error.
        if tag.connection_read()
            && let Err(error) = &result
            && service::offline_code(&error.code)
        {
            if matches!(tag, Tag::DraftFeatures { generation } if generation == self.feature_generation)
            {
                self.draft_feature_config = Value::Null;
            }
            return;
        }
        let request_type = match &tag {
            Tag::DaemonConfig => "get_daemon_config_request",
            Tag::Providers => "get_providers_snapshot_request",
            Tag::Commands { .. } => "list_commands_request",
            Tag::Directory { .. } => "directory_suggestions_request",
            Tag::DraftFeatures { .. } => "list_provider_features_request",
            Tag::CheckoutStatus => "checkout_status_request",
            Tag::CheckoutForge => "checkout_pr_status_request",
            Tag::ForgeAuto { .. } | Tag::ForgePicker { .. } => "forge.search.request",
            Tag::AgentConfig { kind } if kind == "oauth_account" => "set_agent_feature_request",
            Tag::AgentConfig { .. } => "agent.config.apply.request",
            Tag::Archive { .. } => "archive_agent_request",
            Tag::OmpPause => "send_agent_message_request",
            Tag::Upload => "",
            Tag::Usage { .. } => "usage.list_reports.request",
        };
        // Domain rejections arrive as Ok payloads (core-api.md); requireSuccess them.
        let checked: Result<Value, String> = match result {
            Ok(payload) if matches!(tag, Tag::Upload) => Ok(payload),
            Ok(payload) if matches!(tag, Tag::CheckoutStatus | Tag::CheckoutForge) => Ok(payload),
            Ok(payload) => match psess_gui_core::response_error(&payload, request_type) {
                Some(error) => Err(error.message),
                None => Ok(payload),
            },
            Err(error) => Err(error.message),
        };
        match tag {
            Tag::OmpPause => {
                if let Err(error) = checked {
                    ui.toast(error, true);
                }
            }
            Tag::DaemonConfig => match checked {
                Ok(payload) => {
                    self.daemon_config = get(&payload, "config").clone();
                    self.profiles = maps(get(&self.daemon_config, "agentProfiles"));
                }
                Err(error) => self.fail(error),
            },
            Tag::Providers => match checked {
                Ok(payload) => {
                    let providers = provider_entries(&payload);
                    self.set_providers(ui, providers);
                }
                Err(error) => self.fail(error),
            },
            Tag::Commands { generation } => {
                if generation != self.command_generation {
                    return;
                }
                match checked {
                    Ok(payload) => {
                        self.commands = maps(get(&payload, "commands"));
                        self.autocomplete
                            .set_commands(self.commands.clone(), false, None);
                    }
                    Err(error) => {
                        self.autocomplete
                            .set_commands(self.commands.clone(), false, Some(error))
                    }
                }
            }
            Tag::Directory { generation, query } => {
                let result = checked.map(|payload| {
                    let entries = maps(get(&payload, "entries"));
                    if !entries.is_empty() {
                        entries
                    } else {
                        list_ref(get(&payload, "directories"))
                            .iter()
                            .map(|path| json!({"path": display(path), "kind": "directory"}))
                            .collect()
                    }
                });
                self.autocomplete.files_loaded(generation, &query, result);
            }
            Tag::DraftFeatures { generation } => {
                if generation != self.feature_generation {
                    return;
                }
                match checked {
                    Ok(payload) => {
                        let config = self.config();
                        self.draft_paste_threshold = payload["ompPasteAutoFileThreshold"].as_u64();
                        let offered = list_ref(&payload["features"]);
                        let provider = s(&config["provider"]);
                        let values = resolve_feature_values(
                            offered,
                            &remembered_feature_values(&self.form_preferences(ui), provider),
                            &config["featureValues"],
                        );
                        self.draft_features = apply_feature_values(offered, &values);
                    }
                    Err(error) => {
                        self.draft_feature_config = Value::Null;
                        self.fail(error);
                    }
                }
            }
            Tag::CheckoutStatus => {
                if let Ok(payload) = checked {
                    let url = owned(get(&payload, "remoteUrl"));
                    self.remote_url = (!url.is_empty()).then_some(url);
                    self.sync_forge_auto_attach(out, None);
                }
                // Without a remote nothing auto-attaches (extractForgeRefs).
            }
            Tag::CheckoutForge => match checked {
                // A payload carrying a domain error still names its forge.
                Ok(payload) => {
                    let forge = s(get(&payload, "forge"));
                    self.forge = if forge.is_empty() {
                        "github".into()
                    } else {
                        forge.into()
                    };
                }
                Err(_) => self.forge_loading = false,
            },
            Tag::ForgeAuto { lookup, index, cwd } => {
                let legacy = uses_legacy_forge(&self.server_info());
                let items = checked.map(|payload| forge_search_items(legacy, &payload));
                let effects = self.forge_auto.search_finished(lookup, index, &cwd, items);
                self.apply_forge_effects(effects, out);
                self.issue_forge_searches(ui);
            }
            Tag::ForgePicker { generation } => {
                if generation != self.forge_picker_generation {
                    return;
                }
                self.forge_picker_fetching = false;
                let legacy = uses_legacy_forge(&self.server_info());
                match checked {
                    Ok(payload) => {
                        self.forge_picker_items = forge_search_items(legacy, &payload).into()
                    }
                    Err(error) => self.forge_picker_error = Some(error),
                }
            }
            Tag::AgentConfig { kind } => {
                if let Err(error) = checked {
                    ui.toast(error, true);
                } else if kind == "oauth_account" {
                    self.usage_reports.clear();
                    ui.toast(t("usageAnalytics.switched"), false);
                }
                if !self
                    .requests
                    .values()
                    .any(|t| matches!(t, Tag::AgentConfig { .. }))
                {
                    out.reload_agent = Some(self.target.id.clone());
                    self.load_commands(ui);
                }
            }
            Tag::Archive { fresh, config } => match checked {
                Ok(_) => {
                    if fresh {
                        let draft_id = uuid::Uuid::new_v4().to_string();
                        ui.push(UiEffect::OpenDraft {
                            host_id: self.target.host_id.clone(),
                            workspace_id: self.target.workspace_id.clone(),
                            cwd: self.target.cwd.clone(),
                            draft_id,
                            title: t("sessionNavigation.newSession"),
                            data: json!({"config": config}),
                        });
                    }
                    ui.push(UiEffect::CloseTab {
                        tab_key: self.target.tab_key.clone(),
                    });
                }
                Err(error) => {
                    self.update_draft(json!({"sendError": error, "sendErrorMessageId": null}));
                }
            },
            Tag::Upload => {
                self.upload_request = None;
                let outcome = match checked {
                    Ok(envelope) => {
                        super::ops::open_envelope(&envelope).map_err(|e| owned(get(&e, "message")))
                    }
                    Err(error) => Err(format!("{}: {error}", self.uploading[0])),
                };
                let paste = self.upload_paste.take();
                match outcome {
                    Ok(payload) => service::with(|svc| {
                        svc.drafts.append_shared(
                            &self.upload_key,
                            "",
                            vec![],
                            maps(get(&payload, "files")),
                        );
                        svc.after_mutation();
                    }),
                    Err(error) => {
                        if let Some(text) = paste {
                            service::with(|svc| {
                                svc.drafts
                                    .append_shared(&self.upload_key, &text, vec![], vec![]);
                                svc.after_mutation();
                            });
                            self.sync_editor(out);
                            ui.toast(t("composer.errors.pasteRestored"), true);
                        }
                        let message = if error.trim().is_empty() {
                            format!(
                                "{}: {}",
                                self.uploading[0],
                                t("composer.errors.uploadFailed")
                            )
                        } else {
                            error
                        };
                        self.upload_errors.push(message);
                    }
                }
                if !self.upload_queue.is_empty() {
                    self.upload_next(ui);
                    return;
                }
                self.uploading.clear();
                self.upload_key.clear();
                if !self.upload_errors.is_empty() {
                    ui.toast(self.upload_errors.join("\n"), true);
                    self.upload_errors.clear();
                }
            }
            Tag::Usage { refresh } => {
                self.usage_settled = true;
                self.usage_refreshing.clear();
                self.usage_error = match checked {
                    Ok(payload) if payload["complete"] == false => {
                        Some(t("composer.errors.usagePartial"))
                    }
                    Ok(payload) => {
                        // Older hosts returned all rows with the response.
                        if let Some(rows) = payload["reports"].as_array() {
                            for row in rows {
                                self.upsert_report(row.clone());
                            }
                        }
                        self.usage_reports
                            .retain(|row| self.usage_seen.contains(get(row, "id")));
                        self.usage_refresh_failed.clear();
                        None
                    }
                    Err(error) => Some(error),
                };
                if let Some(id) = refresh.filter(|_| self.usage_error.is_some()) {
                    self.usage_refresh_failed.push(id);
                }
            }
        }
    }

    /// Service notices for this panel.
    pub fn handle_notices(&mut self, ui: &mut UiContext, notices: Vec<PanelNotice>) -> Outputs {
        let mut out = Outputs {
            redraw: !notices.is_empty(),
            ..Default::default()
        };
        for notice in notices {
            match notice {
                PanelNotice::SendFinished { error, .. } => {
                    if error.is_some() {
                        self.error = None;
                    }
                }
                PanelNotice::PromptSubmitted { agent_id } => {
                    if agent_id == self.target.id {
                        out.prompt_submitted = Some(agent_id);
                    }
                }
                PanelNotice::ImagesStored { token, images } => {
                    if self.blob_tokens.remove(&token).is_some() {
                        let mut stored = Vec::new();
                        let mut errors = Vec::new();
                        for image in images {
                            match image {
                                Ok(image) => stored.push(image),
                                Err(error) => errors.push(error.message()),
                            }
                        }
                        self.add_images(stored);
                        if !errors.is_empty() {
                            ui.toast(errors.join("\n"), true);
                        }
                    }
                }
                #[cfg(not(target_arch = "wasm32"))]
                PanelNotice::FilesStat { token, files } => {
                    if self.blob_tokens.remove(&token).is_some() {
                        let mut inspected = Vec::new();
                        let mut errors = Vec::new();
                        for file in files {
                            match file {
                                Ok(file) => inspected.push(file),
                                Err(error) => errors.push(error),
                            }
                        }
                        self.files_stat(ui, inspected);
                        if !errors.is_empty() {
                            ui.toast(errors.join("\n"), true);
                        }
                    }
                }
                PanelNotice::CheckFinished {
                    key,
                    error,
                    message_id,
                } => {
                    if !key.is_empty() && key != self.key {
                        continue;
                    }
                    self.checking = false;
                    let resume = self
                        .pending_queue_now
                        .take()
                        .filter(|(pending, generation)| {
                            s(&pending["messageId"]) == message_id
                                && *generation == self.stop_generation()
                        });
                    match error {
                        Some(error) => self.fail(error),
                        None => {
                            if let Some((message, _)) = resume {
                                let receipt =
                                    get(get(&self.draft_fields(), "receipts"), &message_id).clone();
                                if receipt_can_retry(&receipt) {
                                    let next = self.queue_now(ui, &message);
                                    out.redraw |= next.redraw;
                                }
                            }
                        }
                    }
                }
            }
        }
        self.sync_editor(&mut out);
        out
    }

    /// Platform results (clipboard, pickers, URL opening) addressed to this panel.
    pub fn handle_platform(
        &mut self,
        ui: &mut UiContext,
        request: u64,
        result: Result<psess_gui_platform::PlatformValue, psess_gui_platform::PlatformError>,
    ) -> Outputs {
        use psess_gui_platform::PlatformValue;
        let Some(tag) = self.platform_requests.remove(&request) else {
            return Outputs::default();
        };
        let out = Outputs {
            redraw: true,
            ..Default::default()
        };
        match (tag, result) {
            (PlatformTag::Paste { silent }, Ok(PlatformValue::ClipboardImages(images))) => {
                if images.is_empty() && !silent {
                    ui.toast(t("composer.errors.noClipboardImage"), true);
                }
                for image in images {
                    let token = service::with(|svc| svc.store_image_bytes(self.panel, image));
                    self.blob_tokens.insert(token, false);
                }
            }
            (PlatformTag::Paste { silent }, Err(error)) => {
                if error.code != "cancelled" && !silent {
                    ui.toast(t("composer.errors.pasteImageFailed"), true);
                }
            }
            #[cfg(not(target_arch = "wasm32"))]
            (PlatformTag::Pick { images }, Ok(PlatformValue::Files(files))) => {
                if !images
                    && files.iter().all(|file| !file.temporary)
                    && let Some(paths) = local_paths(
                        ui,
                        self.host(),
                        files.iter().map(|file| file.path.as_path()),
                    )
                {
                    return Outputs {
                        insert: Some(EditorInsert::FilePaths(paths)),
                        ..out
                    };
                }
                self.picked_files(ui, files, images);
            }
            #[cfg(target_arch = "wasm32")]
            (PlatformTag::Pick { images }, Ok(PlatformValue::FileBytes(files))) => {
                self.picked_files(ui, files, images)
            }
            (PlatformTag::Pick { .. }, Err(error)) => {
                if error.code != "cancelled" {
                    let message = if error.message.trim().is_empty() {
                        t("composer.errors.uploadFailed")
                    } else {
                        error.message
                    };
                    ui.toast(message, true);
                }
            }
            (PlatformTag::OpenUrl, Err(error)) => self.fail(error.message),
            _ => {}
        }
        out
    }

    /// Whether the composer has content to send (input.tsx hasLiveText or attachments).
    pub(super) fn has_message(&self, draft: &Value) -> bool {
        !self.editor_text.trim().is_empty()
            || non_empty_list(get(draft, "attachments"))
            || non_empty_list(get(draft, "images"))
    }

    /// Whether the composer may refuse closing its tab (sends, uploads, fullscreen).
    pub fn close_guard_dirty(&self) -> bool {
        self.sending() || self.uploading() || self.fullscreen_open
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;
    use psess_gui_core::{CoreConfig, GuiCore};

    fn test_ui() -> (std::path::PathBuf, GuiCore, UiContext) {
        let dir = std::env::temp_dir().join(format!("psess-composer-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        let core = GuiCore::start(
            CoreConfig {
                state_dir: dir.join("state"),
                daemon_home: Some(dir.join("daemon")),
                default_endpoint: None,
                tailnet_key_store: None,
            },
            Arc::new(|| {}),
        )
        .unwrap();
        let ui = UiContext::new(core.handle());
        (dir, core, ui)
    }

    #[test]
    fn usage_windows_join_streams_and_keep_session_specific_account_controls() {
        let (dir, core, mut ui) = test_ui();
        let host = uuid::Uuid::new_v4().to_string();
        service::with(|svc| {
            let state = svc.hosts.entry(host.clone()).or_default();
            state.connected = true;
            state.server_info = json!({"features":{"usageSources":true,"usageAnalytics":true}});
        });
        let panel = |id| {
            let mut ctl = Controller::new(id);
            ctl.target.host_id.clone_from(&host);
            ctl.target.id = "agent".into();
            ctl
        };
        let mut a = panel(1);
        a.load_usage(&mut ui);
        let request_id = a.requests.keys().next().unwrap().clone();
        let update = |request: &str, row: Value| CoreEvent::HostEvent {
            host_id: host.clone(),
            event: json!({"type":"usage.list_reports.update","payload":{"requestId":request,"report":row}}),
        };
        let mut row = json!({"id":"omp:account","quotaScope":"store",
            "observedAt":"2026-01-01T00:00:00Z","report":{"status":"available","windows":[{"usedPct":20}]},
            "analytics":{"active":true,"switchTargets":["codex/1"]}});
        ui.events = vec![update(&request_id, row.clone())];
        ui.usage_requests.observe(&ui.events[0]);
        a.handle_batch(&mut ui);
        let mut b = panel(2);
        b.load_usage(&mut ui);
        assert_eq!(b.usage_reports, a.usage_reports);
        assert!(b.requests.contains_key(&request_id));
        let (other, _) = ui.request_usage(&host, UsageQuery::Agent("elsewhere"), false, true);
        assert_ne!(other, request_id);
        let (forced, _) = ui.request_usage(&host, UsageQuery::Agent("agent"), true, true);
        assert_ne!(forced, request_id);
        let (joined, _) = ui.request_usage(&host, UsageQuery::Agent("agent"), false, true);
        assert_eq!(joined, forced);
        let (remote, _) = ui.request_usage("remote", UsageQuery::Agent("agent"), true, true);
        assert_ne!(remote, forced);
        row["observedAt"] = json!("2026-01-01T00:01:00Z");
        row["report"]["windows"][0]["usedPct"] = json!(52);
        row["analytics"] = json!({"active":false,"switchTargets":["codex/2"]});
        ui.events = vec![
            update(&other, row.clone()),
            CoreEvent::Response {
                host_id: host.clone(),
                request_id,
                result: Ok(json!({"complete":true})),
            },
        ];
        for event in &ui.events {
            ui.usage_requests.observe(event);
        }
        for ctl in [&mut a, &mut b] {
            ctl.handle_batch(&mut ui);
            assert!(ctl.usage_settled);
            let shown = &ctl.usage_reports[0];
            assert_eq!(shown["report"]["windows"][0]["usedPct"], 52);
            assert_eq!(shown["analytics"]["active"], true);
            assert_eq!(shown["analytics"]["switchTargets"], json!(["codex/1"]));
        }
        ui.usage_requests.observe(&CoreEvent::Disconnected {
            host_id: host.clone(),
            error: None,
        });
        let (after, prefix) = ui.request_usage(&host, UsageQuery::Agent("agent"), false, true);
        assert_ne!(after, forced);
        assert!(prefix.is_empty());
        drop(core);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn changing_forge_search_rejects_the_old_page_before_the_debounce() {
        let (dir, core, mut ui) = test_ui();
        let mut composer = Controller::new(1);
        composer.target.cwd = "/repo".into();
        composer.start_forge_picker();
        let previous = Tag::ForgePicker {
            generation: composer.forge_picker_generation,
        };
        composer.forge_picker_items = Rc::from([json!({"number":12})]);
        composer.start_forge_picker();
        assert!(composer.forge_picker_items.is_empty());
        composer.response(
            &mut ui,
            previous,
            Ok(json!({"items":[{"number":13}]})),
            &mut Outputs::default(),
        );
        assert!(composer.forge_picker_items.is_empty());
        assert!(composer.forge_picker_fetching);
        drop(ui);
        drop(core);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn shared_editor_snapshot_is_not_reapplied_or_mutated_by_external_updates() {
        let mut composer = Controller::new(1);
        composer.target.host_id = uuid::Uuid::new_v4().to_string();
        composer.target.id = "agent".into();
        composer.key = composer.target.draft_key();
        let draft: Arc<str> = Arc::from("head\n한글 draft");
        let mut out = composer.editor_changed(draft.clone(), "head\n한".len(), None);
        assert!(Arc::ptr_eq(&composer.editor_text, &draft));
        let saved = composer.draft();
        assert!(Arc::ptr_eq(&saved.text_snapshot(), &draft));
        let revision = service::with(|svc| svc.drafts.revision());
        composer.sync_editor(&mut out);
        assert!(out.set_editor.is_none());
        composer.editor_changed(draft.clone(), draft.len(), None);
        assert_eq!(service::with(|svc| svc.drafts.revision()), revision);
        composer.update_draft(json!({"text": "restored"}));
        composer.sync_editor(&mut out);
        assert_eq!(out.set_editor, Some(("restored".into(), 8)));
        assert!(Arc::ptr_eq(
            &composer.editor_text,
            &composer.draft().text_snapshot()
        ));
        assert_eq!(saved.text(), "head\n한글 draft");
    }

    #[test]
    fn workspace_switch_restores_each_unsaved_revision_even_for_equal_text() {
        let (dir, core, mut ui) = test_ui();
        let first = ComposerTarget {
            host_id: uuid::Uuid::new_v4().to_string(),
            workspace_id: "first".into(),
            id: "agent".into(),
            ..Default::default()
        };
        let second = ComposerTarget {
            workspace_id: "second".into(),
            ..first.clone()
        };
        let mut composer = Controller::new(1);
        composer.set_target(&mut ui, first.clone());
        let text: Arc<str> = "하".into();
        composer.editor_changed(text.clone(), text.len(), None);
        let out = composer.set_target(&mut ui, second.clone());
        assert_eq!(out.set_editor, Some(("".into(), 0)));
        composer.editor_changed("하".into(), text.len(), None);
        let out = composer.set_target(&mut ui, first);
        assert!(Arc::ptr_eq(&out.set_editor.unwrap().0, &text));
        composer.editor_changed("한".into(), text.len(), None);
        let out = composer.set_target(&mut ui, second);
        assert_eq!(out.set_editor, Some((text.clone(), text.len())));
        drop(ui);
        drop(core);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn replacing_the_editor_does_not_leave_the_submitted_command_selectable() {
        let mut composer = Controller::new(1);
        composer.target.host_id = uuid::Uuid::new_v4().to_string();
        composer.target.id = "agent".into();
        composer.key = composer.target.draft_key();
        composer
            .autocomplete
            .set_commands(vec![json!({"name":"btw-stop"})], false, None);
        composer.editor_changed("/btw-stop".into(), 9, None);
        let mut out = Outputs::default();
        composer.sync_editor(&mut out);
        assert!(composer.autocomplete.visible());
        composer.update_draft(json!({"text":""}));
        composer.sync_editor(&mut out);
        assert!(!composer.autocomplete.visible());
        assert!(matches!(
            composer
                .autocomplete
                .handle_key(super::super::autocomplete::NavKey::Enter, false),
            super::super::autocomplete::AutocompleteKey::Ignored
        ));
    }

    #[test]
    fn model_selection_does_not_store_an_implicit_reset_for_the_new_model() {
        let (dir, core, mut ui) = test_ui();
        let mut composer = Controller::new(1);
        composer.target.host_id = uuid::Uuid::new_v4().to_string();
        composer.target.id = "agent".into();
        composer.agent.execution_authorized = true;
        composer.agent.agent =
            json!({"provider":"custom","model":"old","thinkingOptionId":"high"}).into();
        composer.save_config(&mut ui, json!({"provider":"custom","model":"new"}));
        let preference = |ui: &UiContext| {
            ui.effects
                .iter()
                .rev()
                .find_map(|effect| match effect {
                    UiEffect::SetPreference { key, value } if key == FORM_PREFERENCES_KEY => {
                        Some(value["providerPreferences"]["custom"].clone())
                    }
                    _ => None,
                })
                .unwrap()
        };
        assert_eq!(preference(&ui), json!({"model":"new"}));
        composer.save_config(
            &mut ui,
            json!({"provider":"custom","model":"new","thinkingOptionId":"low"}),
        );
        assert_eq!(preference(&ui)["thinkingByModel"]["new"], "low");
        drop(core);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn omp_text_tool_calls_do_not_become_a_provider_default() {
        let (dir, core, mut ui) = test_ui();
        let mut composer = Controller::new(1);
        composer.target.host_id = uuid::Uuid::new_v4().to_string();
        composer.target.id = "agent".into();
        composer.agent.execution_authorized = true;
        composer.agent.agent = json!({"provider":"custom","features":[
            {"id":"text_tool_calls","type":"toggle","value":false},
            {"id":"fast_mode","type":"toggle","value":false}
        ]})
        .into();
        let mut config = composer.config();
        config["featureValues"] = json!({"text_tool_calls":true,"fast_mode":true});
        composer.save_config(&mut ui, config);
        let remembered = ui.effects.iter().find_map(|effect| match effect {
            UiEffect::SetPreference { key, value } if key == FORM_PREFERENCES_KEY => {
                Some(&value["providerPreferences"]["custom"]["featureValues"])
            }
            _ => None,
        });
        assert_eq!(remembered, Some(&json!({"fast_mode":true})));
        drop(core);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn draft_controls_do_not_cross_models_or_workspaces_during_discovery() {
        let (dir, core, mut ui) = test_ui();
        let mut composer = Controller::new(1);
        let host = uuid::Uuid::new_v4().to_string();
        service::with(|svc| svc.hosts.entry(host.clone()).or_default().connected = true);
        composer.target = ComposerTarget {
            kind: ComposerKind::Draft,
            host_id: host.clone(),
            id: "draft".into(),
            cwd: "/one".into(),
            ..Default::default()
        };
        composer.key = composer.target.draft_key();
        let config =
            |model| json!({"config":{"provider":"custom","model":model},"configResolved":true});
        composer.update_draft(config("one"));
        composer.refresh_draft_features(&mut ui);
        let first = composer.feature_generation;
        let reply = |composer: &mut Controller, ui: &mut UiContext, generation, id| {
            composer.response(
                ui,
                Tag::DraftFeatures { generation },
                Ok(json!({"features":[{"id":id,"type":"toggle","value":true}]})),
                &mut Outputs::default(),
            );
        };
        reply(&mut composer, &mut ui, first, "fast");
        assert_eq!(composer.features()[0]["id"], "fast");
        composer.update_draft(config("two"));
        composer.refresh_draft_features(&mut ui);
        let second = composer.feature_generation;
        assert!(composer.features().is_empty());
        assert!(composer.awaiting_draft_features());
        reply(&mut composer, &mut ui, first, "fast");
        assert!(composer.features().is_empty());
        reply(&mut composer, &mut ui, second, "plan");
        assert_eq!(composer.features()[0]["id"], "plan");
        let target = ComposerTarget {
            cwd: "/two".into(),
            ..composer.target.clone()
        };
        composer.set_target(&mut ui, target);
        assert!(composer.features().is_empty());
        service::with(|svc| svc.hosts.remove(&host));
        drop(core);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_draft_without_overrides_is_sendable_during_feature_discovery() {
        let (dir, core, mut ui) = test_ui();
        let host = uuid::Uuid::new_v4().to_string();
        service::with(|svc| svc.hosts.entry(host.clone()).or_default().connected = true);
        let mut ctl = Controller::new(1);
        ctl.target = ComposerTarget {
            kind: ComposerKind::Draft,
            host_id: host.clone(),
            id: "draft".into(),
            cwd: "/project".into(),
            ..Default::default()
        };
        ctl.initialized = true;
        ctl.key = ctl.target.draft_key();
        ctl.update_draft(
            json!({"configResolved":true,"config":{"provider":"custom","model":"one"}}),
        );
        let entry = json!({"provider":"custom","status":"ready","models":[{"id":"one"}]});
        ctl.set_providers(&mut ui, vec![entry.clone()]);
        assert!(!ctl.submission_blocked(&ui, &ctl.draft_fields()));
        ctl.update_draft(
            json!({"config":{"provider":"custom","model":"one","featureValues":{"fast":true}}}),
        );
        assert!(ctl.submission_blocked(&ui, &ctl.draft_fields()));
        let request_id = ctl
            .requests
            .iter()
            .find_map(|(key, tag)| matches!(tag, Tag::DraftFeatures { .. }).then(|| key.clone()))
            .unwrap();
        ui.events = vec![CoreEvent::Response {
            host_id: host.clone(),
            request_id,
            result: Ok(json!({"features":[]})),
        }];
        ctl.handle_batch(&mut ui);
        ctl.set_providers(
            &mut ui,
            vec![entry, json!({"provider":"other","status":"ready"})],
        );
        assert!(!ctl.submission_blocked(&ui, &ctl.draft_fields()));
        ctl.set_providers(
            &mut ui,
            vec![json!({"provider":"custom","status":"loading"})],
        );
        assert!(ctl.submission_blocked(&ui, &ctl.draft_fields()));
        service::with(|svc| svc.hosts.remove(&host));
        drop(core);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn reconnect_refreshes_profiles_without_overwriting_a_submission_failure() {
        let (dir, core, mut ui) = test_ui();
        let host = uuid::Uuid::new_v4().to_string();
        let mut composer = Controller::new(1);
        composer.target.host_id.clone_from(&host);
        composer.target.id = "agent".into();
        composer.initialized = true;
        composer.fail("attachment rejected");
        let offline = CoreError {
            code: "DAEMON_NOT_CONNECTED".into(),
            message: "Daemon is not connected".into(),
            outcome_unknown: false,
        };
        composer.response(
            &mut ui,
            Tag::Providers,
            Err(offline.clone()),
            &mut Outputs::default(),
        );
        assert_eq!(composer.error.as_deref(), Some("attachment rejected"));

        composer.requests.insert("old".into(), Tag::DaemonConfig);
        service::with(|svc| svc.hosts.entry(host.clone()).or_default().connected = true);
        ui.events = vec![
            CoreEvent::Disconnected {
                host_id: host.clone(),
                error: Some(offline),
            },
            CoreEvent::Connected {
                host_id: host.clone(),
                server_info: json!({}),
            },
        ];
        composer.handle_batch(&mut ui);
        let fresh = composer
            .requests
            .iter()
            .find_map(|(id, tag)| matches!(tag, Tag::DaemonConfig).then(|| id.clone()))
            .unwrap();
        let config = |id, name| CoreEvent::Response {
            host_id: host.clone(),
            request_id: id,
            result: Ok(json!({"config":{"agentProfiles":[{"name":name}]}})),
        };
        ui.events = vec![config(fresh, "updated"), config("old".into(), "stale")];
        composer.handle_batch(&mut ui);
        assert_eq!(composer.profiles, [json!({"name":"updated"})]);
        assert_eq!(composer.error.as_deref(), Some("attachment rejected"));
        composer.response(
            &mut ui,
            Tag::DaemonConfig,
            Err(CoreError {
                code: "access_denied".into(),
                message: "Access denied".into(),
                outcome_unknown: false,
            }),
            &mut Outputs::default(),
        );
        assert_eq!(composer.error.as_deref(), Some("Access denied"));
        drop(core);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn omp_pause_follows_live_state_without_submitting_or_replacing_the_draft() {
        let (dir, core, mut ui) = test_ui();
        let mut ctl = Controller::new(1);
        let host = uuid::Uuid::new_v4().to_string();
        service::with(|svc| svc.hosts.entry(host.clone()).or_default().connected = true);
        ctl.target.host_id = host;
        ctl.target.id = "agent".into();
        ctl.key = ctl.target.draft_key();
        ctl.initialized = true;
        ctl.agent.running = true;
        ctl.agent.execution_authorized = true;
        assert_eq!(ctl.omp_pause_target(), None);
        let live = |paused| {
            Arc::new(json!({"provider":"custom-omp",
            "runtimeInfo":{"extra":{"ompPaused":paused}}}))
        };
        ctl.agent.agent = live(false);
        ctl.record_editor(Arc::from("keep this draft"));
        ctl.update_draft(json!({"attachments":[{"fileName":"x.md"}],
            "queue":[{"messageId":"later","text":"stay queued"}]}));
        let before = ctl.draft_fields();
        assert_eq!(ctl.omp_pause_target(), Some(true));
        assert!(ctl.set_omp_paused(&mut ui, true).redraw);
        assert!(ctl.omp_pause_pending());
        assert!(!ctl.set_omp_paused(&mut ui, true).redraw);
        ctl.requests.clear();
        ctl.response(
            &mut ui,
            Tag::OmpPause,
            Ok(json!({"accepted":true})),
            &mut Outputs::default(),
        );
        // A delivery receipt isn't a pause confirmation.
        assert_eq!(ctl.omp_pause_target(), Some(true));
        ctl.agent.agent = live(true);
        ctl.agent.running = false;
        assert_eq!(ctl.omp_pause_target(), Some(false));
        assert!(!ctl.set_omp_paused(&mut ui, true).redraw);
        assert!(ctl.set_omp_paused(&mut ui, false).redraw);
        assert_eq!(before, ctl.draft_fields());
        assert_eq!(ctl.draft().text(), "keep this draft");
        ctl.agent.execution_authorized = false;
        assert_eq!(ctl.omp_pause_target(), None);
        ctl.agent.execution_authorized = true;
        ctl.target.kind = ComposerKind::ProviderSubagent;
        assert_eq!(ctl.omp_pause_target(), None);
        ctl.target.kind = ComposerKind::Agent;
        ctl.agent.agent = live(false);
        assert_eq!(ctl.omp_pause_target(), None);
        drop(core);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn omp_paste_queues_files_and_recovers_unacknowledged_text_in_its_own_draft() {
        let (dir, core, mut ui) = test_ui();
        let host = uuid::Uuid::new_v4().to_string();
        let mut composer = Controller::new(1);
        composer.target.host_id.clone_from(&host);
        composer.target.id = "agent".into();
        composer.key = composer.target.draft_key();
        composer.initialized = true;
        let paste = |text: &str| makepad_widgets::TextInputEvent {
            input: text.into(),
            replace_last: false,
            was_paste: true,
        };
        let first = paste("a\nb\nc");
        let connection = |connected, supported| {
            service::with(|svc| {
                let state = svc.hosts.entry(host.clone()).or_default();
                state.connected = connected;
                state.server_info = json!({"features":{"ompPasteFiles":supported}});
            });
        };
        connection(true, true);
        composer.agent.agent = Arc::new(json!({"provider":"pi"}));
        assert!(!composer.paste_text(&mut ui, &first));
        composer.agent.agent = Arc::new(json!({"provider":"my-omp",
            "runtimeInfo":{"extra":{"ompPasteAutoFileThreshold":2}}}));
        connection(false, true);
        assert!(!composer.paste_text(&mut ui, &first));
        connection(true, false);
        assert!(!composer.paste_text(&mut ui, &first));
        connection(true, true);
        assert!(!composer.paste_text(&mut ui, &paste("a\nb")));
        assert!(composer.paste_text(&mut ui, &first));
        assert!(composer.paste_text(&mut ui, &paste("d\ne\nf")));
        composer.record_editor(Arc::from("new edit"));
        let file = json!({"type":"uploaded_file","fileName":"paste.md","ompPaste":true,
            "id":"first","mimeType":"text/plain","size":5,"path":"/uploads/first/paste.md"});
        composer.response(
            &mut ui,
            Tag::Upload,
            Ok(json!({"ok":true,"payload":{"files":[file]}})),
            &mut Outputs::default(),
        );
        assert!(composer.uploading());
        assert_eq!(composer.draft().text(), "new edit");
        composer.response(
            &mut ui,
            Tag::Upload,
            Ok(json!({"ok":false,"error":{"message":"Disk full"}})),
            &mut Outputs::default(),
        );
        assert_eq!(composer.draft().text(), "new edit\n\nd\ne\nf");
        assert!(!composer.uploading());
        let message = service::with(|svc| svc.drafts.snapshot(&composer.key));
        let queued = queued_message_for_delivery(&message, "steer");
        assert_eq!(
            agent_message_fields("agent", &queued)["attachments"],
            json!([file])
        );

        assert!(composer.paste_text(&mut ui, &first));
        assert!(composer.paste_text(&mut ui, &paste("g\nh\ni")));
        let key = composer.key.clone();
        composer.key = "other draft".into();
        composer.cancel_uploads();
        assert!(composer.draft().text().is_empty());
        service::with(|svc| {
            assert_eq!(
                svc.drafts.draft(&key).text(),
                "new edit\n\nd\ne\nf\n\na\nb\nc\n\ng\nh\ni"
            );
        });
        drop(core);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn failed_upload_keeps_prior_acknowledgements_and_advances_the_composer_queue() {
        let (dir, core, mut ui) = test_ui();
        let mut composer = Controller::new(1);
        composer.target = ComposerTarget {
            kind: ComposerKind::Draft,
            host_id: "host".into(),
            workspace_id: "workspace".into(),
            id: uuid::Uuid::new_v4().to_string(),
            ..Default::default()
        };
        composer.key = composer.target.draft_key();
        composer.upload_key.clone_from(&composer.key);
        composer.upload_queue = ["first.txt", "missing.txt", "last.txt"]
            .into_iter()
            .map(|name| UploadFile::from_path(dir.join(name), name.into(), "text/plain".into(), 1))
            .collect();
        composer.upload_next(&mut ui);

        let first = json!({"id": "first", "fileName": "first.txt", "path": "/uploads/first.txt"});
        let last = json!({"id": "last", "fileName": "last.txt", "path": "/uploads/last.txt"});
        let mut out = Outputs::default();
        for result in [
            json!({"ok": true, "payload": {"files": [first.clone()]}}),
            json!({"ok": false, "error": {"message": "missing.txt: File disappeared"}}),
        ] {
            composer.response(&mut ui, Tag::Upload, Ok(result), &mut out);
        }
        assert_eq!(
            composer.uploading.first().map(String::as_str),
            Some("last.txt")
        );
        composer.response(
            &mut ui,
            Tag::Upload,
            Ok(json!({"ok": true, "payload": {"files": [last.clone()]}})),
            &mut out,
        );

        assert!(!composer.uploading());
        assert_eq!(
            maps(get(&composer.draft_fields(), "attachments")),
            vec![first, last]
        );
        assert!(ui.effects.iter().any(|effect| matches!(
            effect, UiEffect::Toast { message, is_error: true }
                if message == "missing.txt: File disappeared"
        )));
        drop(core);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
