//! Model selector favorites and recents, and the pure projection the model sheet draws from
//! them: the root page's quick switch, the full list's Favorites / Recent / provider groups,
//! and cross-provider search.
//!
//! Both lists persist in the client preference [`MODEL_PICKS_KEY`], per host:
//! `{ "<hostId>": { "favorites": [ref], "recents": [ref] } }` with each `ref`
//! `{ "provider": "<id>", "model": "<id>" }`. Favorites survive a model leaving the catalog
//! (they show as unavailable until unpinned); recents only ever show what can be picked now.

use super::agent_form::selectable;
use super::controls_model::{model_label, models_of};
use super::json::*;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};

/// Client preference holding the per-host favorites and recents.
pub const MODEL_PICKS_KEY: &str = "modelSelectorPicks";
/// Recent rows shown after favorites are removed from them.
pub const RECENT_SHOWN: usize = 5;
/// Recents kept on disk, so pinning a few still leaves a full recent list.
const RECENT_KEPT: usize = 10;
/// Rows of the root page's quick switch.
pub const QUICK_MAX: usize = 6;
/// Provider groups longer than this start collapsed in the full list unless they hold the
/// current selection.
pub const COLLAPSE_AT: usize = 8;

/// One model of one provider, as the preference stores it.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ModelRef {
    pub provider: String,
    pub model: String,
}

impl ModelRef {
    pub fn new(provider: impl Into<String>, model: impl Into<String>) -> Self {
        Self {
            provider: provider.into(),
            model: model.into(),
        }
    }

    fn parse(value: &Value) -> Option<Self> {
        let provider = s(get(value, "provider")).trim();
        let model = s(get(value, "model")).trim();
        (!provider.is_empty() && !model.is_empty()).then(|| Self::new(provider, model))
    }

    fn to_value(&self) -> Value {
        json!({"provider": self.provider, "model": self.model})
    }
}

/// One host's favorites (pin order) and recents (most recent first).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ModelPicks {
    pub favorites: Vec<ModelRef>,
    pub recents: Vec<ModelRef>,
}

impl ModelPicks {
    /// `host`'s picks from the whole preference value; malformed entries are skipped.
    pub fn read(preference: &Value, host: &str) -> Self {
        let entry = get(preference, host);
        let refs = |key: &str| {
            let mut out: Vec<ModelRef> = Vec::new();
            for r in list_ref(get(entry, key)).iter().filter_map(ModelRef::parse) {
                if !out.contains(&r) {
                    out.push(r);
                }
            }
            out
        };
        Self {
            favorites: refs("favorites"),
            recents: refs("recents"),
        }
    }

    pub fn is_favorite(&self, provider: &str, model: &str) -> bool {
        self.favorites
            .iter()
            .any(|r| r.provider == provider && r.model == model)
    }

    /// The whole preference value with this host's entry replaced; other hosts are kept.
    fn write(&self, preference: &Value, host: &str) -> Value {
        let mut whole = obj(preference);
        whole.insert(
            host.to_owned(),
            json!({
                "favorites": self.favorites.iter().map(ModelRef::to_value).collect::<Vec<_>>(),
                "recents": self.recents.iter().map(ModelRef::to_value).collect::<Vec<_>>(),
            }),
        );
        Value::Object(whole)
    }

    /// These picks with `current`, the model in use, counted as the most recent one when no
    /// recent lists it yet: once a model is in use the quick switch is never empty.
    pub fn seeded(mut self, current: Option<&ModelRef>) -> Self {
        if let Some(current) = current
            && !self.recents.contains(current)
        {
            self.recents.insert(0, current.clone());
        }
        self
    }
}

/// The preference value with `model` pinned on `host`, or unpinned when it already was.
pub fn toggle_favorite(preference: &Value, host: &str, model: &ModelRef) -> Value {
    let mut picks = ModelPicks::read(preference, host);
    match picks.favorites.iter().position(|r| r == model) {
        Some(index) => {
            picks.favorites.remove(index);
        }
        None => picks.favorites.push(model.clone()),
    }
    picks.write(preference, host)
}

