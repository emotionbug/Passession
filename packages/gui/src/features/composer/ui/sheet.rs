//! The model/agent-controls sheet (Flutter `_AgentControlsSheet` + `_ModelListSheet`):
//! profiles, a quick switch over favorite or recent models, thinking, mode and feature pages,
//! and the full model list (Favorites, Recent, then every provider as a collapsible group,
//! searchable across providers). Rows are rebuilt from the controller on every draw so the
//! open sheet follows the live provider catalog, draft features and saved picks.

use crate::features::composer::controller::Controller;
use crate::features::composer::controls_model::*;
use crate::features::composer::i18n::{t, t_args, with_translation};
use crate::features::composer::json::*;
use crate::features::composer::model_picks::{
    Availability, Group, ModelPicks, ModelRef, Pick, ProviderState, QuickKind, quick_switch,
    search, sections, starts_collapsed,
};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::fmt::Write;
use std::num::NonZeroU64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Page {
    Root,
    /// The full model list.
    Models,
    Thinking,
    Mode,
    Feature,
}

#[derive(Clone, Debug)]
pub struct SheetState {
    pub pages: Vec<Page>,
    pub feature: Option<Value>,
    pub can_switch: bool,
    /// The selection shown while a running agent applies the change (Flutter sheet-local
    /// `config`); drafts read their persisted config directly.
    pub config: Option<Value>,
    pub rows: Vec<Row>,
    /// Provider groups the user expanded (`true`) or collapsed (`false`) in this sheet;
    /// others follow [`starts_collapsed`].
    pub expanded: HashMap<String, bool>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Leading {
    None,
    Icon(&'static str),
    ActiveIcon(&'static str),
    Provider(String, String),
}

#[derive(Clone, Debug, PartialEq)]
pub enum RowAction {
    ApplyProfile(Value),
    OpenProfiles,
    SelectModel {
        provider: String,
        model: String,
    },
    ToggleFavorite {
        provider: String,
        model: String,
    },
    /// Expand (`true`) or collapse a provider group of the full list.
    ToggleGroup {
        provider: String,
        expand: bool,
    },
    ProviderSettings(String),
    OpenModels,
    Push(Page),
    OpenFeature(Value),
    Choose(String),
    /// `{provider, model, name}` seed of a new profile.
    CreateProfileFromModel(Value),
    EditProfile(Value),
}

/// A trailing icon button of a row (favorite star, profile create/edit, provider settings).
#[derive(Clone, Debug, PartialEq)]
pub struct Trailing {
    pub icon: &'static str,
    pub action: RowAction,
    /// Tooltip and accessible name.
    pub label: String,
    /// Drawn in the highlight tint (a pinned favorite).
    pub active: bool,
}

/// Keep numbers, not formatted labels, for the off-screen part of a large catalog.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(super) struct ModelFacts {
    context: Option<NonZeroU64>,
    remote_compaction: bool,
    pub included: bool,
    pub list_price: Option<[f64; 2]>,
}

impl ModelFacts {
    fn read(model: &Value) -> Self {
        let metadata = &model["metadata"];
        let included = metadata["ompIncludedInPlan"] == true;
        let rates = &metadata["ompListPriceUsdPerMillion"];
        let list_price = if included
            && let (Some(input), Some(output)) = (rates["input"].as_f64(), rates["output"].as_f64())
        {
            Some([input, output])
        } else {
            None
        };
        Self {
            context: model["contextWindowMaxTokens"]
                .as_u64()
                .and_then(NonZeroU64::new),
            remote_compaction: metadata["ompRemoteCompaction"] == true,
            included,
            list_price,
        }
    }

    /// A context window alone fits the trailing value slot. A plan badge owns that
    /// slot when present; longer details go below the model ID and action buttons.
    pub fn context_line(&self, compact: bool) -> bool {
        self.remote_compaction || ((compact || self.included) && self.context.is_some())
    }

    pub fn trailing_context(&self, compact: bool) -> bool {
        self.context.is_some() && !self.context_line(compact)
    }

    pub fn write_context(&self, text: &mut String) {
        text.clear();
        if let Some(tokens) = self.context {
            with_translation("modelSelector.context", |label| text.push_str(label));
            let n = tokens.get();
            if n.is_multiple_of(1_000_000) {
                write!(text, " {}m", n / 1_000_000).unwrap();
            } else if n.is_multiple_of(1_000) {
                write!(text, " {}k", n / 1_000).unwrap();
            } else {
                let start = text.len() + 1;
                write!(text, " {n}").unwrap();
                let mut end = text.len();
                while end > start + 3 {
                    end -= 3;
                    text.insert(end, ',');
                }
            }
        }
        if self.remote_compaction {
            if !text.is_empty() {
                text.push_str(" · ");
            }
            with_translation("modelSelector.remoteCompaction", |label| {
                text.push_str(label)
            });
        }
    }

    pub fn write_list_price(text: &mut String, [input, output]: [f64; 2]) {
        text.clear();
        with_translation("modelSelector.listPrice", |label| text.push_str(label));
        text.push_str(" · ");
        with_translation("modelSelector.input", |label| text.push_str(label));
        write!(text, " ${input} / ").unwrap();
        with_translation("modelSelector.output", |label| text.push_str(label));
        write!(text, " ${output}").unwrap();
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Row {
    pub heading: bool,
    pub divider: bool,
    pub leading: Leading,
    pub label: String,
    pub label_muted: bool,
    /// Medium weight label (provider group headers).
    pub strong: bool,
    /// Shown but not selectable (unavailable model or provider): muted, no row hit.
    pub disabled: bool,
    pub description: String,
    pub(super) facts: ModelFacts,
    /// Settings-row value (`_SheetRow`) or provider-row trailing text.
    pub value: String,
    pub chevron: bool,
    /// A collapsible group header: `Some(expanded)` draws a down/right chevron.
    pub expanded: Option<bool>,
    pub loading: bool,
    pub warning: bool,
    pub selected: bool,
    /// Reserve the check column even when unselected, so trailing buttons line up.
    pub check_slot: bool,
    pub action: Option<RowAction>,
    /// Trailing icon buttons, rightmost first.
    pub trailing: Vec<Trailing>,
    /// `section:provider/model` of a model row (empty otherwise): finds the same row again
    /// after a favorite toggle reshuffles the sections above it.
    pub key: String,
}

impl Row {
    fn new(label: impl Into<String>) -> Self {
        Self {
            heading: false,
            divider: false,
            leading: Leading::None,
            label: label.into(),
            label_muted: false,
            strong: false,
            disabled: false,
            description: String::new(),
            facts: ModelFacts::default(),
            value: String::new(),
            chevron: false,
            expanded: None,
            loading: false,
            warning: false,
            selected: false,
            check_slot: false,
            action: None,
            trailing: Vec::new(),
            key: String::new(),
        }
    }

    fn heading(label: impl Into<String>) -> Self {
        Self {
            heading: true,
            ..Self::new(label)
        }
    }

    fn divider() -> Self {
        Self {
            divider: true,
            ..Self::new("")
        }
    }
}

pub struct SheetView {
    pub title: String,
    pub back: bool,
    pub searchable: bool,
    pub placeholder: String,
    pub empty: Option<(&'static str, String)>,
    pub loading: bool,
}

fn labels() -> (String, String, String, String, String) {
    (
        t("modelSelector.selectModel"),
        t("modelSelector.loading"),
        t("modelSelector.error"),
        t("agentControls.thinking.unknown"),
        t("agentControls.thinking.extraHigh"),
    )
}

/// Model row presentation: provider-qualified descriptions (several providers in view) and
/// the profile create/edit trailing action.
#[derive(Clone, Copy)]
struct RowFlags {
    qualified: bool,
    profiles: bool,
    /// Names the section in [`Row::key`].
    section: &'static str,
}

impl SheetState {
    pub fn new(ctl: &Controller) -> Self {
        Self {
            pages: vec![if ctl.model_recovery() {
                Page::Models
            } else {
                Page::Root
            }],
            feature: None,
            can_switch: ctl.is_draft(),
            config: None,
            rows: Vec::new(),
            expanded: HashMap::new(),
        }
    }

    pub fn page(&self) -> Page {
        *self.pages.last().unwrap_or(&Page::Root)
    }

    pub fn push(&mut self, page: Page) {
        self.pages.push(page);
    }

    pub fn pop(&mut self) {
        if self.pages.len() > 1 {
            self.pages.pop();
        }
    }

    pub fn config(&self, ctl: &Controller) -> Value {
        if ctl.is_draft() {
            return ctl.config();
        }
        let Some(pending) = &self.config else {
            return ctl.config();
        };
        let runtime = &ctl.agent.agent["runtimeInfo"];
        let mut config = pending.clone();
        // The transcript owns plan mode. Never replay a rejected selection
        // or re-enable it after approval when changing another setting.
        if let Some(values) = config
            .get_mut("featureValues")
            .and_then(Value::as_object_mut)
        {
            values.remove("omp_plan_mode");
        }
        // A sheet can outlive the model change. Do not import options or
        // reasoning from the previous model while the switch is pending.
        if runtime["model"] == pending["model"] {
            if let Some(levels) = runtime
                .pointer("/extra/ompThinkingOptions")
                .filter(|v| v.is_array())
            {
                config["_ompThinkingOptions"] = levels.clone();
            }
            if config.get("thinkingOptionId").is_none() && runtime["thinkingOptionId"].is_string() {
                config["thinkingOptionId"] = runtime["thinkingOptionId"].clone();
            }
        }
        config
    }

    fn modes(&self, ctl: &Controller, config: &Value) -> Vec<Value> {
        if !self.can_switch {
            return ctl.modes();
        }
        crate::features::composer::agent_form::provider_entry(
            &ctl.providers,
            s(get(config, "provider")),
        )
        .map(|entry| maps(get(entry, "modes")))
        .unwrap_or_else(|| ctl.modes())
    }

    /// An existing session can only select models from its own provider.
    fn scope<'a>(&self, config: &'a Value) -> Option<&'a str> {
        (!self.can_switch).then(|| s(get(config, "provider")))
    }

    /// Rebuild rows for the current page and query; returns the header/view facts.
    pub fn build(
        &mut self,
        ctl: &Controller,
        query: &str,
        profiles_supported: bool,
        picks: ModelPicks,
    ) -> SheetView {
        let recovery = ctl.model_recovery();
        let profiles_supported = profiles_supported && !recovery;
        let config = self.config(ctl);
        let page = self.page();
        let searchable = matches!(page, Page::Root | Page::Models);
        let query = query.trim();
        let root = page == Page::Root && query.is_empty();
        let features = if root { ctl.features() } else { Vec::new() };
        let modes = if root || page == Page::Mode {
            self.modes(ctl, &config)
        } else {
            Vec::new()
        };
        let providers: &[Value] = &ctl.providers;
        let model = ControlsModel {
            providers,
            config: &config,
            modes: &modes,
            features: &features,
        };
        let scope = self.scope(&config);
        let qualified = scope.is_none() && providers.len() > 1;
        // The model in use counts as recent, so the quick switch is never empty.
        let current = if recovery || !searchable {
            None
        } else {
            model
                .selected_model()
                .map(|m| ModelRef::new(owned(get(&config, "provider")), owned(get(m, "id"))))
        };
        let picks = picks.seeded(current.as_ref());
        let mut profiles = HashMap::new();
        if profiles_supported && searchable && !root {
            for profile in &ctl.profiles {
                let key = (s(get(profile, "provider")), s(get(profile, "model")));
                profiles.entry(key).or_insert((profile, 0)).1 += 1;
            }
        }
        let rc = RowCtx {
            profiles,
            favorites: picks.favorites.iter().collect(),
            selected: current,
        };
        let mut view = SheetView {
            title: match page {
                Page::Root => t("modelSelector.selectModel"),
                Page::Models if recovery => t("modelSelector.selectModel"),
                Page::Models => t("modelSelector.model"),
                Page::Thinking => t("agentControls.thinking.title"),
                Page::Mode => t("agentControls.mode.title"),
                Page::Feature => self
                    .feature
                    .as_ref()
                    .map(|f| owned(get(f, "label")))
                    .unwrap_or_default(),
            },
            back: self.pages.len() > 1,
            searchable,
            placeholder: if scope.is_some() {
                t("modelSelector.searchPlaceholder")
            } else {
                t("modelSelector.searchAllPlaceholder")
            },
            empty: None,
            loading: false,
        };
        let mut rows = Vec::new();
        if searchable && !query.is_empty() {
            let flags = RowFlags {
                qualified,
                profiles: profiles_supported,
                section: "search",
            };
            for pick in search(providers, &picks, scope, query) {
                rows.push(model_row(&rc, pick, flags));
            }
            if rows.is_empty() {
                view.empty = Some((
                    "search",
                    t_args(
                        "modelSelector.noMatchesForQuery",
                        &[("query", &query.to_lowercase())],
                    ),
                ));
            }
            self.rows = rows;
            return view;
        }
        match page {
            Page::Root => {
                let profiles = self.profile_rows(&mut rows, ctl, &config, profiles_supported);
                if let Some((kind, quick)) = quick_switch(providers, &picks, scope) {
                    if !rows.is_empty() {
                        rows.push(Row::divider());
                    }
                    rows.push(Row::heading(match kind {
                        QuickKind::Favorites => t("modelSelector.favorites"),
                        QuickKind::Recents => t("modelSelector.recent"),
                    }));
                    let flags = RowFlags {
                        qualified,
                        profiles: false,
                        section: "quick",
                    };
                    for pick in quick {
                        rows.push(model_row(&rc, pick, flags));
                    }
                }
                if !rows.is_empty() {
                    rows.push(Row::divider());
                }
                settings_rows(&mut rows, &model);
                if !ctl.is_draft() && !recovery {
                    let runtime = &ctl.agent.agent["runtimeInfo"];
                    if runtime["model"] == config["model"] {
                        omp_session_rows(&mut rows, &runtime["extra"]["ompSession"], &features);
                    }
                }
                // With no profiles yet, creating one stays offered below the controls.
                if profiles == 0 && profiles_supported {
                    rows.push(Row::divider());
                    let mut row = Row::new(t("modelSelector.createProfile"));
                    row.leading = Leading::Icon("plus");
                    row.label_muted = true;
                    row.action = Some(RowAction::OpenProfiles);
                    rows.push(row);
                }
            }
            Page::Models => {
                let sections = sections(providers, &picks, scope);
                if sections.groups.is_empty() {
                    if ctl.providers_loaded {
                        view.empty = Some(("bot", t("modelSelector.noProviders")));
                    } else {
                        view.loading = true;
                    }
                }
                let pinned = |section| RowFlags {
                    qualified,
                    profiles: profiles_supported,
                    section,
                };
                if !sections.favorites.is_empty() {
                    rows.push(Row::heading(t("modelSelector.favorites")));
                    for pick in sections.favorites {
                        rows.push(model_row(&rc, pick, pinned("favorites")));
                    }
                }
                if !sections.recents.is_empty() {
                    rows.push(Row::heading(t("modelSelector.recent")));
                    for pick in sections.recents {
                        rows.push(model_row(&rc, pick, pinned("recent")));
                    }
                }
                if !rows.is_empty() && !sections.groups.is_empty() {
                    rows.push(Row::heading(t("modelSelector.allModels")));
                }
                let count = sections.groups.len();
                for group in &sections.groups {
                    self.group_rows(&mut rows, &rc, group, count, profiles_supported);
                }
            }
            Page::Thinking => {
                let extra_high = t("agentControls.thinking.extraHigh");
                let options = model.thinking_options();
                let selected = model.selected_thinking(options).map(|o| &o["id"]);
                for option in options {
                    let mut row = Row::new(format_thinking_option_label(option, &extra_high));
                    row.selected = Some(&option["id"]) == selected;
                    row.action = Some(RowAction::Choose(owned(get(option, "id"))));
                    rows.push(row);
                }
            }
            Page::Mode => {
                let selected = model
                    .selected_mode()
                    .map(|m| owned(get(m, "id")))
                    .unwrap_or_default();
                for mode in &modes {
                    let mut row = Row::new(format_agent_mode_label(mode));
                    if let Some(icon) = mode_option_icon(Some(mode)) {
                        row.leading = Leading::Icon(icon);
                    }
                    row.selected = s(get(mode, "id")) == selected;
                    row.action = Some(RowAction::Choose(owned(get(mode, "id"))));
                    rows.push(row);
                }
            }
            Page::Feature => {
                let feature = self.feature.clone().unwrap_or_default();
                let current = display(model.feature_value(&feature));
                if s(get(&feature, "type")) == "toggle" {
                    for (id, label) in [
                        ("true", t("agentControls.features.on")),
                        ("false", t("agentControls.features.off")),
                    ] {
                        let mut row = Row::new(label);
                        row.selected = current == id;
                        row.action = Some(RowAction::Choose(id.to_owned()));
                        rows.push(row);
                    }
                } else {
                    for option in maps(get(&feature, "options")) {
                        let mut row =
                            Row::new(s_or(get(&option, "label"), s(get(&option, "id"))).to_owned());
                        row.selected = display(get(&option, "id")) == current;
                        row.action = Some(RowAction::Choose(display(get(&option, "id"))));
                        rows.push(row);
                    }
                }
            }
        }
        self.rows = rows;
        view
    }

    /// model-browser.tsx AgentProfilesPickerContent; returns how many profiles it listed.
    fn profile_rows(
        &self,
        rows: &mut Vec<Row>,
        ctl: &Controller,
        config: &Value,
        profiles_supported: bool,
    ) -> usize {
        let profiles: Vec<Value> = ctl
            .profiles
            .iter()
            .filter(|p| self.can_switch || get(p, "provider") == get(config, "provider"))
            .cloned()
            .collect();
        if profiles.is_empty() {
            return 0;
        }
        let count = profiles.len();
        let mut heading = Row::heading(t("modelSelector.profiles"));
        if profiles_supported {
            heading.trailing.push(Trailing {
                icon: "pencil",
                action: RowAction::OpenProfiles,
                label: t("modelSelector.editProfilesLabel"),
                active: false,
            });
        }
        rows.push(heading);
        for profile in profiles {
            let mut row = Row::new(s_or(get(&profile, "name"), s(get(&profile, "id"))).to_owned());
            row.leading = Leading::Provider(owned(get(&profile, "provider")), String::new());
            row.description = owned(get(&profile, "model"));
            row.action = Some(RowAction::ApplyProfile(profile));
            rows.push(row);
        }
        count
    }

    /// One provider of the full list: its header (count or state, collapse chevron, settings)
    /// and, while expanded, its models.
    fn group_rows(
        &self,
        rows: &mut Vec<Row>,
        rc: &RowCtx,
        group: &Group,
        group_count: usize,
        profiles_supported: bool,
    ) {
        let id = group.id().to_owned();
        let label = group.label().to_owned();
        let mut header = Row::new(label.clone());
        header.strong = true;
        header.leading = Leading::Provider(id.clone(), owned(get(group.provider, "iconSvg")));
        let mut expanded = true;
        match group.state {
            ProviderState::Ready => {
                let count = group.models.len().to_string();
                header.value = t_args(
                    if group.models.len() == 1 {
                        "modelSelector.modelCount"
                    } else {
                        "modelSelector.modelCountPlural"
                    },
                    &[("count", count.as_str())],
                );
                let holds_selection = rc.selected.as_ref().is_some_and(|r| r.provider == id);
                let collapsed_default =
                    starts_collapsed(group.models.len(), holds_selection, group_count);
                if group_count > 1 && group.models.len() > 1 {
                    expanded = self
                        .expanded
                        .get(&id)
                        .copied()
                        .unwrap_or(!collapsed_default);
                    header.expanded = Some(expanded);
                    header.action = Some(RowAction::ToggleGroup {
                        provider: id.clone(),
                        expand: !expanded,
                    });
                }
            }
            ProviderState::Loading => {
                header.loading = true;
                header.value = t("modelSelector.loadingShort");
            }
            ProviderState::Failed => {
                header.warning = true;
                header.value = t("modelSelector.error");
            }
            ProviderState::Disabled => {
                header.label_muted = true;
                header.value = t("modelSelector.disabled");
            }
        }
        header.trailing.push(Trailing {
            icon: "settings",
            action: RowAction::ProviderSettings(id.clone()),
            label: t_args(
                "modelSelector.openProviderSettings",
                &[("provider", label.as_str())],
            ),
            active: false,
        });
        rows.push(header);
        if group.state == ProviderState::Failed {
            // The daemon's reason stays secondary to a named condition.
            let mut row = Row::new(t("modelSelector.providerFailed"));
            row.disabled = true;
            row.leading = Leading::Icon("triangle-alert");
            row.description = display(get(group.provider, "error"));
            rows.push(row);
        }
        if !expanded {
            return;
        }
        let flags = RowFlags {
            qualified: false,
            profiles: profiles_supported,
            section: "group",
        };
        for entry in &group.models {
            rows.push(model_row(rc, Pick::ready(group.provider, entry), flags));
        }
    }
}

/// These are observations, not settings. In particular, an inactive computer
/// doesn't imply it can be loaded, and a failed advisor can still have a model.
fn omp_session_rows(rows: &mut Vec<Row>, status: &Value, features: &[Value]) {
    if !status.is_object() {
        return;
    }
    let start = rows.len();
    let mut add = |row: Row| {
        if rows.len() == start {
            rows.push(Row::divider());
            rows.push(Row::heading(t("agentControls.omp.session")));
        }
        rows.push(row);
    };
    if status["fastModeSupported"] == false && !features.iter().any(|f| f["id"] == "fast_mode") {
        let mut row = Row::new("Fast");
        row.leading = Leading::Icon("zap");
        row.value = t(if status["fastModeActive"] == true {
            "agentControls.omp.alwaysOn"
        } else {
            "agentControls.omp.unavailable"
        });
        add(row);
    }
    for (field, label) in [
        ("extendedContextEnabled", "agentControls.omp.extended"),
        ("computerActive", "agentControls.omp.computer"),
        ("dictationAvailable", "agentControls.omp.dictation"),
        ("advisorEnabled", "agentControls.omp.advisor"),
    ] {
        let Some(active) = status[field].as_bool() else {
            continue;
        };
        let mut row = Row::new(t(label));
        row.value = t(match (field, active) {
            ("dictationAvailable", true) => "agentControls.omp.available",
            ("dictationAvailable", false) => "agentControls.omp.unavailable",
            (_, true) => "agentControls.features.on",
            (_, false) => "agentControls.features.off",
        });
        add(row);
    }
    for advisor in list_ref(&status["advisors"]) {
        let mut row = Row::new(s(&advisor["name"]));
        row.leading = Leading::Icon("bot");
        row.description = owned(&advisor["model"]);
        row.value = match s(&advisor["status"]) {
            "running" => t("agentControls.omp.running"),
            "paused" => t("agentControls.omp.paused"),
            "quota_exhausted" => t("agentControls.omp.quota"),
            "error" => t("agentControls.omp.error"),
            "no_model" => t("agentControls.omp.noModel"),
            other => other.to_owned(),
        };
        add(row);
    }
}

/// The root page's control rows: model (opens the full list), thinking, mode, features.
fn settings_rows(rows: &mut Vec<Row>, model: &ControlsModel) {
    let (select_model, loading_label, error_label, unknown, extra_high) = labels();
    let labels = ModelLabels {
        select_model: &select_model,
        loading: &loading_label,
        error: &error_label,
        thinking_unknown: &unknown,
        extra_high: &extra_high,
    };
    let provider = owned(get(model.config, "provider"));
    let mut row = Row::new(t("modelSelector.model"));
    row.leading = Leading::Provider(
        provider,
        model
            .provider()
            .map(|entry| owned(get(entry, "iconSvg")))
            .unwrap_or_default(),
    );
    row.value = model.selected_model_label(&labels);
    if let Some(name) = model.config["_ompModelPreset"].as_str() {
        row.description = t_args("agentControls.omp.preset", &[("name", name)]);
    }
    row.chevron = true;
    row.action = Some(RowAction::OpenModels);
    rows.push(row);
    let options = model.thinking_options();
    if !options.is_empty() {
        let mut row = Row::new(t("agentControls.thinking.title"));
        row.leading = Leading::Icon("brain");
        row.value = model.thinking_label(options, &labels);
        row.chevron = true;
        row.action = Some(RowAction::Push(Page::Thinking));
        rows.push(row);
    }
    if !model.modes.is_empty() {
        let mut row = Row::new(t("agentControls.mode.title"));
        let mode = model.selected_mode();
        row.leading = Leading::Icon(mode_icon(mode));
        row.value = format_agent_mode_label(mode.unwrap_or(&Value::Null));
        row.chevron = true;
        row.action = Some(RowAction::Push(Page::Mode));
        rows.push(row);
    }
    for feature in model.features {
        let kind = s(get(feature, "type"));
        if kind != "toggle" && kind != "select" {
            continue;
        }
        let value = model.feature_value(feature);
        let mut row = Row::new(s_or(get(feature, "label"), s(get(feature, "id"))).to_owned());
        let active = feature_active(feature, value);
        row.leading = if active {
            Leading::ActiveIcon(feature_icon(feature))
        } else {
            Leading::Icon(feature_icon(feature))
        };
        row.description = owned(get(feature, "tooltip"));
        row.value = if kind == "toggle" {
            if active {
                t("agentControls.features.on")
            } else {
                t("agentControls.features.off")
            }
        } else {
            list_ref(get(feature, "options"))
                .iter()
                .find(|o| get(o, "id") == value)
                .map(|o| owned(get(o, "label")))
                .unwrap_or_else(|| owned(get(feature, "label")))
        };
        row.chevron = true;
        row.action = Some(RowAction::OpenFeature(feature.clone()));
        rows.push(row);
    }
}

/// Look up the favorite star and matching profile count once per displayed model.
struct RowCtx<'a> {
    profiles: HashMap<(&'a str, &'a str), (&'a Value, usize)>,
    favorites: HashSet<&'a ModelRef>,
    selected: Option<ModelRef>,
}

fn model_row(rc: &RowCtx, pick: Pick, flags: RowFlags) -> Row {
    let provider_id = &pick.r.provider;
    let model_id = &pick.r.model;
    let mut row = Row::new(pick.label());
    row.leading = Leading::Provider(provider_id.clone(), pick.provider_icon());
    row.check_slot = true;
    row.key = format!("{}:{provider_id}/{model_id}", flags.section);
    let qualifier = if flags.qualified {
        format!("{} · ", pick.provider_label())
    } else {
        String::new()
    };
    match pick.availability {
        Availability::Ready => {
            row.description = format!("{qualifier}{model_id}");
            if let Some(model) = pick.model {
                row.facts = ModelFacts::read(model);
                if let Some(description) = model["description"]
                    .as_str()
                    .filter(|s| !s.is_empty() && *s != model_id.as_str())
                {
                    row.description.push_str(" · ");
                    row.description.push_str(description);
                }
            }
            row.selected = rc.selected.as_ref() == Some(&pick.r);
            row.action = Some(RowAction::SelectModel {
                provider: provider_id.clone(),
                model: model_id.clone(),
            });
        }
        Availability::Loading => {
            row.disabled = true;
            row.loading = true;
            row.description = format!("{qualifier}{model_id}");
            row.value = t("modelSelector.loadingShort");
        }
        Availability::Unavailable => {
            row.disabled = true;
            row.description = format!("{qualifier}{}", t("modelSelector.unavailable"));
        }
    }
    let favorite = rc.favorites.contains(&pick.r);
    // model-browser.tsx SelectableModelRow profileAction.
    let profile_action = if flags.profiles && pick.selectable() && !model_id.is_empty() {
        let key = (provider_id.as_str(), model_id.as_str());
        Some(match rc.profiles.get(&key).copied() {
            None => Trailing {
                icon: "plus",
                action: RowAction::CreateProfileFromModel(serde_json::json!({
                    "provider": provider_id,
                    "model": model_id,
                    "name": row.label,
                })),
                label: t("modelSelector.createProfileFromModel"),
                active: false,
            },
            Some((profile, 1)) => Trailing {
                icon: "pencil",
                action: RowAction::EditProfile(profile.clone()),
                label: t_args(
                    "modelSelector.editProfileLabel",
                    &[("name", s(get(profile, "name")))],
                ),
                active: false,
            },
            Some((_, count)) => {
                let count = count.to_string();
                Trailing {
                    icon: "pencil",
                    action: RowAction::OpenProfiles,
                    label: t_args(
                        "modelSelector.editProfilesCount",
                        &[("count", count.as_str())],
                    ),
                    active: false,
                }
            }
        })
    } else {
        None
    };
    row.trailing.push(Trailing {
        icon: "star",
        action: RowAction::ToggleFavorite {
            provider: pick.r.provider,
            model: pick.r.model,
        },
        label: t(if favorite {
            "modelSelector.removeFavorite"
        } else {
            "modelSelector.addFavorite"
        }),
        active: favorite,
    });
    row.trailing.extend(profile_action);
    row
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::rc::Rc;

    #[test]
    fn omp_session_keeps_attached_advisors_visible_without_offering_unavailable_controls() {
        let mut ctl = Controller::new(0);
        ctl.agent.agent = json!({"provider":"custom","model":"p/m",
            "features":[{"id":"omp_plan_mode","type":"toggle","value":false}],
            "runtimeInfo":{"model":"p/m","extra":{"ompSession":{
                "fastModeSupported":false,"fastModeActive":true,"computerActive":false,
                "dictationAvailable":true,"advisorEnabled":true,
                "advisors":[{"name":"critic","model":"p/reviewer","status":"error"},
                    {"name":"other","status":"no_model"}]}}}})
        .into();
        let mut sheet = SheetState::new(&ctl);
        sheet.config =
            Some(json!({"provider":"custom","model":"p/m","featureValues":{"omp_plan_mode":true}}));
        sheet.build(&ctl, "", false, ModelPicks::default());
        let row = |label: &str| sheet.rows.iter().find(|r| r.label == label).unwrap();
        assert_eq!(
            row(&t("agentControls.omp.plan")).value,
            t("agentControls.features.off")
        );
        assert_eq!(row("Fast").value, t("agentControls.omp.alwaysOn"));
        assert!(row("Fast").action.is_none());
        assert_eq!(row("critic").description, "p/reviewer");
        assert_eq!(row("critic").value, t("agentControls.omp.error"));
        assert!(row("other").description.is_empty());
        assert_eq!(
            row(&t("agentControls.omp.dictation")).value,
            t("agentControls.omp.available")
        );
        assert!(row(&t("agentControls.omp.computer")).action.is_none());
        sheet.config.as_mut().unwrap()["model"] = json!("p/next");
        sheet.build(&ctl, "", false, ModelPicks::default());
        assert!(sheet.rows.iter().all(|r| r.label != "critic"));
    }

    #[test]
    fn omp_session_chooser_uses_the_current_ceiling_even_while_the_catalog_is_stale() {
        let mut ctl = Controller::new(0);
        ctl.agent.agent = json!({"provider":"custom","thinkingOptionId":"low",
            "runtimeInfo":{"model":"local/one","thinkingOptionId":"deep-next",
                "extra":{"ompThinkingOptions":[{"id":"auto"},{"id":"deep-next"}]}}})
        .into();
        ctl.providers = Rc::from([json!({"provider":"custom","models":[
            {"id":"local/one","thinkingOptions":[{"id":"low"}]},
            {"id":"local/two","thinkingOptions":[{"id":"off"},{"id":"new","isDefault":true}]}
        ]})]);
        let mut sheet = SheetState::new(&ctl);
        sheet.push(Page::Thinking);
        sheet.build(&ctl, "", true, ModelPicks::default());
        let selected = |s: &SheetState| {
            s.rows
                .iter()
                .filter_map(|row| match &row.action {
                    Some(RowAction::Choose(id)) if row.selected => Some(id.clone()),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(selected(&sheet), ["deep-next"]);
        let config = ctl.config();
        let model = ControlsModel {
            providers: &ctl.providers,
            config: &config,
            modes: &[],
            features: &[],
        };
        sheet.config = Some(model.with_model("custom", "local/two"));
        sheet.build(&ctl, "", true, ModelPicks::default());
        assert_eq!(selected(&sheet), ["new"]);
        ctl.agent.agent = json!({"provider":"custom","runtimeInfo":{"model":"local/two",
            "extra":{"ompThinkingOptions":[]}}})
        .into();
        sheet.build(&ctl, "", true, ModelPicks::default());
        assert!(sheet.rows.is_empty());
    }

    #[test]
    fn omp_plan_rows_follow_catalog_refresh_without_changing_the_selection() {
        let mut ctl = Controller::new(0);
        ctl.agent.agent = json!({"provider":"custom","model":"gateway/vendor/one"}).into();
        let catalog = |metadata: Value| -> Rc<[Value]> {
            Rc::from([json!({"provider":"custom","models":[
                {"id":"gateway/vendor/one","label":"One","contextWindowMaxTokens":1_048_576,"metadata":metadata}
            ]})])
        };
        ctl.providers = catalog(json!({"ompIncludedInPlan":true,"ompRemoteCompaction":true,
            "ompListPriceUsdPerMillion":{"input":0.15,"output":0.6}}));
        let mut sheet = SheetState::new(&ctl);
        sheet.build(&ctl, "one", true, ModelPicks::default());
        let row = &sheet.rows[0];
        assert!(row.selected && row.facts.included && row.facts.context_line(false));
        assert_eq!(row.description, "gateway/vendor/one");
        assert_eq!(
            row.action,
            Some(RowAction::SelectModel {
                provider: "custom".into(),
                model: "gateway/vendor/one".into(),
            })
        );
        let mut text = String::new();
        row.facts.write_context(&mut text);
        assert!(text.contains("1,048,576") && text.contains(&t("modelSelector.remoteCompaction")));
        ModelFacts::write_list_price(&mut text, row.facts.list_price.unwrap());
        assert!(text.starts_with(&t("modelSelector.listPrice")));
        assert!(text.contains("$0.15") && text.contains("$0.6"));

        ctl.providers = catalog(json!({"ompListPriceUsdPerMillion":{"input":2,"output":10}}));
        sheet.build(&ctl, "one", true, ModelPicks::default());
        let row = &sheet.rows[0];
        assert!(row.selected && row.facts.trailing_context(false));
        assert!(row.facts.context_line(true) && !row.facts.trailing_context(true));
        assert!(!row.facts.included && row.facts.list_price.is_none());
    }

    #[test]
    fn search_rows_follow_profile_counts_and_favorites_across_refreshes() {
        let mut ctl = Controller::new(0);
        ctl.agent.agent = json!({"provider":"p","model":"first"}).into();
        ctl.providers = Rc::from([json!({"provider":"p","models":[
            {"id":"first","label":"First model"},
            {"id":"second","label":"Second model"}
        ]})]);
        let profile = json!({"provider":"p","model":"second","name":"Profile"});
        ctl.profiles = vec![
            profile.clone(),
            json!({"provider":"other","model":"second"}),
        ];
        let mut sheet = SheetState::new(&ctl);
        let picks = ModelPicks {
            favorites: vec![ModelRef::new("p", "second")],
            recents: Vec::new(),
        };
        sheet.build(&ctl, "MODEL", true, picks);
        let [second, first] = sheet.rows.as_slice() else {
            panic!("expected one search row per model");
        };
        assert!(second.trailing[0].active);
        assert_eq!(second.trailing[1].action, RowAction::EditProfile(profile));
        assert!(first.selected);
        assert_eq!(
            first.trailing[1].action,
            RowAction::CreateProfileFromModel(
                json!({"provider":"p","model":"first","name":"First model"})
            )
        );
        ctl.profiles
            .push(json!({"provider":"p","model":"second","name":"More"}));
        sheet.build(&ctl, "second", true, ModelPicks::default());
        assert!(!sheet.rows[0].trailing[0].active);
        assert_eq!(sheet.rows[0].trailing[1].action, RowAction::OpenProfiles);
    }

    #[test]
    fn pending_model_waits_for_its_own_reasoning_selection() {
        let mut ctl = Controller::new(0);
        let active = |model, effort| json!({"provider":"codex","runtimeInfo":{"model":model,"thinkingOptionId":effort}});
        ctl.agent.agent = active("previous", "high").into();
        let mut sheet = SheetState::new(&ctl);
        sheet.config = Some(json!({"provider":"codex","model":"next"}));
        assert!(sheet.config(&ctl)["thinkingOptionId"].is_null());
        ctl.agent.agent = active("next", "low").into();
        assert_eq!(sheet.config(&ctl)["thinkingOptionId"], "low");
        sheet.config.as_mut().unwrap()["thinkingOptionId"] = json!("medium");
        assert_eq!(sheet.config(&ctl)["thinkingOptionId"], "medium");
    }

    #[test]
    fn model_recovery_lists_only_explicit_replacements_for_the_session_provider() {
        let mut ctl = Controller::new(0);
        ctl.agent.agent = json!({
            "provider":"custom-omp",
            "model":"removed/old",
            "preparation":{"status":"failed","recovery":"select_model"},
        })
        .into();
        ctl.providers_loaded = true;
        let other = json!({"provider":"other","models":[{"id":"other/model"}]});
        ctl.providers = Rc::from([
            other.clone(),
            json!({"provider":"custom-omp","models":[{"id":"new/replacement","isDefault":true}]}),
        ]);

        let mut sheet = SheetState::new(&ctl);
        assert_eq!(sheet.page(), Page::Models);
        let view = sheet.build(&ctl, "", true, ModelPicks::default());
        assert!(!view.back);
        let choices: Vec<_> = sheet
            .rows
            .iter()
            .filter_map(|row| match &row.action {
                Some(RowAction::SelectModel { provider, model }) => {
                    assert!(!row.selected);
                    Some((provider.as_str(), model.as_str()))
                }
                _ => None,
            })
            .collect();
        assert_eq!(choices, [("custom-omp", "new/replacement")]);

        // When the daemon does not have a stored model ID, the catalog default
        // is still just an option, not a selected replacement.
        std::sync::Arc::make_mut(&mut ctl.agent.agent)["model"] = Value::Null;
        sheet.build(&ctl, "", true, ModelPicks::default());
        assert!(sheet.rows.iter().all(|row| !row.selected));

        ctl.providers = Rc::from([other]);
        assert!(
            sheet
                .build(&ctl, "", true, ModelPicks::default())
                .empty
                .is_some()
        );
        assert!(sheet.rows.is_empty());

        ctl.agent.agent = json!({"preparation":{"status":"failed"}}).into();
        assert_eq!(SheetState::new(&ctl).page(), Page::Root);
    }
}