/// The preference value with `model` moved to the front of `host`'s recents. `previous`, the
/// model in use before this choice, is kept behind it when it was not listed yet, so the
/// model a session started with stays one tap away.
pub fn record_recent(
    preference: &Value,
    host: &str,
    previous: Option<&ModelRef>,
    model: &ModelRef,
) -> Value {
    let mut picks = ModelPicks::read(preference, host).seeded(previous);
    picks.recents.retain(|r| r != model);
    picks.recents.insert(0, model.clone());
    picks.recents.truncate(RECENT_KEPT);
    picks.write(preference, host)
}

/// What a provider entry can offer right now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProviderState {
    Ready,
    Loading,
    Failed,
    Disabled,
}

pub fn provider_state(provider: &Value) -> ProviderState {
    if get(provider, "enabled") == &Value::Bool(false) {
        return ProviderState::Disabled;
    }
    if selectable(provider).next().is_some() {
        return ProviderState::Ready;
    }
    let status = s(get(provider, "status"));
    if status == "loading" && get(provider, "error").is_null() {
        ProviderState::Loading
    } else if !get(provider, "error").is_null() || matches!(status, "error" | "unavailable") {
        ProviderState::Failed
    } else {
        ProviderState::Ready
    }
}

/// Whether a remembered model can be picked now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Availability {
    Ready,
    /// Its provider is still listing models.
    Loading,
    /// The provider is disabled, failed, gone, or no longer lists the model.
    Unavailable,
}

/// A model row of the sheet: the reference, its catalog entries when present. The entries are
/// borrowed from the provider catalog, which a model list reads once per row on every draw.
#[derive(Clone, Debug, PartialEq)]
pub struct Pick<'a> {
    pub r: ModelRef,
    pub provider: Option<&'a Value>,
    pub model: Option<&'a Value>,
    pub availability: Availability,
}

impl<'a> Pick<'a> {
    /// A catalog model of a ready provider.
    pub fn ready(provider: &'a Value, model: &'a Value) -> Self {
        Self {
            r: ModelRef::new(owned(get(provider, "provider")), owned(get(model, "id"))),
            provider: Some(provider),
            model: Some(model),
            availability: Availability::Ready,
        }
    }

    pub fn selectable(&self) -> bool {
        self.availability == Availability::Ready
    }

    pub fn label(&self) -> String {
        self.model
            .map(model_label)
            .unwrap_or_else(|| self.r.model.clone())
    }

    pub fn provider_label(&self) -> &str {
        self.provider
            .map(|p| s_or(get(p, "label"), &self.r.provider))
            .unwrap_or(&self.r.provider)
    }

    pub fn provider_icon(&self) -> String {
        self.provider
            .map(|p| owned(get(p, "iconSvg")))
            .unwrap_or_default()
    }
}

/// Remember only requested IDs, not the whole catalog. An unresolved pin keeps its
/// original position among other unavailable pins; a loading pin follows provider order.
struct Remembered<'a, 'p> {
    reference: &'p ModelRef,
    provider: Option<&'a Value>,
    model: Option<&'a Value>,
    rank: (usize, usize),
}

impl<'a, 'p> Remembered<'a, 'p> {
    fn new(reference: &'p ModelRef) -> Self {
        Self {
            reference,
            provider: None,
            model: None,
            rank: (usize::MAX, usize::MAX),
        }
    }

    fn pick(self) -> Pick<'a> {
        let availability = if self.model.is_some() {
            Availability::Ready
        } else if self.rank.0 != usize::MAX {
            Availability::Loading
        } else {
            Availability::Unavailable
        };
        Pick {
            r: self.reference.clone(),
            provider: self.provider,
            model: self.model,
            availability,
        }
    }
}

fn remembered<'a>(providers: &'a [Value], picks: &ModelPicks, scope: Option<&str>) -> Sections<'a> {
    let mut favorites: Vec<_> = picks
        .favorites
        .iter()
        .filter(|r| in_scope(scope, &r.provider))
        .map(Remembered::new)
        .collect();
    let mut recents: Vec<_> = picks
        .recents
        .iter()
        .filter(|r| in_scope(scope, &r.provider) && !picks.favorites.contains(r))
        .map(Remembered::new)
        .collect();
    let mut pending = HashMap::<_, HashMap<_, _>>::new();
    for row in favorites.iter_mut().chain(&mut recents) {
        let r = row.reference;
        pending
            .entry(r.provider.as_str())
            .or_default()
            .insert(r.model.as_str(), row);
    }
    for (provider_index, provider) in providers.iter().enumerate() {
        if pending.is_empty() {
            break;
        }
        // Only the first provider, and the first selectable instance of each ID, count.
        let Some(mut wanted) = pending.remove(s(get(provider, "provider"))) else {
            continue;
        };
        let state = provider_state(provider);
        if state == ProviderState::Ready {
            for (index, model) in selectable(provider).enumerate() {
                if let Some(row) = wanted.remove(s(get(model, "id"))) {
                    row.provider = Some(provider);
                    row.model = Some(model);
                    row.rank = (provider_index, index);
                    if wanted.is_empty() {
                        break;
                    }
                }
            }
        }
        for row in wanted.into_values() {
            row.provider = Some(provider);
            if state == ProviderState::Loading {
                row.rank.0 = provider_index;
            }
        }
    }
    favorites.sort_by_key(|row| row.rank);
    Sections {
        favorites: favorites.into_iter().map(Remembered::pick).collect(),
        recents: recents
            .into_iter()
            .filter(|row| row.model.is_some())
            .take(RECENT_SHOWN)
            .map(Remembered::pick)
            .collect(),
        groups: Vec::new(),
    }
}

/// One provider of the full list.
#[derive(Clone, Debug, PartialEq)]
pub struct Group<'a> {
    pub provider: &'a Value,
    pub state: ProviderState,
    pub models: Vec<&'a Value>,
}

impl Group<'_> {
    pub fn id(&self) -> &str {
        s(get(self.provider, "provider"))
    }

    pub fn label(&self) -> &str {
        s_or(get(self.provider, "label"), self.id())
    }
}

/// The full list's sections. `favorites` keeps unavailable pins (flagged) after the
/// available ones in catalog order; `recents` holds only selectable, unpinned models.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Sections<'a> {
    pub favorites: Vec<Pick<'a>>,
    pub recents: Vec<Pick<'a>>,
    pub groups: Vec<Group<'a>>,
}

/// Whether `provider` belongs to the sheet: `scope` is the one provider a running agent may
/// still use, `None` when any provider can be chosen.
fn in_scope(scope: Option<&str>, provider: &str) -> bool {
    scope.is_none_or(|only| only == provider)
}

pub fn sections<'a>(
    providers: &'a [Value],
    picks: &ModelPicks,
    scope: Option<&str>,
) -> Sections<'a> {
    let groups = providers
        .iter()
        .filter(|p| in_scope(scope, s(get(p, "provider"))))
        .map(|provider| {
            let state = provider_state(provider);
            Group {
                provider,
                state,
                models: if state == ProviderState::Ready {
                    models_of(provider)
                } else {
                    Vec::new()
                },
            }
        })
        .collect();
    Sections {
        groups,
        ..remembered(providers, picks, scope)
    }
}

/// Which list the root page's quick switch shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QuickKind {
    Favorites,
    Recents,
}

/// The root page's one-tap rows: selectable favorites, or recents when no favorite can be
/// picked; `None` when there is nothing to offer.
pub fn quick_switch<'a>(
    providers: &'a [Value],
    picks: &ModelPicks,
    scope: Option<&str>,
) -> Option<(QuickKind, Vec<Pick<'a>>)> {
    let mut rows = remembered(providers, picks, scope);
    rows.favorites.retain(Pick::selectable);
    if !rows.favorites.is_empty() {
        rows.favorites.truncate(QUICK_MAX);
        return Some((QuickKind::Favorites, rows.favorites));
    }
    (!rows.recents.is_empty()).then_some((QuickKind::Recents, rows.recents))
}

/// Cross-provider search: selectable matches, favorites first, then recents, then the rest
/// in catalog order, each model once. `query` is trimmed and compared case-insensitively.
pub fn search<'a>(
    providers: &'a [Value],
    picks: &ModelPicks,
    scope: Option<&str>,
    query: &str,
) -> Vec<Pick<'a>> {
    let query = query.trim().to_lowercase();
    let rows = remembered(providers, picks, scope);
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let matches = |field: &str| query.is_empty() || field.to_lowercase().contains(&query);
    let matches_model = |model: &Value| {
        matches(s(get(model, "id")))
            || matches(s(get(model, "label")))
            || matches(s(get(model, "description")))
    };
    for pick in rows.favorites.into_iter().chain(rows.recents) {
        if let (Some(provider), Some(model)) = (pick.provider, pick.model)
            && (matches(pick.provider_label()) || matches_model(model))
            && seen.insert((s(get(provider, "provider")), s(get(model, "id"))))
        {
            out.push(pick);
        }
    }
    for provider in providers {
        let id = s(get(provider, "provider"));
        if !in_scope(scope, id) || get(provider, "enabled") == false {
            continue;
        }
        let provider_match = matches(s_or(get(provider, "label"), id));
        for model in selectable(provider) {
            if (provider_match || matches_model(model)) && seen.insert((id, s(get(model, "id")))) {
                out.push(Pick::ready(provider, model));
            }
        }
    }
    out
}

/// Whether a provider group starts collapsed: only long groups among several, and never the
/// one holding the current selection.
pub fn starts_collapsed(group_len: usize, holds_selection: bool, group_count: usize) -> bool {
    group_count > 1 && group_len > COLLAPSE_AT && !holds_selection
}

#[cfg(test)]
mod tests {
    use super::*;

    fn provider(id: &str, models: &[&str]) -> Value {
        json!({
            "provider": id,
            "label": id.to_uppercase(),
            "status": "ready",
            "models": models
                .iter()
                .map(|m| json!({"id": m, "label": format!("{m} label")}))
                .collect::<Vec<_>>(),
        })
    }

    fn picks(favorites: &[(&str, &str)], recents: &[(&str, &str)]) -> ModelPicks {
        let refs = |list: &[(&str, &str)]| {
            list.iter()
                .map(|(p, m)| ModelRef::new(*p, *m))
                .collect::<Vec<_>>()
        };
        ModelPicks {
            favorites: refs(favorites),
            recents: refs(recents),
        }
    }

    fn ids(list: &[Pick]) -> Vec<String> {
        list.iter()
            .map(|p| format!("{}/{}", p.r.provider, p.r.model))
            .collect()
    }

    #[test]
    fn favorites_toggle_and_persist_per_host() {
        let opus = ModelRef::new("claude", "opus");
        let pref = toggle_favorite(&Value::Null, "host-a", &opus);
        let pref = toggle_favorite(&pref, "host-b", &ModelRef::new("codex", "gpt"));
        assert!(ModelPicks::read(&pref, "host-a").is_favorite("claude", "opus"));
        assert!(!ModelPicks::read(&pref, "host-b").is_favorite("claude", "opus"));
        let pref = toggle_favorite(&pref, "host-a", &opus);
        assert!(ModelPicks::read(&pref, "host-a").favorites.is_empty());
        assert_eq!(ModelPicks::read(&pref, "host-b").favorites.len(), 1);
    }

    #[test]
    fn malformed_and_duplicate_entries_are_skipped() {
        let pref = json!({"h": {"favorites": [
            {"provider": "a", "model": "x"},
            {"provider": "a", "model": "x"},
            {"provider": "", "model": "y"},
            "junk",
        ]}});
        assert_eq!(
            ModelPicks::read(&pref, "h").favorites,
            vec![ModelRef::new("a", "x")]
        );
        assert_eq!(ModelPicks::read(&json!("bad"), "h"), ModelPicks::default());
    }

    #[test]
    fn recents_move_to_front_dedupe_and_cap() {
        let mut pref = Value::Null;
        for index in 0..12 {
            let model = ModelRef::new("p", format!("m{index}"));
            pref = record_recent(&pref, "h", None, &model);
        }
        pref = record_recent(&pref, "h", None, &ModelRef::new("p", "m5"));
        let recents = ModelPicks::read(&pref, "h").recents;
        assert_eq!(recents.len(), RECENT_KEPT);
        assert_eq!(recents[0].model, "m5");
        assert_eq!(recents[1].model, "m11");
        assert_eq!(recents.iter().filter(|r| r.model == "m5").count(), 1);
    }

    #[test]
    fn current_model_seeds_recents_and_survives_the_next_choice() {
        let providers = [provider("a", &["1", "2", "3"])];
        let current = ModelRef::new("a", "1");
        // First use: nothing saved, the model in use still fills the quick switch.
        let p = ModelPicks::default().seeded(Some(&current));
        let (kind, rows) = quick_switch(&providers, &p, None).unwrap();
        assert_eq!(kind, QuickKind::Recents);
        assert_eq!(ids(&rows), ["a/1"]);
        // Seeding never reorders an already listed model and still yields to favorites.
        let p = picks(&[("a", "1")], &[("a", "2")]).seeded(Some(&current));
        assert_eq!(ids(&sections(&providers, &p, None).recents), ["a/2"]);
        let p = picks(&[], &[("a", "2"), ("a", "1")]).seeded(Some(&current));
        assert_eq!(ids(&sections(&providers, &p, None).recents), ["a/2", "a/1"]);
        // Choosing another model keeps the one the session started with behind it.
        let pref = record_recent(&Value::Null, "h", Some(&current), &ModelRef::new("a", "3"));
        let recents = ModelPicks::read(&pref, "h").recents;
        assert_eq!(recents, [ModelRef::new("a", "3"), current.clone()]);
        let pref = record_recent(&pref, "h", Some(&ModelRef::new("a", "3")), &current);
        assert_eq!(
            ModelPicks::read(&pref, "h").recents,
            [current, ModelRef::new("a", "3")]
        );
    }

    #[test]
    fn favorites_follow_catalog_order_with_unavailable_last() {
        let providers = [provider("a", &["a1", "a2"]), provider("b", &["b1"])];
        let p = picks(
            &[
                ("b", "b1"),
                ("gone", "x"),
                ("a", "a2"),
                ("a", "removed"),
                ("a", "a1"),
            ],
            &[],
        );
        let sections = sections(&providers, &p, None);
        assert_eq!(
            ids(&sections.favorites),
            ["a/a1", "a/a2", "b/b1", "gone/x", "a/removed"]
        );
        let flags: Vec<bool> = sections.favorites.iter().map(Pick::selectable).collect();
        assert_eq!(flags, [true, true, true, false, false]);
    }

    #[test]
    fn recents_dedupe_against_favorites_drop_unavailable_and_cap() {
        let providers = [provider("a", &["1", "2", "3", "4", "5", "6", "7", "8"])];
        let recents: Vec<(&str, &str)> = ["2", "gone", "1", "3", "4", "5", "6", "7"]
            .iter()
            .map(|m| ("a", *m))
            .collect();
        let p = picks(&[("a", "2")], &recents);
        let sections = sections(&providers, &p, None);
        assert_eq!(ids(&sections.recents), ["a/1", "a/3", "a/4", "a/5", "a/6"]);
    }

    #[test]
    fn loading_and_failed_providers_flag_their_favorites() {
        let loading = json!({"provider": "l", "status": "loading", "models": []});
        let failed = json!({"provider": "f", "status": "error", "error": "boom", "models": []});
        let disabled = json!({"provider": "d", "enabled": false, "status": "ready",
            "models": [{"id": "x"}]});
        let providers = [loading, failed, disabled];
        let p = picks(&[("l", "x"), ("f", "x"), ("d", "x")], &[("l", "y")]);
        let s = sections(&providers, &p, None);
        let states: Vec<Availability> = s.favorites.iter().map(|p| p.availability).collect();
        assert_eq!(
            states,
            [
                Availability::Loading,
                Availability::Unavailable,
                Availability::Unavailable
            ]
        );
        assert!(s.recents.is_empty());
        let groups: Vec<ProviderState> = s.groups.iter().map(|g| g.state).collect();
        assert_eq!(
            groups,
            [
                ProviderState::Loading,
                ProviderState::Failed,
                ProviderState::Disabled
            ]
        );
        assert!(s.groups.iter().all(|g| g.models.is_empty()));
        assert_eq!(quick_switch(&providers, &p, None), None);
    }

    #[test]
    fn quick_switch_prefers_selectable_favorites_then_recents() {
        let providers = [provider("a", &["1", "2", "3", "4", "5", "6", "7", "8"])];
        let all: Vec<(&str, &str)> = ["1", "2", "3", "4", "5", "6", "7", "8"]
            .iter()
            .map(|m| ("a", *m))
            .collect();
        let (kind, rows) = quick_switch(&providers, &picks(&all, &[]), None).unwrap();
        assert_eq!(kind, QuickKind::Favorites);
        assert_eq!(rows.len(), QUICK_MAX);

        let p = picks(&[("a", "gone")], &[("a", "3")]);
        let (kind, rows) = quick_switch(&providers, &p, None).unwrap();
        assert_eq!(kind, QuickKind::Recents);
        assert_eq!(ids(&rows), ["a/3"]);
    }

    #[test]
    fn scope_limits_every_section_to_one_provider() {
        let providers = [provider("a", &["1"]), provider("b", &["1"])];
        let p = picks(&[("a", "1"), ("b", "1")], &[("b", "1"), ("a", "1")]);
        let s = sections(&providers, &picks(&[("b", "1")], &[("a", "1")]), Some("a"));
        assert!(s.favorites.is_empty());
        assert_eq!(ids(&s.recents), ["a/1"]);
        assert_eq!(s.groups.len(), 1);
        assert_eq!(ids(&search(&providers, &p, Some("b"), "1")), ["b/1"]);
    }

    #[test]
    fn search_spans_sections_once_with_favorites_and_recents_first() {
        let providers = [
            provider("claude", &["opus", "sonnet", "haiku"]),
            provider("codex", &["gpt-opus", "mini"]),
        ];
        let p = picks(
            &[("codex", "gpt-opus")],
            &[("claude", "sonnet"), ("claude", "opus")],
        );
        assert_eq!(
            ids(&search(&providers, &p, None, "  OPUS ")),
            ["codex/gpt-opus", "claude/opus"]
        );
        // Provider labels match too; favorites and recents lead, nothing repeats.
        assert_eq!(
            ids(&search(&providers, &p, None, "claude")),
            ["claude/sonnet", "claude/opus", "claude/haiku"]
        );
        assert!(search(&providers, &p, None, "nothing").is_empty());
    }

    #[test]
    fn search_skips_unavailable_models() {
        let providers = [
            provider("a", &["opus"]),
            json!({"provider": "b", "status": "error", "error": "x", "models": []}),
            json!({"provider": "c", "enabled": false, "status": "ready",
                "models": [{"id": "opus"}]}),
        ];
        let p = picks(&[("b", "opus"), ("a", "gone-opus")], &[]);
        assert_eq!(ids(&search(&providers, &p, None, "opus")), ["a/opus"]);
    }

    #[test]
    fn pins_use_first_provider_and_first_visible_id_even_while_loading() {
        let providers = [
            json!({"provider":"a","status":"loading","models":[{"id":"x","isSelectable":false}]}),
            provider("a", &["x"]),
            json!({"provider":"b","models":[
                {"id":"x","isSelectable":false},
                {"id":"x","label":"First"},
                {"id":"x","label":"Second"},
                {"id":"other"}
            ]}),
        ];
        let p = picks(
            &[
                ("b", "absent"),
                ("b", "x"),
                ("a", "y"),
                ("a", "x"),
                ("gone", "x"),
            ],
            &[("a", "x"), ("b", "other")],
        );
        let rows = sections(&providers, &p, None);
        assert_eq!(
            ids(&rows.favorites),
            ["a/y", "a/x", "b/x", "b/absent", "gone/x"]
        );
        assert_eq!(rows.favorites[1].availability, Availability::Loading);
        assert_eq!(rows.favorites[2].label(), "First");
        assert_eq!(ids(&rows.recents), ["b/other"]);
        let (kind, quick) = quick_switch(&providers, &p, None).unwrap();
        assert_eq!(kind, QuickKind::Favorites);
        assert_eq!(ids(&quick), ["b/x"]);
    }

    #[test]
    fn search_deduplicates_only_matching_visible_rows_and_folds_unicode() {
        let providers = [
            json!({"provider":"a","label":"Ärger","models":[
                {"id":"one","label":"First"},
                {"id":"one","label":"Visible","description":"ΔΟΚΙΜΉ"},
                {"id":"two","label":"ΔΟΚΙΜΉ","isSelectable":false}
            ]}),
            provider("b", &["one"]),
        ];
        let p = picks(&[("a", "one")], &[("b", "one")]);
        let matches = search(&providers, &p, None, "  δοκιμή ");
        assert_eq!(ids(&matches), ["a/one"]);
        assert_eq!(matches[0].label(), "Visible");
        let matches = search(&providers, &p, None, "ÄRGER");
        assert_eq!(ids(&matches), ["a/one"]);
        assert_eq!(matches[0].label(), "First");
    }

    #[test]
    fn long_groups_collapse_unless_selected_or_alone() {
        assert!(starts_collapsed(COLLAPSE_AT + 1, false, 2));
        assert!(!starts_collapsed(COLLAPSE_AT + 1, true, 2));
        assert!(!starts_collapsed(COLLAPSE_AT + 1, false, 1));
        assert!(!starts_collapsed(COLLAPSE_AT, false, 3));
    }
}
