//! `ChatPanel`, the chat tab root (agent_panel.dart AgentPanel minus the
//! composer internals, which ComposerPanel owns, + chrome/stream_chrome.dart):
//! the virtualized stream with sticky bottom and reading hold, older-history
//! pagination, chat find, the outline rail, the track bar, callouts, toasts,
//! conversation actions (rename, fork, reload/unarchive, usage, detach,
//! archive, delete), rewind, permission responses, file links, compact detail
//! sheets, the image lightbox and the subagent sheet. Session state lives in
//! the module-level store (`store.rs`); the panel only presents it.

use super::aside::{self, Aside};
use super::attachment_export::{Export as LightboxExport, HostRoute, Mode as ExportMode, Original};
use super::attention::{self, AttentionClear};
use super::canvas::*;
use super::chat_row::{ChatRowEvent, ChatRowWidgetRefExt, RowEventKind, RowModel};
use super::chrome::{self, Callout, NonReady, Toast, ToastVariant};
use super::composer_bridge as bridge;
use super::context_menu::{self, ContextMenu, Picked};
use super::extension_ui::ExtensionDock;
use super::find::{self, FindController, Phase as FindPhase};
use super::fold::TimelineShape;
use super::i18n::{t, ta};
use super::images::{self, ImageState};
use super::json::*;
use super::layout::*;
use super::lightbox;
use super::links::{self, InlinePathTarget, Resolution};
use super::outline::{self, Rail, RailEvent};
use super::paint::{Draw, Look, MOBILE, RowState, now_seconds};
use super::permission;
use super::rows::{self, FindTarget, LiveFooter, RowContext, RowItem, RowKind};
use super::session::{
    ActionKind, ChatSession, Completion, Cursor, ExecutionStatus, Io, SessionKey, SyncStatus,
};
use super::store::{TimelineStore, with_store};
use super::task_controls;
use super::tool_detail::{Failure as DetailFailure, ToolDetails};
use super::tool_sheet::SheetMotion;
use super::tracks::{self, DeleteFinished, SubagentRow, TRACKS_PANELS, TrackModel, TrackPanel};
use crate::common::file_drop::FileDropZone;
use crate::common::overlay::{
    self, AnchoredPopover, DrawLayerScrim, DrawLayerTexture, LayerTexture, MenuEntry, MenuItem,
    MenuOptions, TapTarget, WindowModal,
};
use crate::common::paint::Painter;
use crate::common::provider_icon::ProviderIcon;
use crate::common::transition::{Intent, Transition, Visual};
use crate::common::widgets::{PTextFieldWidgetRefExt, RowMetrics, agent_awaiting_background_work};
use crate::common::{FileLinkIntent, PanelTarget, TabPlacement, UiContext, UiEffect};
use crate::features::composer::ComposerPanelWidgetRefExt;
use crate::features::composer::controller::can_recover_model;
use crate::features::settings::RequestUsageMode;
use makepad_widgets::scroll_bars::TouchScroll;
use makepad_widgets::*;
use serde_json::{Value, json};
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet, VecDeque};
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::time::Duration;

live_design! {
    use link::theme::*;
    use link::shaders::*;
    use link::widgets::*;
    use crate::theme::*;
    use crate::common::paint::*;
    use crate::common::widgets::*;
    use crate::common::overlay::DrawLayerScrim;
    use crate::common::overlay::DrawLayerTexture;
    use crate::features::timeline::canvas::*;
    use crate::features::timeline::chat_row::*;
    use crate::features::composer::ui::panel::ComposerPanel;
    use crate::common::file_drop::FileDropZone;

    pub ChatPanelBase = {{ChatPanel}} {}

    // The chat panel body. The root below adds the sheet template; a panel
    // shown inside a subagent sheet receives the same template at runtime
    // (`set_sheet_template`), so sheets stack as in Flutter.
    pub ChatPanelSheet = <ChatPanelBase> {
        width: Fill, height: Fill
        kit: <ChatKit> {}
        modal_kit: <ChatKit> {}
        track_composite: <DrawLayerTexture> {}
        track_scrim: <DrawLayerScrim> {}
        painter: <PsessPainter> {}
        provider_icon: {
            fn get_color(self) -> vec4 {
                return self.color;
            }
        }
        list: <PortalList> {
            width: Fill, height: Fill
            auto_tail: true
            // strategy-native.tsx: a short transcript rests on the composer.
            align_top_when_empty: false
            drag_scrolling: true
            route_item_events: true
            Row = <ChatRow> {}
        }
        composer: <ComposerPanel> {}
        file_drop: <FileDropZone> {}
        find_field: <PTextField> { width: Fill, height: Fit, focus_scope: "editable" }
        // The side thread draws the box; the field is only the text inside it.
        aside_field: <PTextField> { width: Fill, height: Fit, focus_scope: "editable", plain: true }
    }

    // Re-exported as `crate::features::timeline::ChatPanel` (timeline/mod.rs).
    pub ChatPanelRoot = <ChatPanelSheet> {
        sheet_template: <ChatPanelSheet> {}
    }
}

thread_local! {
    static NEXT_UID: Cell<u64> = const { Cell::new(1) };
    /// Conversation menu facts per open chat (Flutter `ConversationMenus`).
    static MENUS: RefCell<HashMap<(String, String), MenuFacts>> = RefCell::new(HashMap::new());
    /// path-open.ts generation: only the latest open finishes its folder probe.
    static OPEN_GENERATION: Cell<u64> = const { Cell::new(0) };
}

#[derive(Clone, Copy, Debug, Default)]
struct MenuFacts {
    expanded_tools: bool,
    archived: bool,
    outline_enabled: bool,
    /// Only a PSESS child agent has a parent to detach from.
    detachable: bool,
}

/// agent-panel.tsx conversation actions offered by the agent tab menu.
pub fn conversation_actions(host_id: &str, agent_id: &str) -> Vec<(String, String)> {
    let facts = MENUS
        .with(|m| {
            m.borrow()
                .get(&(host_id.to_owned(), agent_id.to_owned()))
                .copied()
        })
        .unwrap_or_default();
    let item = |value: &str, key: &str| (value.to_owned(), t(key));
    let mut out = Vec::new();
    // Native has no chat find or outline (chat-find/index.tsx, rail.tsx).
    if !MOBILE {
        out.push(item("find", "paneFind.title"));
        if facts.outline_enabled {
            out.push(item("outline", "settings.appearance.chatOutline.title"));
        }
    }
    out.push(item(
        "tools",
        if facts.expanded_tools {
            "agentPanel.menu.collapseTools"
        } else {
            "agentPanel.menu.expandTools"
        },
    ));
    out.push(item("sync", "agentPanel.menu.syncHistory"));
    out.push(item("rename", "workspace.tabs.menu.renameAgent"));
    out.push(item("fork", "agentPanel.menu.fork"));
    out.push(item(
        "refresh",
        if facts.archived {
            "agentPanel.archived.unarchive"
        } else {
            "workspace.tabs.menu.reloadAgent"
        },
    ));
    out.push(item("usage", "sidebar.footer.usage"));
    if facts.detachable {
        out.push(item("detach", "subagents.detachTooltip"));
    }
    out.push(item("archive", "agentList.archiveSheet.archive"));
    out.push(item("delete", "workspace.fileActions.delete"));
    out
}

/// What the shell mounts a chat tab with.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ChatTarget {
    pub host_id: String,
    /// The real agent (the parent for a provider subagent pane).
    pub agent_id: String,
    pub subagent_id: Option<String>,
    pub workspace_id: String,
    pub cwd: Option<String>,
    pub tab_key: String,
    /// pane-context host "sheet": shown without its composer.
    pub sheet: bool,
    pub title: Option<String>,
}

impl ChatTarget {
    fn key(&self) -> SessionKey {
        SessionKey {
            host_id: self.host_id.clone(),
            agent_id: self.agent_id.clone(),
            subagent_id: self.subagent_id.clone(),
        }
    }
    fn is_subagent(&self) -> bool {
        self.subagent_id.is_some()
    }
    fn cwd(&self) -> &str {
        self.cwd.as_deref().unwrap_or("")
    }
    /// The id this pane shows (the subagent for a provider-subagent pane).
    fn shown_id(&self) -> &str {
        self.subagent_id.as_deref().unwrap_or(&self.agent_id)
    }
}

/// Inputs to the stream model not already captured by the session snapshot.
#[derive(PartialEq)]
struct ModelSig {
    outgoing: u64,
    level: DetailLevel,
    request_usage: RequestUsageMode,
    open_turns: u64,
    track_clearance: f64,
    loading_older: bool,
}

/// While busy the composer has no reply suggestions. Streaming text alone
/// must not invalidate its input, IME or layout on every frame.
#[derive(PartialEq)]
struct ComposerSig {
    agent: Arc<Value>,
    busy: bool,
    authorized: bool,
    pending: bool,
    reply_version: Option<u64>,
}

/// Keep only the warm set in recency order. The stable-ID map also holds
/// interaction state for every cold row the reader has ever scrolled past.
#[derive(Default)]
struct RowPresentations {
    recent: VecDeque<Weak<RefCell<RowState>>>,
    visible: Vec<Rc<RefCell<RowState>>>,
    /// Portal widgets that can still reference the last measured transcript.
    mounted: Vec<usize>,
}

impl RowPresentations {
    fn release(&mut self, cx: &mut Cx, list: &WidgetRef) {
        let portal = list.as_portal_list();
        for index in self.mounted.drain(..) {
            if let Some((_, widget)) = portal.get_item(index)
                && let Some(mut row) = widget.as_chat_row().borrow_mut()
            {
                row.release_model(cx);
            }
        }
        for state in self.recent.drain(..).filter_map(|old| old.upgrade()) {
            state.borrow_mut().evict_presentation();
        }
    }

    fn present(&mut self, state: &Rc<RefCell<RowState>>) {
        let mut row = state.borrow_mut();
        if !row.presented {
            row.presented = true;
            self.visible.push(state.clone());
        }
    }

    fn finish_frame(&mut self) {
        // Measurement can visit a row more than once. Protect all of this
        // frame's owners before evicting anything, even above the usual cap.
        self.recent
            .retain(|old| old.upgrade().is_some_and(|state| !state.borrow().presented));
        let keep = 128usize.saturating_sub(self.visible.len());
        let evict = self.recent.len().saturating_sub(keep);
        for old in self.recent.drain(..evict) {
            if let Some(state) = old.upgrade() {
                state.borrow_mut().evict_presentation();
            }
        }
        for state in self.visible.drain(..) {
            state.borrow_mut().presented = false;
            self.recent.push_back(Rc::downgrade(&state));
        }
    }
}

#[derive(Default)]
struct OlderPaging {
    at_start: bool,
    request: Option<Cursor>,
    continue_short: bool,
}

impl OlderPaging {
    fn loading(&self) -> bool {
        self.request.is_some()
    }

    fn settled(&mut self, start: Option<&Cursor>) {
        if let Some(request) = self.request.take() {
            self.continue_short =
                start.is_some_and(|start| start.epoch == request.epoch && start.seq < request.seq);
        }
    }

    fn observe(&mut self, at_start: bool, underfilled: bool, available: bool) -> bool {
        if !at_start {
            self.at_start = false;
            self.continue_short = false;
            return false;
        }
        if !available || self.loading() {
            return false;
        }
        let wanted = !self.at_start || (self.continue_short && underfilled);
        self.at_start = true;
        self.continue_short = false;
        wanted
    }
}

fn remap_reading_anchor(
    previous: &[RowItem],
    next: &[RowItem],
    anchor: (usize, f64),
) -> Option<(usize, f64)> {
    let row = previous.get(anchor.0)?;
    let index = next.iter().position(|item| item.id == row.id).or_else(|| {
        // A prepended tool run can absorb the first overview group and change
        // its ID. The old projected sequence still belongs to that group.
        let seq = row.seq()?;
        next.iter().position(|item| match &item.kind {
            RowKind::Entry { row, .. } => {
                let contains = |entry: &Value| {
                    get(entry, "seqStart")
                        .as_i64()
                        .is_some_and(|start| start <= seq)
                        && get(entry, "seqEnd").as_i64().is_some_and(|end| seq <= end)
                };
                row.sources().iter().any(|entry| contains(entry))
            }
            _ => false,
        })
    })?;
    Some((index, anchor.1))
}

// OMP only emits a timeline entry for the outer eval/bash call. A reused
// call ID in another turn must never attract the pending approval.
fn approval_host(items: &[RowItem], request: &Value) -> Option<usize> {
    let metadata = &request["metadata"];
    if metadata["toolApproval"] != psess_protocol::providers::OMP_TOOL_APPROVAL {
        return None;
    }
    let turn = non_empty_str(&metadata["turnId"])?;
    let call = non_empty_str(&metadata["parentToolCallId"])
        .or_else(|| non_empty_str(&metadata["toolCallId"]))?;
    items.iter().rposition(|item| {
        let Some(row) = item.stream_row() else {
            return false;
        };
        row.sources().iter().any(|entry| {
            let tool = &entry["item"];
            entry["turnId"] == turn
                && tool["type"] == "tool_call"
                && tool["status"] == "running"
                && tool["callId"] == call
        })
    })
}

/// A bounded catch-up can replace the entire loaded window. A missing row's
/// pixel offset has no meaning in its replacement, especially for tall replies.
fn nearest_reading_row(items: &[RowItem], old_index: usize, seq: Option<i64>) -> usize {
    items
        .iter()
        .enumerate()
        .filter(|(_, item)| {
            matches!(
                item.kind,
                RowKind::Entry { .. } | RowKind::Permission { .. }
            )
        })
        .min_by_key(|(index, item)| match seq {
            Some(seq) => item.seq().map_or(u64::MAX, |start| start.abs_diff(seq)),
            None => index.abs_diff(old_index) as u64,
        })
        .map_or(0, |(index, _)| index)
}

/// The session facts one frame presents.
#[derive(Clone)]
struct Snap {
    version: u64,
    timeline: Rc<Vec<Rc<Value>>>,
    timeline_shape: Rc<TimelineShape>,
    /// The newest task list entry the session showed (it outlives its row).
    tasks: Option<Rc<Value>>,
    job_history: Rc<Vec<Value>>,
    agent: Arc<Value>,
    permissions: Rc<Vec<(String, Value)>>,
    subagents: Rc<Vec<Value>>,
    turns: Rc<HashMap<String, Value>>,
    epoch: Option<String>,
    start_cursor: Option<Cursor>,
    has_older: bool,
    has_newer: bool,
    loading: bool,
    error: Option<String>,
    notice: Option<String>,
    sync: SyncStatus,
    history_unavailable: bool,
    execution: ExecutionStatus,
    preparation_unavailable: bool,
    preparation_error: Option<String>,
    preparation_retrying: bool,
    child_refreshing: bool,
    child_refresh_error: Option<String>,
    running: bool,
    authorized: bool,
    archived: bool,
    create_handoff: bool,
    hydrated: bool,
    initial_sync_failed: bool,
    older_failures: u32,
}

impl Snap {
    fn latest_tasks(&self) -> &[Value] {
        self.tasks
            .as_deref()
            .map(|entry| list(&entry["item"]["items"]))
            .unwrap_or_default()
    }

    fn provider(&self) -> &str {
        if self.agent["providerFamily"] == "omp" {
            "omp"
        } else {
            str_of(&self.agent["provider"])
        }
    }

    fn composer_sig(&self, managed_children_running: bool) -> ComposerSig {
        let busy = self.running
            || managed_children_running
            || (self.authorized && bridge::provider_children_running(&self.subagents));
        let pending = !self.permissions.is_empty();
        ComposerSig {
            agent: self.agent.clone(),
            busy,
            authorized: self.authorized,
            pending,
            reply_version: (!busy && !pending).then_some(self.version),
        }
    }

    fn awaiting_work(&self, subagent: bool) -> bool {
        !subagent && agent_awaiting_background_work(&self.agent)
    }

    fn stream_tail(&self, subagent: bool) -> StreamTail<'_> {
        if self.has_newer {
            StreamTail::Unfinished(None)
        } else if self.running {
            let id = self.agent["activeTurn"]["turnId"]
                .as_str()
                .filter(|id| !subagent && !id.is_empty());
            StreamTail::Unfinished(id)
        } else {
            StreamTail::Complete
        }
    }

    /// The fold certifies the rest of the projection, even when this reader
    /// skipped publications. Lifecycle changes still require grouping and timing.
    fn live_text_update(&self, next: &Self, subagent: bool) -> Option<usize> {
        let slot = self.timeline_shape.text_slot?;
        if !Rc::ptr_eq(&self.timeline_shape, &next.timeline_shape)
            || !self.running
            || !next.running
            || self.has_newer
            || next.has_newer
            || self.epoch != next.epoch
            || self.has_older != next.has_older
            || !Rc::ptr_eq(&self.turns, &next.turns)
            || (!Rc::ptr_eq(&self.permissions, &next.permissions)
                && self.permissions != next.permissions)
            || self.provider() != next.provider()
            || (!Arc::ptr_eq(&self.agent, &next.agent)
                && self.agent["queuedMessages"] != next.agent["queuedMessages"])
            || self.awaiting_work(subagent) != next.awaiting_work(subagent)
        {
            return None;
        }
        let tail = self.stream_tail(subagent);
        let entry = &self.timeline[slot];
        (tail == next.stream_tail(subagent)
            && !matches!(tail, StreamTail::Unfinished(Some(id)) if entry["turnId"].is_string() && entry["turnId"] != id)
            && !usage_only(&next.timeline[slot]["item"]))
            .then_some(slot)
    }

    fn has_visible_history(&self) -> bool {
        self.timeline
            .iter()
            .any(|entry| is_visible_stream_entry(entry))
    }

    /// Toasts and sync chrome do not change the transcript's retained list.
    fn rows_changed(&self, next: &Self) -> bool {
        !Rc::ptr_eq(&self.timeline, &next.timeline)
            || self.agent != next.agent
            || self.permissions != next.permissions
            || self.turns != next.turns
            || self.tasks != next.tasks
            || !Rc::ptr_eq(&self.job_history, &next.job_history)
            || self.epoch != next.epoch
            || self.running != next.running
            || self.loading != next.loading
            || self.start_cursor != next.start_cursor
            || self.has_older != next.has_older
            || self.has_newer != next.has_newer
            || self.older_failures != next.older_failures
            || self.subagents != next.subagents
    }

    fn of(s: &ChatSession, create_handoff: bool) -> Self {
        Self {
            version: s.version,
            timeline: s.timeline.clone(),
            timeline_shape: s.timeline_shape.clone(),
            tasks: s.tasks.clone(),
            job_history: s.job_history.clone(),
            agent: s.agent.clone(),
            permissions: s.permissions.clone(),
            subagents: s.subagents.clone(),
            turns: s.turns.clone(),
            epoch: s.epoch.clone(),
            start_cursor: s.start_cursor.clone(),
            has_older: s.has_older,
            has_newer: s.has_newer || s.child_status_pending(),
            loading: s.loading,
            error: s.error.clone(),
            notice: s.notice.clone(),
            sync: s.sync_status(),
            history_unavailable: s.history_unavailable(),
            execution: s.execution(),
            preparation_unavailable: s.preparation_unavailable(),
            preparation_error: s.preparation_error(),
            preparation_retrying: s.preparation_retrying(),
            child_refreshing: s.child_refreshing(),
            child_refresh_error: s.child_refresh_error(),
            running: s.running(create_handoff),
            authorized: s.execution_authorized(create_handoff),
            archived: s.archived(),
            create_handoff,
            hydrated: s.hydrated,
            initial_sync_failed: s.initial_sync_failed,
            older_failures: s.older_failures,
        }
    }
}

/// Facts from the shell's state (`state.hosts[]`, preferences).
#[derive(Default, PartialEq)]
struct HostFacts {
    revision: Option<u64>,
    connected: bool,
    connecting: bool,
    label: String,
    host_error: Option<String>,
    maintenance: Option<String>,
    labels: Rc<HashMap<String, String>>,
    managed_children_running: bool,
    /// Only this conversation's managed children, shared with the directory.
    managed_children: Vec<(String, Arc<Value>)>,
    /// This conversation's own directory row.
    agent_row: Option<Arc<Value>>,
    /// Titles of this host's agents by id (PSESS tool targets).
    agent_titles: Rc<HashMap<String, String>>,
    preferences: Value,
    server_info: Value,
}

/// Managed children and pending removals invalidate at their mutation sites.
/// Provider descriptors and hidden children can change in another window.
struct SubagentCache {
    descriptors: Weak<Vec<Value>>,
    hidden_revision: u64,
    nesting: bool,
    provider: String,
    omp: bool,
    rows: Rc<Vec<SubagentRow>>,
}

/// Overlay answers the panel waits for.
enum Ask {
    Context(ContextMenu),
    Rename,
    Confirm(&'static str),
    ArchiveSubagent(SubagentRow),
    RerunJob {
        target: ChatTarget,
        job: String,
        command: String,
        persistence: Value,
    },
    DeleteFinished,
    DetachSubagent(SubagentRow),
    Rewind {
        row: String,
        entry: Rc<Value>,
    },
    ForkAt {
        row: String,
        target: PanelTarget,
        boundary: Value,
    },
    Outline,
}

enum Modal {
    Track(TrackPanel),
    Sheet {
        row: String,
        kind: String,
    },
    Usage,
    Lightbox {
        source: LightboxSource,
        epoch: Option<String>,
        file_route: Option<HostRoute>,
        export_available: bool,
        export: LightboxExport,
        view: Box<lightbox::View>,
    },
    Subagent {
        label: String,
        provider: String,
        tab: PanelTarget,
    },
}

/// The active identity stays separate from its retained outgoing pixels.
#[derive(Default)]
struct TrackMotion {
    panel: Option<TrackPanel>,
    anchor: Option<TrackPanel>,
    compact: bool,
    open: bool,
    presence: Transition,
    peer: Transition,
    pair: Option<(TrackPanel, TrackPanel)>,
}

impl TrackMotion {
    fn intent(&self) -> Intent {
        match (self.compact, self.open) {
            (true, true) => Intent::OpenSheet,
            (true, false) => Intent::CloseSheet,
            (false, true) => Intent::OpenPopover,
            (false, false) => Intent::ClosePopover,
        }
    }

    fn show(&mut self, cx: &mut Cx, panel: TrackPanel, compact: bool) {
        let previous = self.panel.replace(panel);
        if previous.is_none() {
            self.anchor = Some(panel);
        }
        self.compact = compact;
        self.open = true;
        self.presence
            .retarget(cx, 1.0, self.intent().resolve().spec);
        if !compact && let Some(old) = previous {
            if old != panel && self.pair.is_none_or(|(a, b)| panel != a && panel != b) {
                // On a third click during a crossfade keep the more visible card.
                let outgoing = self
                    .pair
                    .map_or(old, |(a, b)| if self.peer.value() < 0.5 { a } else { b });
                self.pair = Some((outgoing, panel));
                self.peer.snap(0.0);
            }
            if let Some((from, _)) = self.pair {
                let target = if panel == from { 0.0 } else { 1.0 };
                self.peer
                    .retarget(cx, target, Intent::SwitchPeer.resolve().spec);
            }
        }
    }

    fn close(&mut self, cx: &mut Cx) {
        self.open = false;
        self.peer.snap(self.peer.value());
        self.presence
            .retarget(cx, 0.0, self.intent().resolve().spec);
        if !self.presence.is_moving() {
            *self = Self::default();
        }
    }

    fn advance(&mut self, cx: &mut Cx, event: &Event) -> bool {
        let presence = self.presence.advance(cx, event);
        let peer = self.peer.advance(cx, event);
        presence || peer
    }

    fn needs_capture(&self) -> bool {
        !self.compact && (self.presence.is_moving() || self.peer.is_moving())
    }

    fn visual(&self, panel: TrackPanel, size: DVec2) -> Visual {
        let mut visual = self
            .intent()
            .resolve()
            .sample(self.presence.value(), size)
            .incoming;
        if let Some((from, _)) = self.pair {
            let peer = Intent::SwitchPeer.resolve().sample(self.peer.value(), size);
            let peer = if panel == from {
                peer.outgoing
            } else {
                peer.incoming
            };
            visual.offset += peer.offset;
            visual.opacity *= peer.opacity;
            visual.scale *= peer.scale;
        }
        visual
    }
}

struct TrackLayer {
    list: DrawList2d,
    capture: Option<LayerTexture>,
    layout: Option<tracks::PanelLayout>,
    quad: Area,
}

impl TrackLayer {
    fn new(cx: &mut Cx) -> Self {
        Self {
            list: DrawList2d::new(cx),
            capture: None,
            layout: None,
            quad: Area::Empty,
        }
    }

    fn paint_size(size: DVec2, compact: bool) -> DVec2 {
        size + dvec2(0.0, if compact { 0.0 } else { 4.0 })
    }

    fn visual_rect(layout: &tracks::PanelLayout, visual: Visual, compact: bool) -> Rect {
        let pivot = if compact || !layout.above { 0.0 } else { 1.0 };
        overlay::layer_rect(layout.card, visual, dvec2(0.5, pivot))
    }

    fn release_capture(&mut self, cx: &mut Cx) {
        overlay::release_layer_quad(cx, std::mem::take(&mut self.quad));
        if let Some(capture) = self.capture.take() {
            capture.detach(cx);
        }
    }
}

const TRACK_SCRIM_ALPHA: f64 = 115.0 / 255.0;

enum LightboxSource {
    Assistant {
        url: images::ImageUri,
        row: String,
        // The sheet keeps its RowState while the lightbox owns the modal surface.
        sheet_kind: Option<String>,
    },
    User {
        entry: Rc<Value>,
        index: usize,
        // The entry is immutable. Avoid hashing its inline payload on every pinch frame.
        texture: Option<Texture>,
    },
}

impl LightboxSource {
    fn user_image(entry: &Value, index: usize) -> Option<&Value> {
        list(get(get(entry, "item"), "images")).get(index)
    }

    fn original(&self, cwd: Option<&str>) -> Option<Original<'_>> {
        match self {
            Self::Assistant { url, .. } if url.read_id().is_some() => Some(Original::File {
                cwd: images::file_cwd(url, cwd)?,
                path: url.to_string(),
            }),
            Self::Assistant { url, .. } => Original::assistant(url, cwd),
            Self::User { entry, index, .. } => Original::user(Self::user_image(entry, *index)?),
        }
    }
}

/// What a session reveal (older pages until a seq is loaded) was for.
enum RevealFor {
    Find(u64),
    Prompt(i64),
}

struct PendingReveal {
    purpose: RevealFor,
    result: Rc<Cell<Option<bool>>>,
}

struct PendingFork {
    config: Value,
    row: Option<String>,
}

/// One "Delete finished subagents" run: provider children in one daemon
/// request, managed children one `delete_agent_request` at a time.
#[derive(Default)]
struct DeleteRun {
    /// Managed children still to delete, last first.
    queue: Vec<SubagentRow>,
    /// A managed child's deletion is awaiting its answer.
    in_flight: bool,
    /// The provider batch is awaiting the daemon's answer.
    provider_pending: bool,
    completed: usize,
    failed: usize,
    total: usize,
}

/// One independently retained piece of chrome, including its current hit geometry.
/// Parent composition and sibling paints must not invalidate these lists.
struct ChromeLayer {
    list: DrawList2d,
    canvas: Canvas,
    area: Area,
    visited: bool,
    /// How far the surface reaches into the stream from the edge it rests on, as last
    /// painted: a layer that needs no repaint keeps showing that paint.
    reach: f64,
}

impl ChromeLayer {
    fn new(cx: &mut Cx) -> Self {
        Self {
            list: DrawList2d::new(cx),
            canvas: Canvas::default(),
            area: Area::Empty,
            visited: false,
            reach: 0.0,
        }
    }

    fn paint<T>(
        &mut self,
        cx: &mut Cx2d,
        kit: &mut ChatKit,
        state: &mut RowState,
        look: Look,
        rect: Rect,
        paint: impl FnOnce(&mut Cx2d, &mut Draw) -> T,
    ) -> Option<T> {
        self.visited = true;
        if self.list.begin(cx, Walk::abs_rect(rect)).is_err() {
            return None;
        }
        kit.begin_layer(cx);
        cx.add_aligned_rect_area(&mut self.area, rect);
        self.canvas.begin(rect.pos);
        let mut d = Draw {
            kit,
            canvas: &mut self.canvas,
            look,
            state,
            owner: None,
            now: now_seconds(),
            area: self.area,
            animating: false,
            indicators: None,
        };
        let result = paint(cx, &mut d);
        self.list.end(cx);
        Some(result)
    }

    fn finish_frame(&mut self, cx: &mut Cx2d) {
        if !std::mem::take(&mut self.visited) {
            self.list.release(cx);
            self.canvas.hits.clear();
            self.reach = 0.0;
        }
    }
}

const NON_READY: usize = 0;
const NON_READY_INDICATOR: usize = 1;
const SUBTITLE: usize = 2;
const EMPTY: usize = 3;
const RAIL: usize = 4;
const TRACKS: usize = 5;
const JUMP: usize = 6;
const FIND: usize = 7;
const CALLOUTS: usize = 8;
const HISTORY: usize = 9;
const TOAST: usize = 10;
const ARCHIVING: usize = 11;
const CHROME_LAYERS: usize = 12;

#[derive(Live, Widget)]
pub struct ChatPanel {
    /// Texture placeholders are owned by the region that actually drew them;
    /// composer placeholders are handled by ComposerPanel itself.
    #[rust]
    timeline_texture_wait: Option<u64>,
    #[rust]
    modal_texture_wait: Option<u64>,
    #[redraw]
    #[rust]
    area: Area,
    #[walk]
    walk: Walk,
    #[layout]
    layout: Layout,
    #[live]
    kit: ChatKit,
    #[live]
    modal_kit: ChatKit,
    #[live]
    painter: Painter,
    #[live]
    provider_icon: DrawIcon,
    #[live]
    list: WidgetRef,
    #[live]
    composer: WidgetRef,
    #[live]
    find_field: WidgetRef,
    #[live]
    aside_field: WidgetRef,
    /// agent-panel.tsx ChatSurface: the whole pane takes dropped files for its composer.
    #[live]
    file_drop: FileDropZone,
    #[live]
    sheet_template: Option<LivePtr>,

    #[rust(DrawList2d::new(cx))]
    timeline_list: DrawList2d,
    #[rust(DrawList2d::new(cx))]
    composer_list: DrawList2d,
    #[rust]
    chrome_layers: Vec<ChromeLayer>,
    #[rust]
    painted_look: Option<Look>,
    #[rust]
    non_ready_indicator: Option<DVec2>,
    #[rust(DrawList2d::new(cx))]
    modal_content_list: DrawList2d,
    #[rust(DrawList2d::new(cx))]
    cover_list: DrawList2d,
    #[rust]
    cover_area: Area,
    #[rust(DrawList2d::new(cx))]
    find_list: DrawList2d,
    /// Side questions: the thread beside (or, on a narrow pane, over) the conversation.
    #[rust]
    aside: Aside,
    #[rust(DrawList2d::new(cx))]
    aside_list: DrawList2d,
    #[rust(DrawList2d::new(cx))]
    aside_overlay: DrawList2d,
    #[rust(crate::common::widgets::touch_scroll())]
    aside_touch_scroll: TouchScroll,
    /// The whole pane, including a docked side thread.
    #[rust]
    pane_rect: Rect,
    #[rust(DrawList2d::new(cx))]
    modal_list: DrawList2d,
    #[rust]
    overlay_canvas: Canvas,
    #[rust]
    modal_canvas: Canvas,
    #[rust]
    modal_area: Area,
    #[rust]
    chrome_state: RowState,
    #[rust]
    modal_state: RowState,
    #[rust]
    uid: u64,
    #[rust]
    target: Option<ChatTarget>,
    #[rust]
    visible: bool,
    #[rust]
    focused: bool,
    #[rust]
    ensured: bool,
    #[rust]
    snap: Option<Rc<Snap>>,
    #[rust]
    snapshot_stale: bool,
    #[rust]
    host: HostFacts,
    #[rust]
    pending_actions: Vec<String>,

    // Stream model.
    #[rust]
    items: Vec<RowItem>,
    #[rust]
    model_sig: Option<(ModelSig, Rc<Snap>)>,
    /// Finished turns the reader unfolded, by `turn_key`; `open_turns_revision`
    /// counts changes so the stream model rebuilds.
    #[rust]
    open_turns: HashSet<String>,
    #[rust]
    open_turns_revision: u64,
    #[rust]
    has_stream_rows: bool,
    /// Index in `items`, after grouping, hidden receipts and inline approvals.
    #[rust]
    live_item: Option<usize>,
    #[rust]
    footer_at_end: bool,
    #[rust]
    row_states: HashMap<String, Rc<RefCell<RowState>>>,
    #[rust]
    presentations: RowPresentations,
    #[rust]
    ctx: Option<Rc<RowContext>>,
    #[rust]
    tool_details: Rc<RefCell<ToolDetails>>,
    #[rust(true)]
    sticky: bool,
    #[rust(true)]
    at_bottom: bool,
    #[rust]
    older: OlderPaging,
    #[rust]
    expanded_tools: bool,
    #[rust]
    stream_rect: Rect,
    #[rust]
    content_rect: Rect,
    #[rust]
    detail_motion: SheetMotion,
    #[rust]
    detail_area: Area,
    /// A row jump (seqStart, offset below the row top, find match) whose row
    /// is not in the stream model yet: applied after the next model rebuild.
    #[rust]
    pending_jump: Option<(i64, f64, bool)>,

    // Chat find.
    #[rust]
    find: FindController,
    #[rust]
    find_open: bool,
    #[rust]
    find_focus_seen: u64,
    #[rust]
    find_field_rect: Option<Rect>,
    #[rust]
    find_card_h: f64,
    #[rust]
    find_timer: Option<(Timer, u64, bool)>,
    #[rust]
    find_request: Option<psess_gui_core::RequestId>,
    #[rust]
    find_scroll: Option<(String, u32)>,
    /// A row whose top edge is brought on screen after the next layout if it
    /// lies above the stream (a question card that switched questions).
    #[rust]
    reveal_top: Option<String>,
    /// `reveal_attention` was requested: applied on the next draw with a stream.
    #[rust]
    reveal_attention: bool,
    /// Computed with the row model so a streaming frame never has to scan
    /// the transcript to decide whether to show the approval jump.
    #[rust]
    first_permission: Option<usize>,
    #[rust]
    attention_row: Option<String>,
    #[rust]
    last_shift: bool,
    /// The reader scrolled the stream (wheel or touch drag) since it last
    /// stuck: only then do list scroll actions detach or re-stick it
    /// (bottom-anchor-controller.ts: scrolls the reader is not driving never
    /// detach; PortalList also reports scroll-bar syncs as scrolls).
    #[rust]
    reader_scrolled: bool,

    // Outline.
    #[rust]
    rail: Rail,
    #[rust]
    prompts_epoch: Option<String>,
    #[rust]
    prompts_timeline: Weak<TimelineShape>,
    #[rust]
    prompts_latest: i64,
    #[rust]
    prompts_request: u64,
    #[rust]
    active_prompt: Option<i64>,

    // Tracks.
    #[rust]
    track_anchors: [Area; 3],
    #[rust]
    track_motion: TrackMotion,
    #[rust]
    track_layers: [Option<TrackLayer>; 3],
    #[rust(DrawList2d::new(cx))]
    track_overlay: DrawList2d,
    #[live]
    track_composite: DrawLayerTexture,
    #[live]
    track_scrim: DrawLayerScrim,
    #[rust]
    track_scrim_area: Area,
    #[rust]
    track_backdrop: Area,
    #[rust]
    track_hit_rect: Option<(Rect, f64)>,
    #[rust]
    track_painted_panel: Option<TrackPanel>,
    #[rust]
    track_dirty: Cell<bool>,
    #[rust]
    track_bounds: Rect,
    #[rust]
    track_anchor_rect: Option<Rect>,
    #[rust]
    track_inset: f64,
    #[rust]
    track_dpi: f64,
    #[rust]
    track_popover: Option<AnchoredPopover>,
    #[rust]
    track_popover_area: Area,
    #[rust]
    delete_status: DeleteFinished,
    #[rust]
    delete_run: DeleteRun,
    /// Managed children archived or deleted from the track, hidden until the
    /// host's agent list drops them (`serverId:agentId`).
    #[rust]
    pending_removal: HashSet<String>,
    #[rust]
    subagent_cache: Option<SubagentCache>,
    #[rust]
    requested_task_stops: HashSet<String>,
    #[rust]
    selected_job: Option<String>,
    #[rust]
    show_all_jobs: bool,
    #[rust]
    subagent_limit: usize,
    #[rust]
    pending_background: bool,
    #[rust]
    providers: Vec<Value>,
    #[rust]
    providers_requested: bool,
    #[rust]
    providers_request: Option<String>,

    // Panel state.
    #[rust]
    archiving: bool,
    #[rust]
    unarchiving: bool,
    #[rust]
    unarchive_error: Option<String>,
    #[rust]
    error: Option<(u64, String)>,
    #[rust]
    error_seq: u64,
    #[rust]
    dismissed_toasts: HashSet<String>,
    #[rust]
    toast_shown: Option<(String, f64)>,
    #[rust]
    toast_timer: Timer,
    #[rust]
    asks: HashMap<u64, Ask>,
    #[rust]
    modal: Option<Modal>,
    #[rust]
    sheet_panel: Option<WidgetRef>,
    #[rust]
    sheet_content: Rect,
    #[rust]
    reveals: Vec<PendingReveal>,
    #[rust]
    replies: Rc<RefCell<Vec<Completion>>>,
    #[rust]
    pending_fork: Option<PendingFork>,
    #[rust]
    attention: Option<AttentionClear>,
    #[rust]
    attention_focused: bool,
    #[rust]
    composer_target_dirty: bool,
    #[rust]
    composer_sig: Option<ComposerSig>,
    /// A scroll bar thumb drag on the modal (true) or chrome canvas.
    #[rust]
    bar_drag: Option<(super::scrollbar::BarDrag, bool)>,
    #[rust(crate::common::widgets::touch_scroll())]
    modal_touch_scroll: TouchScroll,
    #[rust(crate::common::widgets::touch_scroll())]
    modal_horizontal_scroll: TouchScroll,
    #[rust]
    pressed: TapTarget<HitTarget>,
    #[rust]
    modal_pressed: TapTarget<HitTarget>,
    /// The owning subagent sheet, assigned by its dispatcher before child input.
    #[rust]
    input_parent: Option<u64>,
    /// The core handle retained when the view attaches (draws without a UiContext).
    #[rust]
    core: Option<psess_gui_core::CoreHandle>,
    #[rust]
    window_modal: Option<WindowModal>,
    #[rust]
    modal_rect: Rect,
}

impl LiveHook for ChatPanel {
    fn after_new_from_doc(&mut self, _cx: &mut Cx) {
        self.uid = NEXT_UID.with(|n| {
            let id = n.get();
            n.set(id + 1);
            id
        });
        self.sticky = true;
        self.at_bottom = true;
    }
}

fn optional(value: &Value) -> Option<String> {
    value.as_str().map(str::to_owned)
}

/// The shell's `state.hosts[]` record of `host_id` (by serverId).
fn host_row<'a>(state: &'a Value, host_id: &str) -> Option<&'a Value> {
    list(get(state, "hosts"))
        .iter()
        .find(|h| get(h, "serverId") == host_id)
}

/// The agent of a directory row, which is the agent itself or wraps it.
fn agent_of(row: &Value) -> &Value {
    let agent = get(row, "agent");
    if agent.is_object() { agent } else { row }
}

fn error_text(value: &Value) -> Option<String> {
    match value {
        Value::String(s) if !s.is_empty() => Some(s.clone()),
        Value::Object(_) => non_empty_str(get(value, "message")).map(str::to_owned),
        _ => None,
    }
}

impl ChatPanel {
    #[cfg(all(test, target_os = "linux"))]
    pub(crate) fn transcript_draw_list_id(&self) -> DrawListId {
        self.timeline_list.id()
    }

    fn redraw_timeline(&self, cx: &mut Cx) {
        self.timeline_list.redraw(cx);
    }

    fn redraw_chrome(&self, cx: &mut Cx) {
        for layer in &self.chrome_layers {
            layer.list.redraw(cx);
        }
        self.area.redraw(cx);
    }

    fn redraw_chrome_part(&self, cx: &mut Cx, part: usize) {
        if let Some(layer) = self.chrome_layers.get(part) {
            layer.list.redraw(cx);
        } else {
            self.area.redraw(cx);
        }
    }

    fn redraw_modal(&self, cx: &mut Cx) {
        self.track_dirty.set(true);
        self.modal_content_list.redraw(cx);
        self.area.redraw(cx);
    }

    /// A changed session/target can change dock and stream geometry as well as rows.
    fn redraw_session(&self, cx: &mut Cx) {
        self.redraw_timeline(cx);
        self.composer_list.redraw(cx);
        self.aside_list.redraw(cx);
        self.redraw_chrome(cx);
        self.redraw_modal(cx);
    }

    fn finish_chrome(&mut self, cx: &mut Cx2d) {
        self.overlay_canvas.begin(self.content_rect.pos);
        for layer in &mut self.chrome_layers {
            layer.finish_frame(cx);
            let offset = layer.canvas.origin - self.content_rect.pos;
            self.overlay_canvas.hits.extend(
                layer
                    .canvas
                    .hits
                    .iter()
                    .map(|(rect, hit)| (rect.translate(offset), hit.clone())),
            );
        }
    }

    // ── target and activity ─────────────────────────────────────────────

    pub fn set_target(&mut self, cx: &mut Cx, target: ChatTarget) {
        if self.target.as_ref() == Some(&target) {
            return;
        }
        let key = target.key();
        let changed_session = self.target.as_ref().is_none_or(|old| old.key() != key);
        if changed_session {
            self.clear_tool_details();
        }
        let changed_location = self.target.as_ref().is_some_and(|old| {
            old.workspace_id != target.workspace_id
                || old.cwd != target.cwd
                || old.tab_key != target.tab_key
        });
        if changed_session || changed_location {
            self.asks.retain(|_, ask| !matches!(ask, Ask::Context(_)));
        }
        if changed_session && self.ensured && with_store(|store| store.view_matches(self.uid, &key))
        {
            // The core resolved the address to the host's permanent identity.
            // The store already moved our subscription; keep its scroll anchor.
            self.host = HostFacts::default();
            self.subagent_cache = None;
            self.snap = None;
            self.model_sig = None;
            self.snapshot_stale = true;
            self.dismiss_modal(cx);
        } else if changed_session {
            with_store(|store| store.release_view(cx, self.uid));
            self.reset_session_state(cx);
            // A new conversation opens at its latest edge.
            self.list.as_portal_list().set_tail_range(true);
        } else if changed_location && matches!(self.modal, Some(Modal::Lightbox { .. })) {
            self.dismiss_modal(cx);
        }
        self.target = Some(target);
        self.composer_target_dirty = true;
        self.ensured = false;
        self.redraw_session(cx);
    }

    fn reset_session_state(&mut self, cx: &mut Cx) {
        self.pressed.cancel();
        self.dismiss_modal(cx);
        self.close_aside_now(cx);
        self.aside = Aside::default();
        self.aside_touch_scroll.reset();
        self.aside_field.set_text(cx, "");
        self.snap = None;
        self.snapshot_stale = true;
        self.host = HostFacts::default();
        self.providers_request = None;
        self.providers_requested = false;
        self.providers.clear();
        self.presentations.release(cx, &self.list);
        self.items = Vec::new();
        self.has_stream_rows = false;
        self.live_item = None;
        self.footer_at_end = false;
        self.ctx = None;
        self.model_sig = None;
        self.open_turns = HashSet::new();
        self.row_states = HashMap::new();
        self.presentations = RowPresentations::default();
        self.modal_canvas = Canvas::default();
        self.asks.clear();
        self.pending_actions.clear();
        self.sticky = true;
        self.at_bottom = true;
        self.reader_scrolled = false;
        self.pending_jump = None;
        self.reveal_top = None;
        self.reveal_attention = false;
        self.first_permission = None;
        self.attention_row = None;
        self.older = OlderPaging::default();
        self.cancel_find_work(cx);
        self.find = FindController::default();
        self.find_open = false;
        self.find_focus_seen = 0;
        self.find_field_rect = None;
        self.find_scroll = None;
        self.find_field.set_text(cx, "");
        self.rail = Rail::default();
        self.prompts_epoch = None;
        self.prompts_timeline = Weak::new();
        self.prompts_latest = -1;
        self.prompts_request += 1;
        self.active_prompt = None;
        self.delete_status = DeleteFinished::Idle;
        self.delete_run = DeleteRun::default();
        self.pending_removal.clear();
        self.subagent_cache = None;
        self.requested_task_stops.clear();
        self.selected_job = None;
        self.show_all_jobs = false;
        self.pending_background = false;
        self.archiving = false;
        self.unarchiving = false;
        self.unarchive_error = None;
        self.error = None;
        self.dismissed_toasts.clear();
        self.toast_shown = None;
        if !self.toast_timer.is_empty() {
            cx.stop_timer(std::mem::replace(&mut self.toast_timer, Timer::empty()));
        }
        self.attention = None;
        self.composer_sig = None;
        self.reveals.clear();
        self.pending_fork = None;
        self.replies = Rc::default();
    }

    pub fn set_visible(&mut self, cx: &mut Cx, visible: bool) {
        if self.visible != visible {
            self.visible = visible;
            with_store(|store| store.set_view_visible(cx, self.uid, visible));
            self.composer
                .as_composer_panel()
                .set_visible(cx, visible && self.composer_shown());
            if visible {
                self.snapshot_stale = true;
                self.release_reveal_backlog();
            } else {
                self.pressed.cancel();
                self.asks.retain(|_, ask| !matches!(ask, Ask::Context(_)));
                self.rail.hide(cx);
                self.dismiss_modal(cx);
                self.clear_tool_details();
                // A sheet is transient; the docked thread returns with the pane.
                if self.aside.sheet {
                    self.close_aside_now(cx);
                } else {
                    self.aside_field.as_ptext_field().release_focus(cx);
                }
                self.presentations.release(cx, &self.list);
            }
            self.redraw_session(cx);
        }
    }

    /// Whether this view needs history older than the newest rows: the reader
    /// left the newest edge, or a search, jump, sheet or lightbox refers to a row.
    /// The session cuts its retained history back only while no view does.
    fn sync_history_hold(&self) {
        let holds = !self.sticky
            || self.find_open
            || self.modal.is_some()
            || self.pending_jump.is_some()
            || !self.reveals.is_empty();
        with_store(|store| store.set_view_holds_history(self.uid, holds));
    }

    /// Text that arrived while this conversation was off screen (hidden tab or
    /// pane, app in the background) is shown whole when it returns.
    fn release_reveal_backlog(&self) {
        for state in self.presentations.recent.iter().filter_map(Weak::upgrade) {
            state.borrow_mut().release_reveal_backlog();
        }
    }

    pub fn set_focused(&mut self, cx: &mut Cx, focused: bool) {
        if self.focused != focused {
            self.focused = focused;
            self.composer_list.redraw(cx);
        }
    }

    fn input_is_modal(&self) -> bool {
        self.modal_blocks() || self.aside.modal()
    }

    /// One of this panel's own modals holds the input, the side thread's sheet aside.
    fn modal_blocks(&self) -> bool {
        match self.modal {
            Some(Modal::Sheet { .. }) => self.detail_motion.open,
            Some(_) => self.track_popover.is_none(),
            None => false,
        }
    }

    fn reconcile_track_popover(&mut self, cx: &mut Cx) {
        if self.track_popover.as_ref().is_some_and(|p| !p.is_open()) {
            self.close_track(cx);
        }
    }

    fn sync_window_modal(&mut self, cx: &mut Cx, ui: &UiContext) {
        let composer_modal = self.composer.as_composer_panel().captures_input();
        if !matches!(self.modal, Some(Modal::Track(_))) {
            self.end_track_input(cx);
        } else if composer_modal && self.track_popover.is_some() {
            self.close_track(cx);
        }
        let was_open = self.window_modal.is_some();
        let open = self.visible && (self.input_is_modal() || composer_modal);
        let owner = self.widget_uid().0;
        WindowModal::sync(&mut self.window_modal, ui, owner, open);
        if was_open != self.window_modal.is_some() {
            self.pressed.cancel();
            self.cancel_modal_input();
        }
    }

    fn modal_branch_accepts_input(&self, window: &str) -> bool {
        overlay::window_modal_accepts_owner(window, self.widget_uid().0)
            || self
                .input_parent
                .is_some_and(|parent| overlay::window_modal_accepts_owner(window, parent))
            || self.sheet_panel.as_ref().is_some_and(|panel| {
                panel
                    .as_chat_panel()
                    .borrow()
                    .is_some_and(|child| child.modal_branch_accepts_input(window))
            })
    }

    fn modal_tap_target(&self, abs: DVec2, surface: bool) -> Option<HitTarget> {
        self.chrome_hit(abs, surface).or_else(|| {
            if surface && matches!(self.modal, Some(Modal::Track(_))) {
                return (self.track_motion.compact && self.track_bounds.contains(abs))
                    .then(|| HitTarget::Chrome("track-close".into()));
            }
            (surface
                && matches!(
                    self.modal,
                    Some(Modal::Lightbox { .. } | Modal::Sheet { .. })
                )
                && self.modal_rect.contains(abs))
            .then(|| HitTarget::Chrome("scrim".into()))
        })
    }

    fn end_track_input(&mut self, cx: &mut Cx) {
        if !self.track_motion.open {
            return;
        }
        self.track_motion.close(cx);
        self.track_popover = None;
        self.track_hit_rect = None;
        if self.track_motion.panel.is_none() {
            self.reset_tracks(cx);
        }
        self.cancel_modal_input();
        self.area.redraw(cx);
        self.redraw_chrome_part(cx, TRACKS);
    }

    fn close_track(&mut self, cx: &mut Cx) {
        self.end_track_input(cx);
        self.modal = None;
        self.window_modal = None;
    }

    fn reset_tracks(&mut self, cx: &mut Cx) {
        self.track_motion = TrackMotion::default();
        self.track_popover = None;
        self.track_hit_rect = None;
        self.track_painted_panel = None;
        self.track_popover_area = Area::Empty;
        self.track_backdrop = Area::Empty;
        self.track_scrim_area = Area::Empty;
        for mut layer in self.track_layers.iter_mut().filter_map(Option::take) {
            layer.release_capture(cx);
        }
    }

    fn cancel_modal_input(&mut self) {
        self.modal_pressed.cancel();
        self.modal_touch_scroll.reset();
        self.modal_horizontal_scroll.reset();
        if let Some(Modal::Lightbox { view, .. }) = &mut self.modal {
            view.cancel_input();
        }
        if self.bar_drag.as_ref().is_some_and(|(_, modal)| *modal) {
            self.bar_drag = None;
            self.modal_state.dragging_bar = None;
        }
    }

    // A sheet and its lightbox share the window owner, but never hit geometry
    // or gestures, including in the gap before the replacement's first draw.
    fn clear_modal_surface(&mut self) {
        self.cancel_modal_input();
        self.modal_state.hover_hit = None;
        self.modal_state.hovered = false;
        self.modal_canvas.begin(DVec2::default());
        self.modal_rect = Rect::default();
        self.modal_texture_wait = None;
    }

    fn dismiss_modal(&mut self, cx: &mut Cx) {
        self.reset_tracks(cx);
        self.detail_motion = SheetMotion::default();
        self.clear_modal_surface();
        if let Some(panel) = self.sheet_panel.take() {
            panel.as_chat_panel().release(cx);
        }
        self.modal = None;
        self.window_modal = None;
        self.modal_state = RowState::default();
        self.redraw_modal(cx);
        self.redraw_chrome_part(cx, TRACKS);
    }

    /// The tab menu picked a conversation action; runs with the next event.
    pub fn run_conversation_action(&mut self, cx: &mut Cx, action: &str) {
        self.pending_actions.push(action.to_owned());
        SignalToUI::set_ui_signal();
        self.area.redraw(cx);
    }

    /// A notification opened this session: on the next draw the first pending permission or
    /// question card is brought on screen (else the newest edge), whatever the reader's
    /// earlier scroll position.
    pub fn reveal_attention(&mut self, cx: &mut Cx) {
        self.reveal_attention = true;
        self.pending_jump = None;
        self.reveal_top = None;
        self.redraw_timeline(cx);
    }

    fn with_session<R>(
        &self,
        cx: &mut Cx,
        ui: &mut UiContext,
        f: impl FnOnce(&mut ChatSession, &mut Io) -> R,
    ) -> Option<R> {
        let key = self.target.as_ref()?.key();
        let mut effects = std::mem::take(&mut ui.effects);
        let result = with_store(|store| {
            store.with_session(cx, &mut effects, &key, |session, io| {
                io.replies = Rc::downgrade(&self.replies);
                f(session, io)
            })
        });
        effects.append(&mut ui.effects);
        ui.effects = effects;
        result
    }

    fn show_failure(&mut self, cx: &mut Cx, message: impl Into<String>) {
        self.error_seq += 1;
        self.error = Some((self.error_seq, message.into()));
        self.redraw_chrome_part(cx, TOAST);
    }

    fn feature(&self, name: &str) -> bool {
        feature(&self.host.server_info, name)
    }

    fn row_state(&mut self, id: &str) -> Rc<RefCell<RowState>> {
        if let Some(state) = self.row_states.get(id) {
            return state.clone();
        }
        self.row_states.entry(id.to_owned()).or_default().clone()
    }

    // ── snapshots ───────────────────────────────────────────────────────

    /// A root can first be mounted by the draw that selects it. Its initial
    /// snapshot must not wait for the next event to attach the replica.
    fn ensure_session(&mut self, cx: &mut Cx, ui: &mut UiContext, visible: bool) {
        if !self.ensured
            && let Some(target) = &self.target
        {
            with_store(|store| store.ensure(cx, ui, &target.key(), self.uid, visible));
            self.ensured = true;
            self.core = Some(ui.core.clone());
        }
    }

    /// Copies the session's presented facts when its version moved.
    fn refresh_snapshot(&mut self, cx: &mut Cx) -> bool {
        if !self.visible {
            self.snapshot_stale = true;
            return false;
        }
        let Some(target) = &self.target else {
            return false;
        };
        let key = target.key();
        let seen = self.snap.as_ref().map(|s| s.version);
        let create_handoff =
            !key.is_subagent() && bridge::create_handoff_active(&key.host_id, &key.agent_id);
        let next = with_store(|store| {
            let session = store.sessions.get(&key)?;
            if Some(session.version) == seen
                && self
                    .snap
                    .as_ref()
                    .is_some_and(|s| s.create_handoff == create_handoff)
            {
                return None;
            }
            Some(Snap::of(session, create_handoff))
        });
        match next {
            Some(snap) => {
                let rows_changed = self.snap.as_ref().is_none_or(|old| old.rows_changed(&snap));
                if rows_changed {
                    self.redraw_session(cx);
                } else {
                    self.redraw_chrome_part(cx, TOAST);
                    // Resuming can restore Send without changing any row or agent field.
                    if self
                        .snap
                        .as_ref()
                        .is_some_and(|old| old.authorized != snap.authorized)
                    {
                        self.composer_list.redraw(cx);
                    }
                    let chrome_changed = self.snap.as_ref().is_none_or(|old| {
                        old.sync != snap.sync
                            || old.error != snap.error
                            || old.history_unavailable != snap.history_unavailable
                            || old.execution != snap.execution
                            || old.preparation_error != snap.preparation_error
                            || can_recover_model(&old.agent) != can_recover_model(&snap.agent)
                            || old.preparation_retrying != snap.preparation_retrying
                            || old.child_refreshing != snap.child_refreshing
                            || old.child_refresh_error != snap.child_refresh_error
                            || old.create_handoff != snap.create_handoff
                            || old.hydrated != snap.hydrated
                            || old.initial_sync_failed != snap.initial_sync_failed
                    });
                    if chrome_changed {
                        for part in [NON_READY, NON_READY_INDICATOR, CALLOUTS, HISTORY, EMPTY] {
                            self.redraw_chrome_part(cx, part);
                        }
                    }
                }
                self.requested_task_stops.retain(|token| {
                    task_controls::has_offer(task_controls::offered(&snap.agent), token)
                });
                if self
                    .snap
                    .as_ref()
                    .is_some_and(|old| old.epoch != snap.epoch)
                {
                    self.clear_tool_details();
                }
                if self
                    .snap
                    .as_ref()
                    .is_some_and(|old| old.epoch.is_some() && old.epoch != snap.epoch)
                {
                    // A rewind replaces the history, not the user's unsent text.
                    if matches!(
                        self.modal,
                        Some(Modal::Sheet { .. } | Modal::Lightbox { .. })
                    ) {
                        self.dismiss_modal(cx);
                    }
                    self.aside.threads = aside::Threads::default();
                    self.aside.state = RowState::default();
                    self.aside.reveal = None;
                    self.aside.unread = false;
                    self.aside.pending = None;
                    self.aside.error = None;
                    self.aside_list.redraw(cx);
                }
                // Foreground chunks cannot add a side turn or change its receipt.
                if self.snap.as_ref().is_some_and(|old| {
                    self.aside.absorbed == Some(old.version)
                        && self.aside.pending.is_none()
                        && old.timeline_shape.text_slot.is_some()
                        && old.epoch == snap.epoch
                        && old.hydrated == snap.hydrated
                        && Rc::ptr_eq(&old.timeline_shape, &snap.timeline_shape)
                }) {
                    self.aside.absorbed = Some(snap.version);
                }
                self.snap = Some(Rc::new(snap));
                self.sync_aside(cx);
                true
            }
            None => false,
        }
    }

    fn refresh_host(&mut self, cx: &mut Cx, ui: &UiContext) {
        // Draft saves, layout updates, latency samples and activity timestamps
        // do not change any of the fields below. Never rebuild titles for them.
        if self.host.revision == Some(ui.host_facts_revision) {
            return;
        }
        let Some(target) = &self.target else { return };
        let server_info = ui.server_infos.get(&target.host_id);
        let state = &*ui.state;
        let mut facts = HostFacts {
            revision: Some(ui.host_facts_revision),
            ..Default::default()
        };
        let row = host_row(state, &target.host_id);
        facts.connected = row.is_some_and(|r| get(r, "status") == "connected");
        facts.connecting = row.is_some_and(|r| get(r, "status") == "connecting");
        facts.label = row
            .map(crate::common::host_display_name)
            .unwrap_or(&target.host_id)
            .to_owned();
        facts.host_error = row
            .and_then(|r| error_text(get(r, "error")).or_else(|| error_text(get(r, "lastError"))));
        facts.maintenance = row.and_then(|r| optional(get(r, "maintenanceOperationId")));
        for host in list(get(state, "hosts")) {
            let server_id = str_of(get(host, "serverId")).to_owned();
            Rc::make_mut(&mut facts.labels).insert(
                server_id.clone(),
                crate::common::host_display_name(host).to_owned(),
            );
            let own = server_id == target.host_id;
            let mut titles = HashMap::new();
            for raw in ui
                .directory(host)
                .into_iter()
                .flat_map(|directory| directory.agents.iter())
            {
                let agent = agent_of(raw);
                if !facts.managed_children_running && host["status"] == "connected" {
                    facts.managed_children_running = bridge::managed_child_running(
                        &target.host_id,
                        &target.agent_id,
                        &server_id,
                        agent,
                    );
                }
                if own {
                    if let Some(id) = non_empty_str(get(agent, "id")) {
                        titles.insert(id.to_owned(), str_of(get(agent, "title")).to_owned());
                    }
                    if facts.agent_row.is_none() && get(agent, "id") == target.agent_id.as_str() {
                        facts.agent_row = Some(raw.clone());
                    }
                }
                let labels = &agent["labels"];
                if !target.is_subagent()
                    && labels["paseo.parent-agent-id"] == target.agent_id.as_str()
                    && str_or(&labels["paseo.parent-server-id"], &server_id) == target.host_id
                    && agent["archivedAt"].is_null()
                {
                    facts
                        .managed_children
                        .push((server_id.clone(), raw.clone()));
                }
            }
            if own {
                // Rows compare titles: unchanged ones keep their identity.
                facts.agent_titles = if *self.host.agent_titles == titles {
                    self.host.agent_titles.clone()
                } else {
                    Rc::new(titles)
                };
            }
        }
        facts.preferences = ui.preferences().clone();
        facts.server_info = server_info
            .cloned()
            .or_else(|| {
                row.map(|r| get(r, "serverInfo").clone())
                    .filter(Value::is_object)
            })
            .unwrap_or_else(|| super::store::server_info(&target.host_id));
        self.host.revision = facts.revision;
        if self.host.managed_children != facts.managed_children {
            self.subagent_cache = None;
        }
        if self.host != facts {
            self.redraw_session(cx);
        }
        self.host = facts;
    }

    fn preference_flag(&self, key: &str) -> Option<bool> {
        get(&self.host.preferences, key).as_bool()
    }

    fn outline_enabled(&self) -> bool {
        self.preference_flag("chatOutlineEnabled") != Some(false)
    }

    fn look(&self, width: f64) -> Look {
        let palette = crate::theme::current_palette();
        let typo = crate::theme::current_typography();
        let syntax = str_or(get(&self.host.preferences, "syntaxTheme"), "one");
        Look {
            palette,
            typo,
            compact: crate::common::is_compact_width(width),
            mobile: MOBILE,
            list_inset: if width < 720.0 { 12.0 } else { 16.0 },
            syntax: psess_highlight::SyntaxThemeId::from_name(syntax)
                .unwrap_or(psess_highlight::SyntaxThemeId::One),
        }
    }

    // ── stream model ────────────────────────────────────────────────────

    fn subagent_rows(&mut self) -> Rc<Vec<SubagentRow>> {
        with_store(|store| {
            let (Some(target), Some(snap)) = (&self.target, &self.snap) else {
                return Rc::default();
            };
            let nesting = self.feature("providerSubagentNesting");
            let provider = str_of(&snap.agent["provider"]);
            let omp = snap.provider() == "omp";
            let hidden_revision = store.hidden_subagents_revision;
            if let Some(cache) = &self.subagent_cache
                && cache.descriptors.as_ptr() == Rc::as_ptr(&snap.subagents)
                && cache.hidden_revision == hidden_revision
                && cache.nesting == nesting
                && cache.provider == provider
                && cache.omp == omp
            {
                return cache.rows.clone();
            }
            let rows = Rc::new(self.build_subagent_rows(target, snap, nesting, store));
            self.subagent_cache = Some(SubagentCache {
                descriptors: Rc::downgrade(&snap.subagents),
                hidden_revision,
                nesting,
                provider: provider.to_owned(),
                omp,
                rows: rows.clone(),
            });
            rows
        })
    }

    /// subagents/select.ts useSubagentsForParent.
    fn build_subagent_rows(
        &self,
        target: &ChatTarget,
        snap: &Snap,
        nesting: bool,
        store: &TimelineStore,
    ) -> Vec<SubagentRow> {
        if target.is_subagent() && !nesting {
            return Vec::new();
        }
        let mut rows = Vec::new();
        if !target.is_subagent() {
            for (server_id, raw) in &self.host.managed_children {
                let child = agent_of(raw);
                let id = str_of(get(child, "id")).to_owned();
                if !self.pending_removal.is_empty()
                    && self.pending_removal.contains(&format!("{server_id}:{id}"))
                {
                    continue;
                }
                rows.push(SubagentRow {
                    psess: true,
                    id,
                    server_id: server_id.clone(),
                    provider: str_of(get(child, "provider")).to_owned(),
                    omp_address: None,
                    status: optional(get(child, "status")),
                    title: optional(get(child, "title")),
                    description: None,
                    subtitle: None,
                    turn_open: get(get(child, "turn"), "phase") == "open"
                        || !get(child, "activeTurn").is_null(),
                    created_ms: parse_time(get(child, "createdAt")).unwrap_or(0),
                    workspace_id: optional(get(child, "workspaceId")),
                    cwd: optional(get(child, "cwd")),
                    parent_agent_id: None,
                    directory_row: Some(raw.clone()),
                });
            }
        }
        let parent_provider = str_of(&snap.agent["provider"]);
        let omp = snap.provider() == "omp";
        for child in snap.subagents.iter() {
            let id = str_of(get(child, "id"));
            let parent = get(child, "parentSubagentId");
            let skip = if target.is_subagent() {
                parent.as_str() != target.subagent_id.as_deref()
            } else {
                !parent.is_null() && nesting
            };
            // Hidden by "Delete finished subagents" against a daemon that cannot
            // delete them (app-wide; a child that runs again is un-hidden by the
            // store when its `running` descriptor arrives).
            if skip || store.subagent_hidden(&target.host_id, &target.agent_id, id) {
                continue;
            }
            let provider = str_or(get(child, "provider"), parent_provider);
            let omp_child = provider == "omp" || (omp && provider == parent_provider);
            rows.push(SubagentRow {
                psess: false,
                id: id.to_owned(),
                server_id: target.host_id.clone(),
                provider: provider.to_owned(),
                // OMP assigns the full dotted name, including any collision suffix.
                omp_address: omp_child.then(|| format!("agent://{id}")),
                status: optional(get(child, "status")),
                title: optional(get(child, "title")),
                description: optional(get(child, "description")),
                subtitle: optional(get(child, "subtitle")),
                turn_open: false,
                created_ms: parse_time(get(child, "createdAt")).unwrap_or(0),
                workspace_id: None,
                cwd: optional(get(child, "cwd")),
                parent_agent_id: Some(target.agent_id.clone()),
                directory_row: None,
            });
        }
        // Batch launches can share a millisecond. Neither progress updates nor
        // the arrival order of a refreshed list should move them around.
        rows.sort_unstable_by(|a, b| {
            b.created_ms
                .cmp(&a.created_ms)
                .then_with(|| b.id.cmp(&a.id))
                .then_with(|| b.server_id.cmp(&a.server_id))
                .then_with(|| b.psess.cmp(&a.psess))
        });
        rows
    }

    fn offered_provider_tasks<'a>(&self, snap: Option<&'a Snap>) -> &'a [Value] {
        if !self.host.connected
            || !self.feature("providerTaskStop")
            || self.archiving
            || self.target.as_ref().is_none_or(ChatTarget::is_subagent)
        {
            return &[];
        }
        snap.filter(|snap| snap.authorized && !snap.archived)
            .map(|snap| task_controls::offered(&snap.agent))
            .unwrap_or_default()
    }

    fn background_job(&self, id: &str) -> Option<&Value> {
        let snap = self.snap.as_deref()?;
        self.offered_provider_tasks(Some(snap))
            .iter()
            .chain(snap.job_history.iter())
            .find(|job| task_controls::is_background(job) && task_controls::id(job) == id)
    }

    fn job_context(&self, call: &str) -> Option<&str> {
        if call.is_empty() {
            return None;
        }
        let matches =
            |entry: &Value| entry["item"]["type"] == "tool_call" && entry["item"]["callId"] == call;
        self.items.iter().find_map(|item| {
            let row = item.stream_row()?;
            row.sources()
                .iter()
                .any(|entry| matches(entry))
                .then_some(item.id.as_str())
        })
    }

    fn can_acknowledge_job(&self) -> bool {
        self.host.connected
            && self.feature("providerJobHistory")
            && !self.archiving
            && self.target.as_ref().is_some_and(|t| !t.is_subagent())
            && self
                .snap
                .as_ref()
                .is_some_and(|s| s.authorized && !s.archived)
    }

    fn can_rerun_job(&self) -> bool {
        self.host.connected
            && self.feature("providerJobHistory")
            && !self.archiving
            && self
                .target
                .as_ref()
                .is_some_and(|target| !target.is_subagent())
            && self.snap.as_ref().is_some_and(|snap| {
                snap.authorized
                    && !snap.archived
                    && !snap.running
                    && snap.agent["persistence"]["sessionId"].is_string()
                    && snap.agent["persistence"]["nativeHandle"].is_string()
            })
    }

    fn ask_rerun_job(&mut self, cx: &mut Cx, ui: &mut UiContext, id: &str) {
        if !self.can_rerun_job() {
            return;
        }
        let Some(target) = self.target.clone() else {
            return;
        };
        let Some(job) = self.background_job(id) else {
            return;
        };
        let Some(command) = task_controls::rerunnable(job, target.cwd()).map(str::to_owned) else {
            return;
        };
        let agent = &self.snap.as_ref().unwrap().agent;
        let persistence = json!({"provider":agent["provider"],"sessionId":agent["persistence"]["sessionId"],
            "nativeHandle":agent["persistence"]["nativeHandle"]});
        let host = self
            .host
            .labels
            .get(&target.host_id)
            .unwrap_or(&target.host_id);
        let body = ta(
            "jobHistory.confirmBody",
            &[("host", host), ("cwd", target.cwd()), ("command", &command)],
        );
        self.close_modal(cx, ui);
        let ask = overlay::confirm(
            ui,
            &t("jobHistory.confirmTitle"),
            &body,
            &t("jobHistory.rerun"),
            true,
        );
        self.asks.insert(
            ask,
            Ask::RerunJob {
                target,
                job: id.to_owned(),
                command,
                persistence,
            },
        );
    }

    fn stop_provider_task(&mut self, cx: &mut Cx, ui: &mut UiContext, token: &str) {
        if !task_controls::has_offer(self.offered_provider_tasks(self.snap.as_deref()), token)
            || !self.requested_task_stops.insert(token.to_owned())
        {
            return;
        }
        if self
            .with_session(cx, ui, |s, io| {
                s.action(
                    io,
                    ActionKind::StopProviderTask {
                        token: token.to_owned(),
                    },
                    "agent.provider_tasks.stop.request",
                    "agent.provider_tasks.stop.response",
                    json!({"taskToken":token}),
                )
            })
            .is_none()
        {
            self.requested_task_stops.remove(token);
        }
    }

    /// Use the same child rows for the clearance calculation and the bar.
    fn track_layout(&mut self, cx: &mut Cx, look: Look) -> (Rc<Vec<SubagentRow>>, f64) {
        let Some(snap) = self.snap.clone().filter(|s| !s.archived && !self.archiving) else {
            return (Rc::default(), 0.0);
        };
        let subagent = self.target.as_ref().is_some_and(ChatTarget::is_subagent);
        let rows = self.subagent_rows();
        let visible = !rows.is_empty()
            || self.delete_status != DeleteFinished::Idle
            || !self.offered_provider_tasks(Some(&snap)).is_empty()
            || (!subagent && (!snap.job_history.is_empty() || !snap.latest_tasks().is_empty()));
        let height = if visible {
            tracks::pill_height(cx, &mut self.kit, look)
        } else {
            0.0
        };
        (rows, height)
    }

    /// agent-panel.dart `_streamRows` + `_timeline` items, oldest first.
    fn rebuild_items(&mut self, look: Look, track_height: f64) {
        let Some(snap) = self.snap.clone() else {
            return;
        };
        let Some(target) = &self.target else {
            return;
        };
        let level =
            DetailLevel::from_preference(get(&self.host.preferences, "toolCallDetailLevel"));
        let request_usage = RequestUsageMode::from_preferences(&self.host.preferences);
        let outgoing = if target.is_subagent() {
            0
        } else {
            bridge::outgoing_revision()
        };
        let clearance = if track_height > 0.0 {
            tracks::tail_clearance(look.compact, track_height)
        } else {
            0.0
        };
        let permission_count = if target.is_subagent() {
            0
        } else {
            snap.permissions.len()
        };
        let sig = ModelSig {
            outgoing,
            level,
            request_usage,
            open_turns: self.open_turns_revision,
            track_clearance: clearance,
            loading_older: self.older.loading(),
        };
        if let Some((key, previous)) = &self.model_sig
            && *key == sig
        {
            if Rc::ptr_eq(previous, &snap) {
                return;
            }
            if let Some(index) = self.live_item
                && let Some(slot) = previous.live_text_update(&snap, target.is_subagent())
                && let RowKind::Entry { row, .. } = &mut self.items[index].kind
                && Rc::ptr_eq(&row.entry, &previous.timeline[slot])
                && !matches!(row.usage, RowUsage::Turn(_))
                // With anonymous activity an interleaved turn can complete
                // this one. A newly arrived aggregate then needs regrouping.
                && !(request_usage == RequestUsageMode::Turn
                    && snap.timeline[slot]["item"].get("ompRequest").is_some()
                    && !matches!(snap.stream_tail(target.is_subagent()), StreamTail::Unfinished(Some(id))
                        if row.entry["turnId"] == id))
            {
                // Mounted widgets own the preceding immutable row. No other
                // item, including the live footer, depends on this reply.
                row.entry = snap.timeline[slot].clone();
                row.usage = if request_usage == RequestUsageMode::Each
                    && row.entry["item"].get("ompRequest").is_some()
                {
                    RowUsage::Each
                } else {
                    RowUsage::Hidden
                };
                self.model_sig = Some((sig, snap));
                return;
            }
        }
        // The first older page may start at the match. A following prepend can
        // supply its prompt and turn that previously visible answer into a fold.
        let reveal = match self.pending_jump {
            Some((seq, _, true)) => Some(seq),
            _ if self.model_sig.is_some() => self
                .find
                .selected_row
                .filter(|seq| self.items.iter().any(|item| item.seq() == Some(*seq))),
            _ => None,
        };
        self.model_sig = Some((sig, snap.clone()));
        let mut entries = std::borrow::Cow::Borrowed(snap.timeline.as_slice());
        let queued = if target.is_subagent() {
            Vec::new()
        } else {
            bridge::project_outgoing(
                &target.host_id,
                &target.workspace_id,
                &target.agent_id,
                &snap.agent,
                snap.running,
                &mut entries,
            )
        };
        let tail = snap.stream_tail(target.is_subagent());
        let rows = build_stream_rows(
            &entries,
            level,
            snap.provider(),
            |key, folded| {
                self.open_turns.contains(key)
                    || (reveal
                        .is_some_and(|seq| folded.iter().any(|entry| entry["seqStart"] == seq))
                        && self.open_turns.insert(key.to_owned()))
            },
            tail,
            request_usage,
            snap.has_older,
        );
        let running = snap.running;
        let auxiliary = auxiliary_footer_host(&rows, running || snap.has_newer);
        let foreground_tail = rows.iter().rposition(|row| !row.out_of_band());
        let auxiliary_after = auxiliary.and(foreground_tail);
        // Only a foreground tool, another message or a wait releases
        // streaming text. A simultaneous side question doesn't.
        let streaming_tail = foreground_tail.filter(|&i| {
            running
                && !snap.has_newer
                && !snap.awaiting_work(target.is_subagent())
                && rows[i].kind() != "user_message"
                && !matches!(tail, StreamTail::Unfinished(Some(id))
                    if non_empty_str(&rows[i].entry["turnId"]).is_some_and(|other| other != id))
        });
        let mut timing = derive_turn_timing(&rows, tail);
        // The oldest loaded turn can have its prompt in history that is not loaded
        // (a page boundary, or rows the session let go): it still has the start
        // the session saw.
        if snap.has_older {
            let first_prompt = rows
                .iter()
                .position(|row| row.kind() == "user_message")
                .unwrap_or(rows.len());
            for (index, turn) in &mut timing {
                if *index < first_prompt && turn.started_at.is_none() {
                    turn.started_at = get(&rows[*index].entry, "turnId")
                        .as_str()
                        .and_then(|id| snap.turns.get(id))
                        .and_then(|started| parse_time(get(started, "startedAt")));
                }
            }
        }
        let mut used = HashSet::new();
        let mut row_id = |i: usize| -> String {
            let row = &rows[i];
            let seq = get(&row.entry, "seqStart");
            let client = get(get(&row.entry, "item"), "clientMessageId");
            let id = if row.group.is_some() {
                format!("group:{}", row.group_id())
            } else if let Some(fold) = &row.fold {
                format!("turn:{}", fold.key)
            } else if let Some(seq) = seq.as_i64() {
                format!("seq:{seq}")
            } else if let Some(client) = client.as_str() {
                format!("pending:{client}")
            } else {
                format!("index:{i}")
            };
            if used.insert(id.clone()) {
                id
            } else {
                format!("{id}#{i}")
            }
        };
        let mut items = vec![RowItem {
            id: "history-start".into(),
            kind: RowKind::HistoryStart {
                loading: self.older.loading(),
            },
        }];
        let mut live_item = None;
        let mut last_reply_id = String::new();
        let mut previous_tasks: Option<Rc<Value>> = None;
        for i in 0..rows.len() {
            let item = get(&rows[i].entry, "item");
            let previous = previous_tasks.clone();
            if get(item, "type") == "todo" {
                previous_tasks = Some(Rc::new(item.clone()));
                // stream.ts appendTodoList: an unchanged list adds no card.
                if let Some(previous) = &previous
                    && rows::todo_activities(item, Some(previous)).is_empty()
                {
                    continue;
                }
            }
            let id = row_id(i);
            if is_reply(&rows[i].entry) {
                last_reply_id.clone_from(&id);
            }
            let host = if auxiliary_after == Some(i) {
                auxiliary
            } else {
                completed_footer_host(&rows, i, auxiliary)
            };
            let footer_below = host.is_some() || (running && i + 1 == rows.len());
            let below = rows.get(i + 1).map(|r| &*r.entry);
            let gap_below = if footer_below && below.is_some() {
                0.0
            } else {
                gap_between_stream_items(Some(&rows[i].entry), below)
            };
            if foreground_tail == Some(i) {
                live_item = Some(items.len());
            }
            items.push(RowItem {
                id: format!("stream:{id}"),
                kind: RowKind::Entry {
                    row: rows[i].clone(),
                    previous_tasks: previous,
                    footer_below,
                    streaming: streaming_tail == Some(i),
                    gap_below,
                },
            });
            if let Some(host) = host {
                items.push(RowItem {
                    id: format!("footer:{last_reply_id}"),
                    kind: RowKind::Footer {
                        response: Some(response_sources(&rows, host)),
                        timing: timing.get(&host).copied(),
                    },
                });
            }
        }
        if running {
            items.push(RowItem {
                id: "footer:live".into(),
                kind: RowKind::Footer {
                    response: None,
                    timing: None,
                },
            });
        }
        self.first_permission = (permission_count != 0).then_some(items.len());
        if permission_count != 0 {
            let mut attached = Vec::new();
            for (key, request) in snap.permissions.iter() {
                let card = RowItem {
                    id: format!("perm:{key}"),
                    kind: RowKind::Permission {
                        key: key.clone(),
                        request: Rc::new(request.clone()),
                    },
                };
                if let Some(host) = approval_host(&items, request) {
                    attached.push((host, card));
                } else {
                    // Older providers and calls outside the loaded window
                    // still need a reachable, actionable card.
                    items.push(card);
                }
            }
            // Keep request order within a group or a shared parent call.
            attached.sort_by_key(|(host, _)| *host);
            for (host, card) in attached.into_iter().rev() {
                if let Some(index) = &mut live_item
                    && host < *index
                {
                    *index += 1;
                }
                self.first_permission = Some(host + 1);
                items.insert(host + 1, card);
            }
        }
        // Messages the agent has not read yet wait below everything it is doing, nearest the
        // composer; each moves into the conversation where the agent reads it.
        let queued_shown = !queued.is_empty();
        if queued_shown {
            items.push(RowItem {
                id: "queued-gap".into(),
                kind: RowKind::Inset(16.0),
            });
            let mut queued = queued.into_iter().enumerate().peekable();
            while let Some((index, entry)) = queued.next() {
                let gap_below =
                    gap_between_stream_items(Some(&entry), queued.peek().map(|(_, next)| next));
                items.push(RowItem {
                    id: match get(&entry, "clientMessageId").as_str() {
                        Some(client) => format!("queued:{client}"),
                        None => format!("queued:#{index}"),
                    },
                    kind: RowKind::Entry {
                        row: StreamRow {
                            entry: Rc::new(entry),
                            group: None,
                            fold: None,
                            usage: RowUsage::Hidden,
                        },
                        previous_tasks: None,
                        footer_below: false,
                        streaming: false,
                        gap_below,
                    },
                });
            }
        }
        // The tail inset keeps the newest rows clear of the floating track bar.
        let footer_at_end = running || auxiliary_after.is_some_and(|i| i + 1 == rows.len());
        let existing = if footer_at_end && permission_count == 0 && !queued_shown {
            32.0
        } else {
            0.0
        };
        if clearance > existing {
            items.push(RowItem {
                id: "tail-inset".into(),
                kind: RowKind::Inset(clearance - existing),
            });
        }
        // Resolve against the current list state, not the previous frame:
        // touch/flick input may have moved while an older page was in flight.
        // The loading sentinel is not content and must never survive a prepend
        // as the reading anchor.
        let list = self.list.as_portal_list();
        if !self.sticky {
            // Never start PortalList's measured scan outside the replacement.
            // Sequence-based IDs can be reused after an epoch change.
            let previous = if self.ctx.as_ref().is_some_and(|ctx| ctx.epoch != snap.epoch) {
                &[][..]
            } else {
                self.items.as_slice()
            };
            let anchor = list.scroll_anchor(1);
            let (index, offset) = anchor
                .and_then(|a| remap_reading_anchor(previous, &items, a))
                .unwrap_or_else(|| {
                    let old = anchor.map_or_else(|| list.first_id(), |(i, _)| i);
                    let seq = previous.get(old).and_then(RowItem::seq);
                    (nearest_reading_row(&items, old, seq), 0.0)
                });
            list.set_first_id_and_scroll(index, offset);
        }
        if self.row_states.len() > items.len() + 256 {
            let live: HashSet<&String> = items.iter().map(|i| &i.id).collect();
            self.row_states.retain(|k, _| live.contains(k));
            self.row_states.shrink_to(items.len() + 256);
        }
        self.footer_at_end = footer_at_end;
        self.has_stream_rows = !rows.is_empty();
        self.live_item = live_item;
        self.items = items;
    }

    fn stream_empty(&self) -> bool {
        !self.has_stream_rows
            && self.snap.as_ref().is_none_or(|s| {
                s.permissions.is_empty()
                    || self.target.as_ref().is_some_and(ChatTarget::is_subagent)
            })
            && !self.footer_at_end
    }

    fn row_context(&mut self, look: Look, core: &psess_gui_core::CoreHandle) -> Rc<RowContext> {
        let target = self.target.clone().unwrap_or_default();
        let snap = self.snap.clone();
        let agent = snap.as_ref().map(|s| s.agent.clone()).unwrap_or_default();
        let subagent = target.is_subagent();
        let started = snap.as_ref().filter(|_| !subagent).and_then(|s| {
            let active = &agent["activeTurn"];
            parse_time(&active["startedAt"]).or_else(|| {
                s.turns
                    .get(str_of(&active["turnId"]))
                    .and_then(|turn| parse_time(&turn["startedAt"]))
            })
        });
        let live = self.host.connected
            && (subagent
                || (agent["snapshotAvailability"] != "last_persisted" && agent["_live"] != false));
        let find = self
            .find
            .highlight()
            .map(|(query, row_seq, occurrence)| FindTarget {
                query,
                row_seq,
                occurrence,
            });
        let agent_titles = self.host.agent_titles.clone();
        Rc::new(RowContext {
            look,
            host_id: target.host_id.clone(),
            agent_id: target.agent_id.clone(),
            workspace_id: target.workspace_id.clone(),
            cwd: target.cwd.clone(),
            is_subagent: target.is_subagent(),
            capabilities: get(&agent, "capabilities").clone(),
            expanded_tools: self.expanded_tools,
            auto_expand_reasoning: self.preference_flag("autoExpandReasoning") == Some(true),
            core: core.clone(),
            tool_details: self.tool_details.clone(),
            find,
            agent_titles,
            footer: LiveFooter {
                live,
                started_ms: started,
                pending_delivery: !target.is_subagent()
                    && bridge::has_pending_delivery(
                        &target.host_id,
                        &target.workspace_id,
                        &target.agent_id,
                    ),
                awaiting_work: snap.as_ref().is_some_and(|s| s.awaiting_work(subagent)),
            },
            can_fork_cursor: self.feature("agentForkContextCursor"),
            epoch: snap.as_ref().and_then(|s| s.epoch.clone()),
            native_bounds: std::cell::Cell::new(None),
        })
    }

    fn entry_of(&self, row_id: &str) -> Option<Rc<Value>> {
        self.items
            .iter()
            .find(|i| i.id == row_id)
            .and_then(|item| match &item.kind {
                RowKind::Entry { row, .. } => Some(row.entry.clone()),
                RowKind::Footer {
                    response: Some(response),
                    ..
                } => response.sources().last().cloned(),
                _ => None,
            })
    }

    // ── scrolling ───────────────────────────────────────────────────────

    fn detach(&mut self) {
        if !self.sticky {
            return;
        }
        self.sticky = false;
        self.list.as_portal_list().set_tail_range(false);
        self.sync_history_hold();
    }

    /// view.tsx scrollToBottom("jump-to-bottom").
    fn jump_to_latest(&mut self, cx: &mut Cx) {
        self.sticky = true;
        self.at_bottom = true;
        self.reader_scrolled = false;
        let list = self.list.as_portal_list();
        let last = self.items.len().saturating_sub(1);
        list.set_first_id_and_scroll(last, 0.0);
        list.set_tail_range(true);
        self.redraw_timeline(cx);
        self.redraw_chrome_part(cx, JUMP);
    }

    /// Brings `row_id` to the top of the stream (`offset` below its top edge).
    fn scroll_to_row(&mut self, cx: &mut Cx, row_id: &str, offset: f64) {
        let Some(index) = self.items.iter().position(|i| i.id == row_id) else {
            return;
        };
        self.detach();
        self.at_bottom = false;
        self.list
            .as_portal_list()
            .set_first_id_and_scroll(index, offset);
        self.redraw_timeline(cx);
        self.redraw_chrome_part(cx, JUMP);
    }

    fn row_id_of_seq(&self, seq: i64) -> Option<String> {
        self.items
            .iter()
            .find(|i| i.seq() == Some(seq))
            .map(|i| i.id.clone())
    }

    fn load_older(&mut self, cx: &mut Cx, ui: &mut UiContext) {
        let Some(snap) = &self.snap else { return };
        if !self.visible || self.older.loading() || !snap.has_older || snap.loading {
            return;
        }
        let Some(start) = snap.start_cursor.clone() else {
            return;
        };
        self.older.request = Some(start);
        self.with_session(cx, ui, |s, io| s.older(io));
        self.redraw_timeline(cx);
    }

    // ── outline ─────────────────────────────────────────────────────────

    /// use-chat-outline.ts: the prompt index for the served epoch, refreshed
    /// whenever a newer prompt arrives.
    fn refresh_prompts(&mut self, cx: &mut Cx, ui: &mut UiContext) {
        let Some(snap) = self.snap.clone() else {
            return;
        };
        let subagent = self.target.as_ref().is_some_and(ChatTarget::is_subagent);
        if subagent
            || !outline::supported()
            || !self.feature("agentTimelinePromptIndex")
            || snap.epoch.is_none()
            || !self.outline_enabled()
        {
            return;
        }
        if self.prompts_timeline.as_ptr() == Rc::as_ptr(&snap.timeline_shape)
            && self.prompts_epoch == snap.epoch
        {
            return;
        }
        self.prompts_timeline = Rc::downgrade(&snap.timeline_shape);
        // User prompts retain arrival order even when tool completions are
        // projected back onto older rows. Usually only the live tail is newer.
        let latest = snap
            .timeline
            .iter()
            .rev()
            .find(|r| r["item"]["type"] == "user_message")
            .map_or(-1, |r| int_of(&r["seqStart"]));
        if self.prompts_epoch == snap.epoch && latest <= self.prompts_latest {
            return;
        }
        self.prompts_latest = latest;
        if self.prompts_epoch != snap.epoch {
            self.rail.prompts.clear();
            self.redraw_chrome_part(cx, RAIL);
        }
        self.prompts_epoch = snap.epoch.clone();
        self.prompts_request += 1;
        let request = self.prompts_request;
        self.with_session(cx, ui, |s, io| {
            s.action(
                io,
                ActionKind::ListPrompts { request },
                "agent.timeline.list_prompts.request",
                "agent.timeline.list_prompts.response",
                json!({}),
            )
        });
    }

    fn jump_to_prompt(&mut self, cx: &mut Cx, ui: &mut UiContext, seq: i64) {
        self.reveals
            .retain(|r| !matches!(r.purpose, RevealFor::Prompt(_)));
        let Some(snap) = &self.snap else { return };
        let loaded = snap.timeline.iter().any(|r| {
            get(get(r, "item"), "type") == "user_message"
                && int_of(get(r, "seqStart")) <= seq
                && int_or(get(r, "seqEnd"), int_of(get(r, "seqStart"))) >= seq
        });
        if loaded {
            self.finish_prompt_jump(cx, seq);
            return;
        }
        self.request_reveal(cx, ui, seq, RevealFor::Prompt(seq));
    }

    fn request_reveal(&mut self, cx: &mut Cx, ui: &mut UiContext, seq: i64, purpose: RevealFor) {
        if let Some(result) = self.with_session(cx, ui, |s, io| s.reveal(io, seq)) {
            self.reveals.push(PendingReveal { purpose, result });
            self.sync_history_hold();
        }
    }

    fn finish_prompt_jump(&mut self, cx: &mut Cx, seq: i64) {
        let Some(snap) = &self.snap else { return };
        let row = snap
            .timeline
            .iter()
            .find(|r| {
                get(get(r, "item"), "type") == "user_message"
                    && int_of(get(r, "seqStart")) <= seq
                    && int_or(get(r, "seqEnd"), int_of(get(r, "seqStart"))) >= seq
            })
            .map(|r| int_of(get(r, "seqStart")));
        if let Some(row) = row {
            // Row top at the viewport top.
            self.jump_to_seq(cx, row, 0.0, false);
        }
    }

    /// Scrolls the row starting at `seq` to `offset` below the stream top;
    /// `find` then aligns the highlighted match under the find card. A row
    /// the current model lacks (history just paged in) waits for the next
    /// rebuild.
    fn jump_to_seq(&mut self, cx: &mut Cx, seq: i64, offset: f64, find: bool) {
        if !self.visible {
            self.pending_jump = Some((seq, offset, find));
            self.model_sig = None;
            return;
        }
        match self.row_id_of_seq(seq) {
            Some(id) => {
                self.pending_jump = None;
                self.scroll_to_row(cx, &id, offset);
                if find {
                    self.find_scroll = Some((id, 0));
                }
            }
            None => {
                self.pending_jump = Some((seq, offset, find));
                self.model_sig = None;
                self.redraw_timeline(cx);
            }
        }
    }

    /// Shows or folds a finished turn's work below its summary row.
    fn toggle_turn(&mut self, cx: &mut Cx, key: String) {
        if !self.open_turns.remove(&key) {
            self.open_turns.insert(key);
        }
        self.open_turns_revision += 1;
        self.model_sig = None;
        self.redraw_timeline(cx);
    }

    // ── find ────────────────────────────────────────────────────────────

    fn open_find(&mut self, cx: &mut Cx, ui: &mut UiContext) {
        if MOBILE || self.snap.is_none() {
            return;
        }
        self.find.show();
        self.find_field
            .as_ptext_field()
            .set_placeholder(cx, &t("paneFind.placeholder"));
        self.find_open = true;
        self.pump_find_requests(cx, ui);
        self.redraw_chrome_part(cx, FIND);
        // The card's layer has nothing painted before its first open, so redrawing it
        // alone schedules no frame: opened from the keyboard, the card stayed away
        // until the pointer moved. The stream redraws too, as it makes room for it.
        self.redraw_timeline(cx);
    }

    fn cancel_find_work(&mut self, cx: &mut Cx) {
        if let Some((timer, _, _)) = self.find_timer.take() {
            cx.stop_timer(timer);
        }
        if let Some(id) = self.find_request.take() {
            with_store(|store| store.cancel_read(&id));
        }
        self.reveals
            .retain(|r| !matches!(r.purpose, RevealFor::Find(_)));
        if matches!(self.pending_jump, Some((_, _, true))) {
            self.pending_jump = None;
        }
        self.find_scroll = None;
    }

    fn release_find_focus(&self, cx: &mut Cx) -> WidgetUid {
        self.find_field.as_ptext_field().release_focus(cx);
        self.find_field.widget_uid()
    }

    fn close_find(&mut self, cx: &mut Cx, ui: &mut UiContext) {
        // Once removed the field no longer receives its KeyFocusLost action.
        ui.push(UiEffect::SetFocusScope {
            owner: self.release_find_focus(cx),
            scope: None,
        });
        self.cancel_find_work(cx);
        self.find.close();
        self.find_open = false;
        self.sync_history_hold();
        self.find_field_rect = None;
        self.redraw_chrome_part(cx, FIND);
        self.redraw_timeline(cx);
    }

    /// Runs the find controller's requests and redraws the current highlight.
    fn pump_find(&mut self, cx: &mut Cx, ui: &mut UiContext) {
        self.pump_find_requests(cx, ui);
        if self.visible && self.find_open {
            self.redraw_chrome_part(cx, FIND);
            self.redraw_timeline(cx);
        }
    }

    fn pump_find_requests(&mut self, cx: &mut Cx, ui: &mut UiContext) {
        if self.find.failure.is_some() {
            self.cancel_find_work(cx);
        }
        if !self.visible {
            return;
        }
        let requests = std::mem::take(&mut self.find.requests);
        for request in requests {
            match request {
                find::Request::Debounce { token } | find::Request::WaitDeadline { token } => {
                    if let Some((timer, _, _)) = self.find_timer.take() {
                        cx.stop_timer(timer);
                    }
                    let wait = matches!(request, find::Request::WaitDeadline { .. });
                    let timer = cx.start_timeout(if wait { 5.0 } else { 0.12 });
                    self.find_timer = Some((timer, token, wait));
                }
                find::Request::Search {
                    token,
                    query,
                    cursor,
                } => {
                    let mut fields = json!({"query": query});
                    if let Some(cursor) = cursor {
                        fields["cursor"] = json!(cursor);
                    }
                    self.find_request = self.with_session(cx, ui, |s, io| {
                        s.action(
                            io,
                            ActionKind::Search { token },
                            "agent.timeline.search.request",
                            "agent.timeline.search.response",
                            fields,
                        )
                    });
                }
                find::Request::Load { token, seq } => {
                    self.request_reveal(cx, ui, seq, RevealFor::Find(token));
                }
                find::Request::ScrollTo { row } => {
                    // Like an outline jump, a find reveal leaves sticky-bottom.
                    let clearance = self.find_card_h + 8.0;
                    self.jump_to_seq(cx, row, clearance, true);
                }
            }
        }
        if !self.find.requests.is_empty() {
            self.pump_find_requests(cx, ui);
        }
    }

    // ── actions ─────────────────────────────────────────────────────────

    fn conversation_action(&mut self, cx: &mut Cx, ui: &mut UiContext, action: &str) {
        match action {
            "find" => self.open_find(cx, ui),
            "outline" => self.show_outline(cx, ui),
            "tools" => {
                self.expanded_tools = !self.expanded_tools;
                self.model_sig = None;
                self.redraw_timeline(cx);
            }
            "sync" => {
                self.with_session(cx, ui, |s, io| s.reload(io));
            }
            other => self.lifecycle(cx, ui, other),
        }
    }

    fn show_outline(&mut self, cx: &mut Cx, ui: &mut UiContext) {
        if MOBILE {
            return;
        }
        self.with_session(cx, ui, |s, io| {
            s.action(
                io,
                ActionKind::OutlineMenu,
                "agent.timeline.list_prompts.request",
                "agent.timeline.list_prompts.response",
                json!({}),
            )
        });
    }

    fn lifecycle(&mut self, cx: &mut Cx, ui: &mut UiContext, action: &str) {
        let Some(snap) = self.snap.clone() else {
            return;
        };
        match action {
            "rename" => {
                let id = overlay::prompt_text(
                    ui,
                    &t("agentPanel.conversation.renameTitle"),
                    None,
                    str_of(get(&snap.agent, "title")),
                    "",
                    &t("common.actions.save"),
                );
                self.asks.insert(id, Ask::Rename);
            }
            "refresh" => {
                if !snap.archived {
                    ui.toast(t("workspace.tabs.toasts.reloadingAgent"), false);
                }
                self.with_session(cx, ui, |s, io| {
                    s.action(
                        io,
                        ActionKind::Refresh,
                        "refresh_agent_request",
                        "status",
                        json!({}),
                    )
                });
            }
            "fork" => {
                self.fork(cx, ui, json!({}), None);
            }
            "archive" => {
                let id = overlay::confirm(
                    ui,
                    &t("agentPanel.conversation.archiveTitle"),
                    &t("agentPanel.conversation.archiveBody"),
                    &t("agentList.archiveSheet.archive"),
                    true,
                );
                self.asks.insert(id, Ask::Confirm("archive"));
            }
            "delete" => {
                let id = overlay::confirm(
                    ui,
                    &t("agentPanel.conversation.deleteTitle"),
                    &t("agentPanel.conversation.deleteBody"),
                    &t("workspace.fileActions.delete"),
                    true,
                );
                self.asks.insert(id, Ask::Confirm("delete"));
            }
            "detach" => {
                self.with_session(cx, ui, |s, io| {
                    s.action(
                        io,
                        ActionKind::Detach,
                        "agent.detach.request",
                        "agent.detach.response",
                        json!({}),
                    )
                });
            }
            "cancel" => {
                if let Some(target) = self.target.as_ref().filter(|target| !target.is_subagent())
                    && let Some(snap) = &self.snap
                {
                    bridge::request_stop(ui, &target.host_id, &target.agent_id, &snap.agent);
                }
            }
            "usage" => {
                self.modal = Some(Modal::Usage);
                self.modal_state = RowState::default();
                self.redraw_modal(cx);
            }
            _ => {}
        }
    }

    /// Capture the checkpoint when the row menu opens, not after an asynchronous
    /// timeline replacement while the menu is visible.
    fn fork_boundary(&self, entry: &Value) -> Value {
        let mut fields = json!({});
        if self.feature("agentForkContextCursor")
            && let Some(epoch) = self.snap.as_ref().and_then(|s| s.epoch.as_deref())
            && let Some(seq) = get(entry, "seqEnd").as_u64()
        {
            fields["boundaryCursor"] = json!({"epoch": epoch, "seq": seq});
        }
        if let Some(id) = get(get(entry, "item"), "messageId")
            .as_str()
            .filter(|id| !id.is_empty())
        {
            fields["boundaryMessageId"] = json!(id);
        }
        fields
    }

    /// A fork keeps its original attachment-only draft; handoff reviews an editable brief.
    fn fork(
        &mut self,
        cx: &mut Cx,
        ui: &mut UiContext,
        fields: Value,
        footer: Option<(&str, bool)>,
    ) {
        if self.pending_fork.is_some() {
            return;
        }
        if !self.feature("agentForkContext") {
            self.show_failure(cx, t("message.actions.forkUnavailable"));
            return;
        }
        if self
            .with_session(cx, ui, |s, io| {
                s.action(
                    io,
                    ActionKind::Fork,
                    "agent.fork_context.request",
                    "agent.fork_context.response",
                    fields,
                )
            })
            .is_none()
        {
            return;
        }
        self.pending_fork = Some(PendingFork {
            config: self.config(),
            row: footer.map(|(row, _)| row.to_owned()),
        });
        if let Some((row, completed)) = footer
            && let Some(state) = self.row_states.get(row)
        {
            let mut state = state.borrow_mut();
            state.menu_busy.insert(if completed {
                format!("fork:{row}")
            } else {
                "fork:live".into()
            });
            state.invalidate();
        }
    }

    fn config(&self) -> Value {
        let target = self.target.clone().unwrap_or_default();
        let agent = self
            .snap
            .as_ref()
            .map(|s| s.agent.clone())
            .unwrap_or_default();
        let mut config = json!({"provider": get(&agent, "provider"), "cwd": target.cwd()});
        if !get(&agent, "model").is_null() {
            config["model"] = get(&agent, "model").clone();
        }
        if !get(&agent, "currentModeId").is_null() {
            config["modeId"] = get(&agent, "currentModeId").clone();
        }
        if !get(&agent, "thinkingOptionId").is_null() {
            config["thinkingOptionId"] = get(&agent, "thinkingOptionId").clone();
        }
        let mut features = serde_json::Map::new();
        for f in list(get(&agent, "features")) {
            features.insert(str_of(get(f, "id")).to_owned(), get(f, "value").clone());
        }
        config["featureValues"] = Value::Object(features);
        config
    }

    fn respond_permission(
        &mut self,
        cx: &mut Cx,
        ui: &mut UiContext,
        key: &str,
        action: &str,
        response: Value,
    ) {
        let Some(snap) = &self.snap else { return };
        let Some((_, request)) = snap.permissions.iter().find(|(k, _)| k == key) else {
            return;
        };
        let request_id = get(request, "id").clone();
        let state = self.row_state(&format!("perm:{key}"));
        {
            let mut state = state.borrow_mut();
            if let Some(card) = state.permission.as_mut() {
                // One response per card until it resolves or fails.
                if card.pending {
                    return;
                }
                card.pending = true;
                card.failed = false;
                card.responding_action = Some(action.to_owned());
                state.invalidate();
            }
        }
        let sent = self
            .with_session(cx, ui, |s, io| {
                s.action_with_timeout(
                    io,
                    ActionKind::Permission {
                        key: key.to_owned(),
                    },
                    "agent_permission_response",
                    "agent_permission_resolved",
                    json!({"requestId": request_id, "response": response}),
                    Duration::from_secs(15),
                )
            })
            .is_some();
        if !sent {
            // No completion will arrive to clear pending; show the card as failed.
            let mut state = state.borrow_mut();
            if let Some(card) = state.permission.as_mut()
                && card.pending
            {
                card.pending = false;
                card.failed = true;
                state.invalidate();
            }
        }
        self.redraw_timeline(cx);
    }

    /// The panel's toast (agent-panel.tsx `toast ?? syncToast`).
    fn panel_toast(&self) -> Option<Toast> {
        if let Some((seq, message)) = &self.error {
            return Some(Toast {
                id: format!("error:{seq}"),
                message: message.clone(),
                variant: ToastVariant::Error,
                spinner: false,
                duration: Some(3.2),
            });
        }
        let snap = self.snap.as_ref();
        if let Some(notice) = snap.and_then(|s| s.notice.clone()) {
            return Some(Toast {
                id: format!("notice:{notice}"),
                message: notice,
                variant: ToastVariant::Normal,
                spinner: false,
                duration: Some(3.2),
            });
        }
        if let Some(snap) = snap {
            let id = format!("older-history:{}", snap.older_failures);
            if snap.older_failures > 0 && !self.dismissed_toasts.contains(&id) {
                return Some(Toast {
                    id,
                    message: t("loadOlderHistory.failed"),
                    variant: ToastVariant::Normal,
                    spinner: false,
                    duration: Some(2.2),
                });
            }
        }
        if let Some(maintenance) = &self.host.maintenance {
            let id = format!("maintenance:{maintenance}");
            if !self.dismissed_toasts.contains(&id) {
                return Some(Toast {
                    id,
                    message: t("agentPanel.states.daemonMaintenance"),
                    variant: ToastVariant::Normal,
                    spinner: true,
                    duration: None,
                });
            }
        }
        let snap = snap?;
        if snap.archived {
            return None;
        }
        // A dropped host shows the Disconnected callout instead (with Retry).
        if !self.host.connected {
            return None;
        }
        if snap.sync == SyncStatus::Pending && snap.hydrated && !snap.create_handoff {
            return Some(Toast {
                id: "updating".into(),
                message: t("agentPanel.states.updating"),
                variant: ToastVariant::Normal,
                spinner: true,
                duration: None,
            });
        }
        None
    }

    fn dismiss_toast(&mut self, cx: &mut Cx, ui: &mut UiContext, id: &str) {
        if id.starts_with("error:") {
            self.error = None;
        } else if id.starts_with("notice:") {
            self.with_session(cx, ui, |s, _| s.dismiss_notice());
        } else {
            self.dismissed_toasts.insert(id.to_owned());
        }
        self.toast_shown = None;
        self.redraw_chrome_part(cx, TOAST);
    }

    // ── file links ──────────────────────────────────────────────────────

    /// use-file-link.ts openAssistantFileLink.
    fn open_link(
        &mut self,
        cx: &mut Cx,
        ui: &mut UiContext,
        destination: Resolution,
        intent: FileLinkIntent,
    ) {
        match destination {
            Resolution::Ignored => {}
            Resolution::External(url) => ui.push(UiEffect::OpenExternal { url }),
            Resolution::File(path) => self.open_inline_path(cx, ui, path, intent),
            Resolution::NeedsLookup {
                query,
                token,
                target: path,
            } => {
                let Some(chat) = &self.target else { return };
                let fields = json!({
                    "query": query,
                    "cwd": chat.cwd().trim(),
                    "includeFiles": true,
                    "includeDirectories": false,
                    "matchMode": "suffix",
                    "limit": 1,
                });
                self.with_session(cx, ui, |s, io| {
                    s.host_request(
                        io,
                        ActionKind::LookupFile {
                            token,
                            target: path,
                            intent,
                        },
                        "directory_suggestions_request",
                        "directory_suggestions_response",
                        fields,
                    )
                });
            }
        }
    }

    /// path-open.ts createInlinePathOpener.open.
    fn open_inline_path(
        &mut self,
        cx: &mut Cx,
        ui: &mut UiContext,
        target: InlinePathTarget,
        intent: FileLinkIntent,
    ) {
        let Some(chat) = self.target.clone() else {
            return;
        };
        let generation = OPEN_GENERATION.with(|g| {
            g.set(g.get() + 1);
            g.get()
        });
        let root = chat.cwd().to_owned();
        let Some((directory, file)) =
            links::normalize_inline_path_target(&target.path, Some(&root))
        else {
            return;
        };
        if let Some(file) = &file
            && target.line_start.is_none()
            && !links::is_absolute_file_path(file)
            && !root.trim().is_empty()
        {
            // A workspace folder (even one with a dot) reveals in the explorer.
            let fields = json!({"cwd": root, "path": file, "mode": "list"});
            self.with_session(cx, ui, |s, io| {
                s.host_request(
                    io,
                    ActionKind::ProbeFolder {
                        generation,
                        target: target.with_path(file.clone()),
                        intent,
                    },
                    "file_explorer_request",
                    "file_explorer_response",
                    fields,
                )
            });
            return;
        }
        self.finish_open(
            ui,
            file.as_deref(),
            &directory,
            target.line_start,
            target.line_end,
            intent,
        );
    }

    fn finish_open(
        &mut self,
        ui: &mut UiContext,
        file: Option<&str>,
        directory: &str,
        line_start: Option<i64>,
        line_end: Option<i64>,
        intent: FileLinkIntent,
    ) {
        let Some(chat) = self.target.clone() else {
            return;
        };
        let Some(file) = file else {
            let target = PanelTarget::new("files", &chat.host_id, &chat.workspace_id, chat.cwd())
                .with_data(json!({"path": directory}));
            ui.push(UiEffect::OpenFileLink {
                target,
                placement: TabPlacement::Explorer,
                intent,
            });
            return;
        };
        let mut data = json!({"path": file});
        if let Some(start) = line_start {
            data["line"] = json!(start);
            if let Some(end) = line_end.filter(|e| *e >= start) {
                data["lineEnd"] = json!(end);
            }
        }
        let title = crate::features::files::path::remote_basename(file, Some(chat.cwd()));
        let target = PanelTarget::new("file", &chat.host_id, &chat.workspace_id, chat.cwd())
            .with_id(file)
            .with_title(title)
            .with_data(data);
        let side =
            get(get(&self.host.preferences, "openInSidePane"), "chatFiles").as_bool() == Some(true);
        let compact = crate::common::is_compact_width(self.content_rect.size.x);
        ui.push(UiEffect::OpenFileLink {
            target,
            placement: if !compact && side {
                TabPlacement::Beside
            } else {
                TabPlacement::Main
            },
            intent,
        });
    }

    // ── subagents ───────────────────────────────────────────────────────

    fn subagent_target(&self, row: &SubagentRow) -> PanelTarget {
        let chat = self.target.clone().unwrap_or_default();
        let title = row
            .label()
            .unwrap_or_else(|| t("agentPanel.conversation.subagent"));
        if row.psess {
            PanelTarget::new(
                "agent",
                &row.server_id,
                row.workspace_id.as_deref().unwrap_or(&chat.workspace_id),
                row.cwd.as_deref().unwrap_or(chat.cwd()),
            )
            .with_id(row.id.clone())
            .with_title(title)
        } else {
            PanelTarget::new(
                "provider_subagent",
                &chat.host_id,
                &chat.workspace_id,
                row.cwd.as_deref().unwrap_or(chat.cwd()),
            )
            .with_id(row.id.clone())
            .with_title(title)
            .with_data(json!({"parentAgentId": row.parent_agent_id}))
        }
    }

    fn cross_workspace(&self, row: &SubagentRow) -> bool {
        let chat = self.target.clone().unwrap_or_default();
        row.psess
            && (row.server_id != chat.host_id
                || row
                    .workspace_id
                    .as_deref()
                    .is_some_and(|w| w != chat.workspace_id))
    }

    /// subagents/opens-in-sheet.ts: compact, same workspace, not already a tab.
    fn opens_in_sheet(&self, ui: &UiContext, row: &SubagentRow) -> bool {
        self.sheet_template.is_some()
            && crate::common::is_compact_width(self.content_rect.size.x)
            && !self.cross_workspace(row)
            && ui.layout.target(&self.subagent_target(row).key()).is_none()
    }

    fn open_subagent(&mut self, cx: &mut Cx, ui: &mut UiContext, row: &SubagentRow) {
        if self.cross_workspace(row) {
            ui.push(UiEffect::OpenSession {
                host_id: row.server_id.clone(),
                agent_id: row.id.clone(),
            });
            return;
        }
        let target = self.subagent_target(row);
        if self.opens_in_sheet(ui, row) {
            self.modal = Some(Modal::Subagent {
                label: row.label().unwrap_or_else(|| t("common.states.loading")),
                provider: row.provider.clone(),
                tab: target.clone(),
            });
            if let Some(ptr) = self.sheet_template {
                let panel = WidgetRef::new_from_ptr(cx, Some(ptr));
                panel.as_chat_panel().set_sheet_template(Some(ptr));
                let subagent = target.kind == "provider_subagent";
                let chat = ChatTarget {
                    host_id: target.server_id.clone(),
                    agent_id: if subagent {
                        str_of(get(&target.data, "parentAgentId")).to_owned()
                    } else {
                        target.id.clone().unwrap_or_default()
                    },
                    subagent_id: if subagent { target.id.clone() } else { None },
                    workspace_id: target.workspace_id.clone(),
                    cwd: (!target.cwd.is_empty()).then(|| target.cwd.clone()),
                    tab_key: target.key(),
                    sheet: true,
                    title: target.title.clone(),
                };
                panel.as_chat_panel().set_target(cx, chat);
                panel.as_chat_panel().set_visible(cx, true);
                self.sheet_panel = Some(panel);
            }
            self.redraw_modal(cx);
            return;
        }
        ui.push(UiEffect::OpenTab {
            target,
            placement: TabPlacement::Main,
        });
    }

    fn close_modal(&mut self, cx: &mut Cx, ui: &mut UiContext) {
        if !self.modal_blocks() && self.aside.modal() {
            self.close_aside(cx, ui);
        } else if matches!(self.modal, Some(Modal::Track(_))) {
            self.close_track(cx);
        } else if let Some(Modal::Lightbox {
            source:
                LightboxSource::Assistant {
                    row,
                    sheet_kind: Some(kind),
                    ..
                },
            ..
        }) = &mut self.modal
        {
            self.modal = Some(Modal::Sheet {
                row: std::mem::take(row),
                kind: std::mem::take(kind),
            });
            self.clear_modal_surface();
            self.detail_motion = SheetMotion::opened();
            self.redraw_modal(cx);
        } else if matches!(self.modal, Some(Modal::Sheet { .. })) {
            self.detail_motion.set_open(cx, false);
            self.window_modal = None;
            self.cancel_modal_input();
            if !self.detail_motion.is_moving() {
                self.dismiss_modal(cx);
            }
        } else {
            self.dismiss_modal(cx);
        }
    }

    /// subagents/archive-subagent.ts requestArchiveSubagent.
    fn ask_archive_subagent(&mut self, ui: &mut UiContext, row: SubagentRow) {
        let label =
            tracks::row_label(row.title.as_deref()).unwrap_or_else(|| "this subagent".into());
        let running = row.status.as_deref() == Some("running");
        let (title, message) = if running {
            (
                t("agentPanel.conversation.archiveRunningSubagentTitle"),
                ta(
                    "agentPanel.conversation.archiveRunningSubagentBody",
                    &[("label", &label)],
                ),
            )
        } else {
            (
                t("agentPanel.conversation.archiveSubagentTitle"),
                ta(
                    "agentPanel.conversation.archiveSubagentBody",
                    &[("label", &label)],
                ),
            )
        };
        let id = overlay::confirm(
            ui,
            &title,
            &message,
            &t("agentList.archiveSheet.archive"),
            true,
        );
        self.asks.insert(id, Ask::ArchiveSubagent(row));
    }

    fn ask_detach_subagent(&mut self, ui: &mut UiContext, row: SubagentRow) {
        let label = tracks::row_label(row.title.as_deref())
            .unwrap_or_else(|| t("agentPanel.conversation.thisSubagent"));
        let id = overlay::confirm(
            ui,
            &t("agentPanel.conversation.detachSubagentTitle"),
            &ta(
                "agentPanel.conversation.detachSubagentBody",
                &[("label", &label)],
            ),
            &t("agentPanel.conversation.detach"),
            false,
        );
        self.asks.insert(id, Ask::DetachSubagent(row));
    }

    /// "Delete finished subagents" (replaces archive-finished.ts): confirm,
    /// then delete every finished row.
    fn ask_delete_finished(&mut self, ui: &mut UiContext) {
        if matches!(self.delete_status, DeleteFinished::Deleting { .. }) {
            return;
        }
        let count = self
            .subagent_rows()
            .iter()
            .filter(|row| row.is_finished())
            .count();
        if count == 0 {
            return;
        }
        let message = ta(
            "subagents.deleteFinishedConfirm",
            &[("count", &count.to_string())],
        );
        let id = overlay::confirm(
            ui,
            &t("subagents.deleteFinishedAction"),
            &message,
            &t("workspace.fileActions.delete"),
            true,
        );
        self.asks.insert(id, Ask::DeleteFinished);
    }

    /// Finished provider children go to the daemon in one request (it removes
    /// their stored transcripts and tells every client); a daemon without
    /// `providerSubagentDelete` cannot delete them, so they are only hidden for
    /// this app session, as the original archive-finished did. Finished
    /// managed children are deleted one by one.
    fn delete_finished(&mut self, cx: &mut Cx, ui: &mut UiContext) {
        if matches!(self.delete_status, DeleteFinished::Deleting { .. }) {
            return;
        }
        let eligible: Vec<SubagentRow> = self
            .subagent_rows()
            .iter()
            .filter(|row| row.is_finished())
            .cloned()
            .collect();
        if eligible.is_empty() {
            return;
        }
        let total = eligible.len();
        let (provider, psess): (Vec<SubagentRow>, Vec<SubagentRow>) =
            eligible.into_iter().partition(|row| !row.psess);
        let mut run = DeleteRun {
            total,
            queue: psess.into_iter().rev().collect(),
            ..DeleteRun::default()
        };
        if !provider.is_empty() {
            let ids: Vec<String> = provider.into_iter().map(|row| row.id).collect();
            if self.feature("providerSubagentDelete") {
                run.provider_pending = self
                    .with_session(cx, ui, |s, io| s.delete_subagents(io, ids.clone()))
                    .is_some();
                if !run.provider_pending {
                    run.failed += ids.len();
                    run.completed += ids.len();
                }
            } else if let Some(target) = &self.target {
                with_store(|store| {
                    store.hide_subagents(
                        &target.host_id,
                        &target.agent_id,
                        ids.iter().map(String::as_str),
                    )
                });
                run.completed += ids.len();
            }
        }
        self.delete_run = run;
        self.delete_next(cx, ui);
    }

    fn delete_next(&mut self, cx: &mut Cx, ui: &mut UiContext) {
        while !self.delete_run.in_flight
            && let Some(row) = self.delete_run.queue.pop()
        {
            let key = format!("{}:{}", row.server_id, row.id);
            let fields = json!({"agentId": row.id});
            let kind = ActionKind::DeleteFinished { key };
            // A child on another host is deleted there; its outcome still
            // counts toward this run (failures become the retry count).
            let sent = self.with_session(cx, ui, |s, io| {
                s.request_on_host(
                    io,
                    &row.server_id,
                    kind,
                    "delete_agent_request",
                    "agent_deleted",
                    fields,
                )
            });
            if sent.is_some() {
                self.delete_run.in_flight = true;
            } else {
                self.delete_run.failed += 1;
                self.delete_run.completed += 1;
            }
        }
        let run = &self.delete_run;
        self.delete_status = if run.in_flight || run.provider_pending {
            DeleteFinished::Deleting {
                completed: run.completed,
                total: run.total,
            }
        } else if run.failed > 0 {
            DeleteFinished::Failed {
                failed: run.failed,
                total: run.failed,
            }
        } else {
            DeleteFinished::Idle
        };
        self.model_sig = None;
        self.redraw_timeline(cx);
        self.redraw_chrome_part(cx, TRACKS);
        self.redraw_modal(cx);
    }

    fn clear_tool_details(&self) {
        self.tool_details.borrow_mut().clear(|id| {
            with_store(|store| store.cancel_read(id));
        });
        self.replies
            .borrow_mut()
            .retain(|reply| !matches!(reply.kind, ActionKind::ToolDetail { .. }));
    }

    fn invalidate_tool(&self, cx: &mut Cx, row: &str) {
        if let Some(state) = self.row_states.get(row) {
            state.borrow_mut().invalidate();
            self.redraw_timeline(cx);
        }
        if matches!(&self.modal, Some(Modal::Sheet { row: id, .. }) if id == row) {
            self.redraw_modal(cx);
        }
    }

    fn retry_tool(&self, cx: &mut Cx, token: u64) {
        if let Some(row) = self.tool_details.borrow_mut().retry(token) {
            self.invalidate_tool(cx, row);
        }
    }

    fn sync_tool_details(&self, cx: &mut Cx, ui: &mut UiContext) {
        let mut details = self.tool_details.borrow_mut();
        let count = details.sweep(
            self.detail_motion.open && matches!(self.modal, Some(Modal::Sheet { .. })),
            |row| {
                self.presentations
                    .mounted
                    .iter()
                    .any(|&index| self.items.get(index).is_some_and(|item| item.id == row))
            },
            |row| {
                if let Some(state) = self.row_states.get(row) {
                    state.borrow_mut().invalidate();
                }
            },
            |id| with_store(|store| store.cancel_read(id)),
        );
        if count > 0 {
            let epoch = self.snap.as_ref().and_then(|snap| snap.epoch.as_deref());
            if let Err(reason) = self
                .with_session(cx, ui, |s, io| details.pump(count, s, io, epoch))
                .unwrap_or(Err(DetailFailure::Offline))
            {
                details.reject_queued(reason, |row| self.invalidate_tool(cx, row));
            }
        }
    }

    // ── completions ─────────────────────────────────────────────────────

    fn on_completion(&mut self, cx: &mut Cx, ui: &mut UiContext, completion: Completion) {
        let Completion { kind, result } = completion;
        match &kind {
            ActionKind::Permission { .. } | ActionKind::Fork | ActionKind::Rewind { .. } => {
                self.redraw_timeline(cx);
            }
            ActionKind::ArchiveSubagent { .. } => {
                self.redraw_timeline(cx);
                self.redraw_chrome_part(cx, TRACKS);
                self.redraw_modal(cx);
            }
            ActionKind::ListPrompts { .. } => self.redraw_chrome_part(cx, RAIL),
            ActionKind::Unarchive => self.redraw_chrome_part(cx, CALLOUTS),
            ActionKind::Archive | ActionKind::Delete => self.redraw_chrome_part(cx, ARCHIVING),
            _ => {}
        }
        match kind {
            ActionKind::ToolDetail { token } => {
                let Some(target) = &self.target else { return };
                let epoch = self.snap.as_ref().and_then(|snap| snap.epoch.as_deref());
                if let Some(row) = self.tool_details.borrow_mut().complete(
                    token,
                    &target.key(),
                    epoch,
                    result.ok(),
                ) {
                    self.invalidate_tool(cx, row);
                }
            }
            ActionKind::SideQuestion { .. } | ActionKind::SideQuestionStop => {
                let failure = match result {
                    Ok(body) => error_text(get(&body, "error")),
                    Err(error) => Some(error.message),
                };
                if let Some(message) = failure {
                    if let ActionKind::SideQuestion { message_id } = kind {
                        if self
                            .aside
                            .pending
                            .as_ref()
                            .is_none_or(|q| q.message_id != message_id)
                        {
                            return;
                        }
                        self.aside.pending = None;
                    }
                    self.aside.error = Some(message);
                    self.aside.unread = !self.aside.badge().open;
                    self.aside_list.redraw(cx);
                    self.composer_list.redraw(cx);
                }
            }
            ActionKind::RerunProviderJob => match result {
                Ok(body) => {
                    if let Some(message) = error_text(get(&body, "error")) {
                        self.show_failure(cx, message);
                    } else {
                        ui.toast(t("jobHistory.requested"), false);
                    }
                }
                Err(error) => self.show_failure(cx, error.message),
            },
            ActionKind::StopProviderTask { token } => {
                let failure = match result {
                    Ok(body) => error_text(get(&body, "error")),
                    Err(error) => Some(error.message),
                };
                if let Some(message) = failure {
                    self.requested_task_stops.remove(&token);
                    self.show_failure(cx, message);
                }
                self.redraw_modal(cx);
            }
            ActionKind::Permission { key } => {
                let state = self.row_state(&format!("perm:{key}"));
                let mut state = state.borrow_mut();
                if let Some(card) = state.permission.as_mut()
                    && (card.pending || (result.is_err() && !card.failed))
                {
                    card.pending = false;
                    card.failed |= result.is_err();
                    state.invalidate();
                }
            }
            ActionKind::Rename | ActionKind::Detach | ActionKind::AcknowledgeProviderJob => {
                match result {
                    Ok(_) => {
                        self.with_session(cx, ui, |s, io| s.reload(io));
                    }
                    Err(e) => self.show_failure(cx, e.message),
                }
            }
            ActionKind::Refresh => match result {
                Ok(_) => {
                    if !self.snap.as_ref().is_some_and(|s| s.archived) {
                        ui.toast(t("workspace.tabs.toasts.reloadedAgent"), false);
                    }
                    self.with_session(cx, ui, |s, io| s.reload(io));
                }
                Err(e) => self.show_failure(cx, e.message),
            },
            ActionKind::Unarchive => {
                self.unarchiving = false;
                match result {
                    Ok(_) => {
                        self.unarchive_error = None;
                        self.with_session(cx, ui, |s, io| s.reload(io));
                    }
                    Err(e) => self.unarchive_error = Some(e.message),
                }
            }
            ActionKind::Archive | ActionKind::Delete => {
                self.archiving = false;
                match result {
                    Ok(_) => {
                        if let Some(target) = &self.target {
                            ui.push(UiEffect::CloseTab {
                                tab_key: target.tab_key.clone(),
                            });
                        }
                    }
                    Err(e) => self.show_failure(cx, e.message),
                }
            }
            ActionKind::Fork => {
                let Some(pending) = self.pending_fork.take() else {
                    return;
                };
                if let Some(row) = pending.row
                    && let Some(state) = self.row_states.get(&row)
                {
                    let mut state = state.borrow_mut();
                    state.menu_busy.retain(|k| !k.starts_with("fork:"));
                    state.invalidate();
                }
                match result {
                    Ok(mut body) if !get(&body, "attachment").is_null() => {
                        let Some(chat) = &self.target else { return };
                        let draft_id = bridge::seed_fork_draft(
                            &chat.host_id,
                            &chat.workspace_id,
                            pending.config,
                            body["attachment"].take(),
                        );
                        ui.push(UiEffect::OpenDraft {
                            host_id: chat.host_id.clone(),
                            workspace_id: chat.workspace_id.clone(),
                            cwd: chat.cwd().to_owned(),
                            draft_id,
                            title: t("agentPanel.conversation.forkTitle"),
                            data: json!({}),
                        });
                    }
                    Ok(_) => self.show_failure(cx, t("message.actions.forkFailed")),
                    Err(e) => self.show_failure(cx, e.message),
                }
            }
            ActionKind::Rewind { mode, text } => {
                for state in self.row_states.values() {
                    let mut state = state.borrow_mut();
                    if state.menu_busy.remove("rewind") {
                        state.invalidate();
                    }
                }
                match result {
                    Ok(_) if mode != "files" => {
                        self.with_session(cx, ui, |s, io| s.refresh_tail(io));
                        if let Some(chat) = self.target.clone() {
                            bridge::restore_text_if_empty(
                                cx,
                                &chat.host_id,
                                &chat.workspace_id,
                                &chat.agent_id,
                                &text,
                            );
                        }
                        self.jump_to_latest(cx);
                    }
                    Ok(_) => {}
                    Err(e) => self.show_failure(cx, e.message),
                }
            }
            ActionKind::ListPrompts { request } => {
                if let Ok(mut body) = result
                    && request == self.prompts_request
                    && body["epoch"].as_str() == self.snap.as_ref().and_then(|s| s.epoch.as_deref())
                {
                    self.rail.prompts = body
                        .get_mut("prompts")
                        .and_then(Value::as_array_mut)
                        .map(std::mem::take)
                        .unwrap_or_default();
                }
            }
            ActionKind::OutlineMenu => match result {
                Ok(body) => {
                    let prompts = list(get(&body, "prompts")).to_vec();
                    if prompts.is_empty() {
                        return;
                    }
                    let entries = prompts
                        .iter()
                        .map(|p| {
                            let seq = int_of(get(p, "seq"));
                            MenuItem::new(seq.to_string(), str_of(get(p, "preview")))
                                .checked(Some(seq) == self.active_prompt)
                                .entry()
                        })
                        .collect();
                    let anchor = Rect {
                        pos: self.stream_rect.pos
                            + dvec2(self.stream_rect.size.x * 0.5 - 160.0, 8.0),
                        size: dvec2(320.0, 1.0),
                    };
                    let id = overlay::open_menu_with(
                        ui,
                        anchor,
                        Some(t("settings.appearance.chatOutline.title")),
                        entries,
                        MenuOptions {
                            width: 320.0,
                            ..Default::default()
                        },
                    );
                    self.asks.insert(id, Ask::Outline);
                }
                Err(e) => self.show_failure(cx, e.message),
            },
            ActionKind::Search { token } => {
                let selected = self.find.selected_row;
                let (epoch, rows) = self
                    .snap
                    .as_ref()
                    .map(|s| (s.epoch.as_deref(), s.timeline.as_slice()))
                    .unwrap_or_default();
                if self
                    .find
                    .on_search(token, result.map_err(|e| e.message), epoch, rows)
                {
                    self.find_request = None;
                    self.pump_find_requests(cx, ui);
                    if self.visible && self.find_open {
                        self.redraw_chrome_part(cx, FIND);
                        if selected != self.find.selected_row {
                            self.redraw_timeline(cx);
                        }
                    }
                }
            }
            ActionKind::ClearAttention => {}
            ActionKind::ArchiveSubagent { key } => {
                if let Err(e) = result {
                    self.pending_removal.remove(&key);
                    self.subagent_cache = None;
                    self.redraw_timeline(cx);
                    self.redraw_chrome_part(cx, TRACKS);
                    self.redraw_modal(cx);
                    self.show_failure(cx, e.message);
                }
                self.model_sig = None;
            }
            ActionKind::DetachSubagent { host_id, agent_id } => match result {
                Ok(_) => ui.push(UiEffect::OpenSession { host_id, agent_id }),
                Err(e) => self.show_failure(cx, e.message),
            },
            ActionKind::DeleteFinished { key } => {
                match result {
                    Ok(_) => {
                        self.pending_removal.insert(key);
                        self.subagent_cache = None;
                    }
                    Err(_) => self.delete_run.failed += 1,
                }
                self.delete_run.in_flight = false;
                self.delete_run.completed += 1;
                self.delete_next(cx, ui);
            }
            ActionKind::DeleteProviderSubagents { ids } => {
                let failed = match &result {
                    Ok(body) => {
                        let deleted: Vec<String> = list(get(body, "deleted"))
                            .iter()
                            .map(|id| str_of(id).to_owned())
                            .collect();
                        self.with_session(cx, ui, |s, _| s.drop_subagents(&deleted));
                        // Running (it started again) and unknown (already gone)
                        // children are not failures; unreadable storage is.
                        list(get(body, "skipped"))
                            .iter()
                            .filter(|s| get(s, "reason") == "unavailable")
                            .count()
                    }
                    Err(_) => ids.len(),
                };
                self.delete_run.provider_pending = false;
                self.delete_run.failed += failed;
                self.delete_run.completed += ids.len();
                self.delete_next(cx, ui);
            }
            ActionKind::LookupFile {
                token,
                target,
                intent,
            } => {
                let root = self
                    .target
                    .as_ref()
                    .map(|t| t.cwd().to_owned())
                    .unwrap_or_default();
                let found = result
                    .ok()
                    .filter(|r| get(r, "error").is_null() || str_of(get(r, "error")).is_empty())
                    .and_then(|r| {
                        let entry = list(get(&r, "entries"))
                            .iter()
                            .find(|e| get(e, "kind") == "file")?
                            .clone();
                        let base = root.replace('\\', "/");
                        let base = base.trim_end_matches('/');
                        let child = str_of(get(&entry, "path")).replace('\\', "/");
                        let child = child.trim_start_matches('/');
                        Some(if base.is_empty() {
                            child.to_owned()
                        } else {
                            format!("{base}/{child}")
                        })
                    });
                match found {
                    Some(path) => {
                        self.open_inline_path(cx, ui, target.with_path(path), intent);
                    }
                    None => {
                        self.show_failure(cx, ta("common.errors.noFileFound", &[("token", &token)]))
                    }
                }
            }
            ActionKind::ProbeFolder {
                generation,
                target,
                intent,
            } => {
                if OPEN_GENERATION.with(Cell::get) != generation {
                    return;
                }
                let file = &target.path;
                let directory = matches!(&result, Ok(r) if get(r, "error").is_null() && !get(r, "directory").is_null());
                if directory {
                    self.finish_open(ui, None, file, None, None, intent);
                } else {
                    self.finish_open(
                        ui,
                        Some(file),
                        "",
                        target.line_start,
                        target.line_end,
                        intent,
                    );
                }
            }
        }
    }

    fn on_reveal(&mut self, cx: &mut Cx, ui: &mut UiContext, purpose: RevealFor, ok: bool) {
        match purpose {
            RevealFor::Find(find_token) => {
                let (epoch, rows) = self
                    .target
                    .as_ref()
                    .and_then(|target| {
                        with_store(|store| {
                            store
                                .sessions
                                .get(&target.key())
                                .map(|s| (s.epoch.clone(), s.timeline.clone()))
                        })
                    })
                    .unwrap_or_default();
                self.find.on_load(find_token, ok, epoch.as_deref(), &rows);
                self.pump_find(cx, ui);
            }
            RevealFor::Prompt(seq) => {
                if ok {
                    // The rows arrive with this frame's model rebuild.
                    self.model_sig = None;
                    if self.visible {
                        let look = self.look(self.content_rect.size.x);
                        let (_, track_height) = self.track_layout(cx, look);
                        self.rebuild_items(look, track_height);
                        self.finish_prompt_jump(cx, seq);
                    } else {
                        let row = self.target.as_ref().and_then(|target| {
                            with_store(|store| {
                                store.sessions.get(&target.key()).and_then(|session| {
                                    session
                                        .timeline
                                        .iter()
                                        .find(|r| {
                                            get(get(r, "item"), "type") == "user_message"
                                                && int_of(get(r, "seqStart")) <= seq
                                                && int_or(
                                                    get(r, "seqEnd"),
                                                    int_of(get(r, "seqStart")),
                                                ) >= seq
                                        })
                                        .map(|r| int_of(get(r, "seqStart")))
                                })
                            })
                        });
                        if let Some(row) = row {
                            self.pending_jump = Some((row, 0.0, false));
                        }
                    }
                } else {
                    self.show_failure(cx, t("agentStream.historyLoadFailed"));
                }
            }
        }
    }

    /// Overlay answers (menus, confirms, prompts) for this panel.
    fn on_overlay(&mut self, cx: &mut Cx, ui: &mut UiContext, id: u64, args: &Value) {
        let Some(ask) = self.asks.remove(&id) else {
            return;
        };
        let cancelled = is_true(get(args, "cancelled"));
        match ask {
            Ask::Context(menu) => {
                if cancelled {
                    return;
                }
                match menu.select(ui, str_of(get(args, "value"))) {
                    Some(Picked::Open(destination)) => {
                        self.open_link(cx, ui, destination, FileLinkIntent::Internal);
                    }
                    Some(Picked::Ask(text)) if self.aside_available() => {
                        // Text picked from the conversation starts its own topic.
                        self.aside.quote = Some(text);
                        self.aside.new_topic = true;
                        self.aside.follow();
                        self.open_aside(cx, true);
                    }
                    Some(Picked::Ask(_)) | None => {}
                }
            }
            Ask::Rename => {
                if cancelled {
                    return;
                }
                let Some(name) = get(args, "text").as_str() else {
                    return;
                };
                let name = name.trim();
                if name.is_empty() || name.chars().count() > 200 {
                    self.show_failure(cx, t("agentPanel.conversation.titleLength"));
                    return;
                }
                let name = name.to_owned();
                self.with_session(cx, ui, |s, io| {
                    s.action(
                        io,
                        ActionKind::Rename,
                        "update_agent_request",
                        "update_agent_response",
                        json!({"name": name}),
                    )
                });
            }
            Ask::Confirm(action) => {
                if !is_true(get(args, "confirmed")) {
                    return;
                }
                if action == "archive" {
                    // The archiving overlay covers the panel until the tab closes.
                    self.archiving = true;
                    self.redraw_chrome_part(cx, ARCHIVING);
                    self.with_session(cx, ui, |s, io| {
                        s.action(
                            io,
                            ActionKind::Archive,
                            "archive_agent_request",
                            "agent_archived",
                            json!({}),
                        )
                    });
                } else {
                    self.with_session(cx, ui, |s, io| {
                        s.action(
                            io,
                            ActionKind::Delete,
                            "delete_agent_request",
                            "agent_deleted",
                            json!({}),
                        )
                    });
                }
            }
            Ask::ArchiveSubagent(row) => {
                if !is_true(get(args, "confirmed")) {
                    return;
                }
                let key = format!("{}:{}", row.server_id, row.id);
                self.pending_removal.insert(key.clone());
                self.subagent_cache = None;
                self.model_sig = None;
                self.redraw_timeline(cx);
                self.redraw_chrome_part(cx, TRACKS);
                self.redraw_modal(cx);
                let fields = json!({"agentId": row.id});
                self.with_session(cx, ui, |s, io| {
                    s.request_on_host(
                        io,
                        &row.server_id,
                        ActionKind::ArchiveSubagent { key },
                        "archive_agent_request",
                        "agent_archived",
                        fields,
                    )
                });
            }
            Ask::RerunJob {
                target,
                job,
                command,
                persistence,
            } => {
                if !is_true(get(args, "confirmed")) {
                    return;
                }
                if self.target.as_ref() != Some(&target)
                    || !self.can_rerun_job()
                    || self
                        .background_job(&job)
                        .and_then(|job| task_controls::rerunnable(job, target.cwd()))
                        != Some(command.as_str())
                {
                    self.show_failure(cx, t("jobHistory.changed"));
                    return;
                }
                self.with_session(cx, ui, |s, io| {
                    s.action(
                        io, ActionKind::RerunProviderJob,
                        "send_agent_message_request", "send_agent_message_response",
                        json!({"text":format!("/bash {command}"),"messageId":uuid::Uuid::new_v4().to_string(),
                            "unarchive":false,"expectedPersistence":persistence,"activeTurnBehavior":"steer"}),
                    )
                });
            }
            Ask::DeleteFinished => {
                if is_true(get(args, "confirmed")) {
                    self.delete_finished(cx, ui);
                }
            }
            Ask::DetachSubagent(row) => {
                if !is_true(get(args, "confirmed")) {
                    return;
                }
                let child_connected = host_row(&ui.state, &row.server_id)
                    .is_some_and(|h| get(h, "status") == "connected");
                if !child_connected {
                    self.show_failure(cx, t("workspaceSetup.errors.hostDisconnected"));
                    return;
                }
                let agent_id = row.id.clone();
                let kind = ActionKind::DetachSubagent {
                    host_id: row.server_id.clone(),
                    agent_id: agent_id.clone(),
                };
                self.with_session(cx, ui, |s, io| {
                    s.request_on_host(
                        io,
                        &row.server_id,
                        kind,
                        "agent.detach.request",
                        "agent.detach.response",
                        json!({"agentId": agent_id}),
                    )
                });
            }
            Ask::Rewind { row, entry } => {
                self.redraw_timeline(cx);
                if let Some(state) = self.row_states.get(&row) {
                    let mut state = state.borrow_mut();
                    if state.menu_open.remove("rewind") {
                        state.invalidate();
                    }
                }
                if !cancelled && let Some(mode) = get(args, "value").as_str().map(str::to_owned) {
                    let item = get(&entry, "item");
                    let text = str_of(get(item, "text")).to_owned();
                    let message = get(item, "messageId").clone();
                    let sent = self
                        .with_session(cx, ui, |s, io| {
                            s.action(
                                io,
                                ActionKind::Rewind {
                                    mode: mode.clone(),
                                    text,
                                },
                                "agent.rewind.request",
                                "agent.rewind.response",
                                json!({"messageId": message, "mode": mode}),
                            )
                        })
                        .is_some();
                    // Only a sent request completes and clears busy.
                    if sent && let Some(state) = self.row_states.get(&row) {
                        let mut state = state.borrow_mut();
                        if state.menu_busy.insert("rewind".into()) {
                            state.invalidate();
                        }
                    }
                }
            }
            Ask::ForkAt {
                row,
                target,
                boundary,
            } => {
                if let Some(state) = self.row_states.get(&row) {
                    let mut state = state.borrow_mut();
                    if state.menu_open.remove(&format!("fork:{row}")) {
                        state.invalidate();
                    }
                }
                self.redraw_timeline(cx);
                if !cancelled {
                    match str_of(get(args, "value")) {
                        "fork" => self.fork(cx, ui, boundary, Some((&row, true))),
                        "handoff" => ui.push(UiEffect::RunCommand {
                            action: "session.handoff_at_cursor".into(),
                            args: json!({"target": target.to_json(), "boundary": boundary}),
                        }),
                        _ => {}
                    }
                }
            }
            Ask::Outline => {
                if let Some(seq) = get(args, "value")
                    .as_str()
                    .and_then(|v| v.parse::<i64>().ok())
                {
                    self.jump_to_prompt(cx, ui, seq);
                }
            }
        }
    }

    // ── row and chrome taps ─────────────────────────────────────────────

    fn on_row_event(&mut self, cx: &mut Cx, ui: &mut UiContext, event: ChatRowEvent) {
        let row = event.row;
        match event.kind {
            RowEventKind::SelectionScroll { index, delta } => {
                // The portal supplied this index when it bound the gesture
                // owner. A recycled slot must not move its replacement.
                if !self.input_is_modal()
                    && self.items.get(index).is_some_and(|item| item.id == row)
                    && self
                        .row_states
                        .get(&row)
                        .is_some_and(|state| state.borrow().selection.is_some())
                {
                    if delta != 0.0 {
                        self.reader_scrolled = true;
                        self.at_bottom = false;
                        self.detach();
                        // The jump button follows the laid-out position, like a list scroll.
                        self.redraw_chrome_part(cx, JUMP);
                    }
                    self.list.as_portal_list().scroll_selection(cx, delta);
                }
            }
            RowEventKind::Wheel { delta } => {
                if !self.input_is_modal() && delta != 0.0 {
                    self.reader_scrolled = true;
                    self.at_bottom = false;
                    self.detach();
                    self.list.as_portal_list().scroll_selection(cx, delta);
                    self.redraw_chrome_part(cx, JUMP);
                }
            }
            RowEventKind::RevealTop => {
                self.reveal_top = Some(row);
            }
            RowEventKind::Answer { key, dismiss } => {
                let Some(snap) = &self.snap else { return };
                let Some((_, request)) = snap.permissions.iter().find(|(k, _)| *k == key).cloned()
                else {
                    return;
                };
                let Some(qs) = permission::questions(&request) else {
                    return;
                };
                let state = self
                    .row_state(&row)
                    .borrow()
                    .permission
                    .clone()
                    .unwrap_or_default();
                let response = permission::question_response(&request, &qs, &state, dismiss);
                self.respond_permission(
                    cx,
                    ui,
                    &key,
                    if dismiss { "dismiss" } else { "submit" },
                    response,
                );
            }
            RowEventKind::ContextMenu {
                at,
                link,
                selection,
            } => {
                let Some(chat) = self.target.as_ref().filter(|_| self.visible) else {
                    return;
                };
                let menu = match link {
                    Some(link) => ContextMenu::link(link, chat.cwd()),
                    None => ContextMenu::text(
                        selection,
                        self.entry_of(&row),
                        self.aside_available(),
                        chat.cwd.as_deref(),
                    ),
                };
                if let Some(menu) = menu {
                    let id = menu.show(ui, at);
                    self.asks.insert(id, Ask::Context(menu));
                }
                return;
            }
            RowEventKind::Tap {
                target,
                rect,
                intent,
            } => match target {
                HitTarget::Link { .. } | HitTarget::OpenFile(_) => {
                    let Some(chat) = &self.target else { return };
                    self.open_link(
                        cx,
                        ui,
                        context_menu::destination(&target, chat.cwd()),
                        intent,
                    );
                }
                HitTarget::Image { key } => {
                    self.open_lightbox(
                        ui,
                        LightboxSource::Assistant {
                            url: key,
                            row,
                            sheet_kind: None,
                        },
                    );
                }
                HitTarget::UserImage { index } => {
                    if let Some(entry) = self.entry_of(&row)
                        && LightboxSource::user_image(&entry, index).is_some()
                    {
                        self.open_lightbox(
                            ui,
                            LightboxSource::User {
                                entry,
                                index,
                                texture: None,
                            },
                        );
                    }
                }
                HitTarget::FoldTurn(key) => self.toggle_turn(cx, key),
                HitTarget::RetryToolDetail(token) => self.retry_tool(cx, token),
                HitTarget::OpenSheet(sheet) => {
                    let side = sheet.strip_prefix("aside:");
                    if let Some(call) = side
                        && self.aside_available()
                    {
                        self.aside.reveal = Some(call.to_owned());
                        self.open_aside(cx, false);
                    } else {
                        // Without the thread (an archived agent), a side answer opens as a detail.
                        let kind = match side {
                            // A grouped marker must expose the earlier answers too.
                            Some(call)
                                if self.items.iter().filter_map(RowItem::stream_row).any(|r| {
                                    r.group.is_some() && r.entry["item"]["callId"] == call
                                }) =>
                            {
                                "group"
                            }
                            Some(_) => "tool",
                            None => sheet
                                .split_once(':')
                                .map_or(sheet.as_str(), |(kind, _)| kind),
                        };
                        self.modal = Some(Modal::Sheet {
                            row: row.clone(),
                            kind: kind.to_owned(),
                        });
                        self.detail_motion.set_open(cx, true);
                        self.modal_state = RowState::default();
                    }
                }
                HitTarget::RewindMenu => {
                    let Some(entry) = self.entry_of(&row) else {
                        return;
                    };
                    let capabilities = self
                        .snap
                        .as_ref()
                        .map(|s| get(&s.agent, "capabilities").clone())
                        .unwrap_or_default();
                    let mut entries = vec![MenuEntry::Label(t("rewind.warning"))];
                    for mode in rows::rewind_modes(&capabilities) {
                        let icon = match mode {
                            "conversation" => "message-square",
                            "files" => "file-text",
                            _ => "layers",
                        };
                        entries.push(
                            MenuItem::new(mode, t(&format!("rewind.actions.{mode}")))
                                .icon(icon)
                                .entry(),
                        );
                    }
                    if let Some(state) = self.row_states.get(&row) {
                        let mut state = state.borrow_mut();
                        if state.menu_open.insert("rewind".into()) {
                            state.invalidate();
                        }
                    }
                    let id = overlay::open_menu_with(
                        ui,
                        rect,
                        None,
                        entries,
                        MenuOptions {
                            align_end: true,
                            ..Default::default()
                        },
                    );
                    self.asks.insert(id, Ask::Rewind { row, entry });
                }
                HitTarget::ForkMenu { completed } => {
                    if !completed {
                        self.fork(cx, ui, json!({}), Some((&row, false)));
                        return;
                    }
                    let (Some(entry), Some(chat)) = (self.entry_of(&row), self.target.as_ref())
                    else {
                        return;
                    };
                    let boundary = self.fork_boundary(&entry);
                    if boundary.get("boundaryCursor").is_none()
                        && boundary.get("boundaryMessageId").is_none()
                    {
                        return;
                    }
                    if !self.feature("agentStructuredHandoff") {
                        self.fork(cx, ui, boundary, Some((&row, true)));
                        return;
                    }
                    let target = PanelTarget::agent(
                        &chat.host_id,
                        &chat.workspace_id,
                        chat.cwd(),
                        &chat.agent_id,
                        chat.title.as_deref().unwrap_or(""),
                    );
                    if let Some(state) = self.row_states.get(&row) {
                        let mut state = state.borrow_mut();
                        if state.menu_open.insert(format!("fork:{row}")) {
                            state.invalidate();
                        }
                    }
                    let id = overlay::open_menu_with(
                        ui,
                        rect,
                        None,
                        vec![
                            MenuItem::new("fork", t("agentPanel.menu.fork"))
                                .icon("split")
                                .entry(),
                            MenuItem::new("handoff", t("handoff.fromHere"))
                                .icon("arrow-right")
                                .entry(),
                        ],
                        MenuOptions {
                            align_end: true,
                            ..Default::default()
                        },
                    );
                    self.asks.insert(
                        id,
                        Ask::ForkAt {
                            row,
                            target,
                            boundary,
                        },
                    );
                }
                HitTarget::OpenPlan { key, path } => {
                    let Some(snap) = &self.snap else { return };
                    // A queued tap must not open a withdrawn or replaced plan. This
                    // is a literal host path, not a Markdown link or a local reveal.
                    if snap.permissions.iter().any(|(k, request)| {
                        *k == key && permission::plan_file_path(request) == Some(path.as_str())
                    }) {
                        self.finish_open(ui, Some(&path), "", None, None, FileLinkIntent::Internal);
                    }
                    return;
                }
                HitTarget::PermissionAction { key, action } => {
                    let Some(snap) = &self.snap else { return };
                    let Some((_, request)) =
                        snap.permissions.iter().find(|(k, _)| *k == key).cloned()
                    else {
                        return;
                    };
                    if action == permission::OPEN_ELICITATION_URL
                        && permission::is_elicitation(&request)
                    {
                        if let Some(url) = permission::elicitation_url(&request) {
                            ui.push(UiEffect::OpenExternal { url });
                        }
                        return;
                    }
                    let Some(choice) = permission::actions(&request)
                        .into_iter()
                        .find(|a| str_of(get(a, "id")) == action)
                    else {
                        return;
                    };
                    let response = permission::action_response(&choice);
                    self.respond_permission(cx, ui, &key, &action, response);
                }
                _ => {}
            },
        }
        self.redraw_timeline(cx);
        self.redraw_modal(cx);
    }

    fn on_chrome_tap(&mut self, cx: &mut Cx, ui: &mut UiContext, id: &str) {
        match id {
            "retry-sync" => {
                self.with_session(cx, ui, |s, io| s.retry_sync(io));
            }
            "retry-preparation" => {
                self.with_session(cx, ui, |s, io| s.retry_preparation(io));
            }
            "retry-child" => {
                self.with_session(cx, ui, |s, io| s.retry_child_refresh(io));
            }
            "unarchive" => {
                self.unarchiving = true;
                self.unarchive_error = None;
                self.with_session(cx, ui, |s, io| {
                    s.action(
                        io,
                        ActionKind::Unarchive,
                        "refresh_agent_request",
                        "status",
                        json!({}),
                    )
                });
            }
            "jump-latest" => self.jump_to_latest(cx),
            "jump-approval" => self.reveal_attention(cx),
            "retry-connection" => {
                if let Some(target) = &self.target {
                    ui.core.refresh_host(&target.host_id);
                }
            }
            "track:background" => self.open_track(cx, ui, TrackPanel::Background),
            task_controls::MORE => {
                self.show_all_jobs = true;
                self.redraw_modal(cx);
            }
            "track:tasks" => self.open_track(cx, ui, TrackPanel::Tasks),
            "track:subagents" => self.open_track(cx, ui, TrackPanel::Subagents),
            "subagents-more" => {
                self.subagent_limit += tracks::SUBAGENT_BATCH;
                self.redraw_modal(cx);
            }
            "track-close" => self.close_modal(cx, ui),
            "delete-finished" => self.ask_delete_finished(ui),
            "find:next" => {
                let (epoch, rows) = self
                    .snap
                    .as_ref()
                    .map(|s| (s.epoch.clone(), s.timeline.clone()))
                    .unwrap_or_default();
                self.find.next(epoch.as_deref(), &rows);
                self.pump_find(cx, ui);
            }
            "find:previous" => {
                let (epoch, rows) = self
                    .snap
                    .as_ref()
                    .map(|s| (s.epoch.clone(), s.timeline.clone()))
                    .unwrap_or_default();
                self.find.previous(epoch.as_deref(), &rows);
                self.pump_find(cx, ui);
            }
            "find:close" => self.close_find(cx, ui),
            "find:retry" => {
                self.cancel_find_work(cx);
                self.find.retry();
                self.pump_find(cx, ui);
            }
            "sheet:close" | "lightbox:close" | "scrim" => self.close_modal(cx, ui),
            "sheet:open-tab" => {
                if let Some(Modal::Subagent { tab, .. }) = &self.modal {
                    let tab = tab.clone();
                    self.dismiss_modal(cx);
                    ui.push(UiEffect::OpenTab {
                        target: tab,
                        placement: TabPlacement::Main,
                    });
                }
            }
            "lightbox:save" => self.export_lightbox(ui, ExportMode::Save),
            #[cfg(not(target_arch = "wasm32"))]
            "lightbox:share" => self.export_lightbox(ui, ExportMode::Share),
            "lightbox:zoom-in" | "lightbox:zoom-out" | "lightbox:reset" => {
                if let Some(Modal::Lightbox { view, .. }) = &mut self.modal {
                    match id {
                        "lightbox:zoom-in" => view.zoom(1.5, None),
                        "lightbox:zoom-out" => view.zoom(1.0 / 1.5, None),
                        _ => view.reset(),
                    }
                }
            }
            other => {
                if let Some(toast) = other.strip_prefix("toast:") {
                    self.dismiss_toast(cx, ui, toast);
                } else if let Some(id) = other.strip_prefix(task_controls::INSPECT) {
                    if self.background_job(id).is_some() {
                        self.selected_job =
                            (self.selected_job.as_deref() != Some(id)).then(|| id.to_owned());
                        self.redraw_modal(cx);
                    }
                } else if let Some(id) = other.strip_prefix(task_controls::COPY) {
                    if let Some(output) = self.background_job(id).and_then(task_controls::output) {
                        cx.copy_to_clipboard(output);
                    }
                } else if let Some(id) = other.strip_prefix(task_controls::ACK) {
                    if self.can_acknowledge_job()
                        && self
                            .background_job(id)
                            .is_some_and(task_controls::unreviewed)
                    {
                        self.with_session(cx, ui, |s, io| {
                            s.action(
                                io,
                                ActionKind::AcknowledgeProviderJob,
                                "update_agent_request",
                                "update_agent_response",
                                json!({"acknowledgeBackgroundJob":id}),
                            )
                        });
                    }
                } else if let Some(id) = other.strip_prefix(task_controls::RERUN) {
                    self.ask_rerun_job(cx, ui, id);
                } else if let Some(id) = other.strip_prefix(task_controls::CONTEXT) {
                    if let Some(job) = self.background_job(id) {
                        if let Some(row) = job["toolCallId"]
                            .as_str()
                            .and_then(|call| self.job_context(call))
                            .map(str::to_owned)
                        {
                            self.close_modal(cx, ui);
                            self.scroll_to_row(cx, &row, 0.0);
                        } else if let Some(cwd) = job["rerunCwd"]
                            .as_str()
                            .filter(|cwd| {
                                self.target
                                    .as_ref()
                                    .is_some_and(|target| target.cwd() == *cwd)
                            })
                            .map(str::to_owned)
                        {
                            self.close_modal(cx, ui);
                            self.finish_open(ui, None, &cwd, None, None, FileLinkIntent::Internal);
                        }
                    }
                } else if let Some(token) = other.strip_prefix(task_controls::HIT_PREFIX) {
                    self.stop_provider_task(cx, ui, token);
                } else if let Some(key) = other.strip_prefix("subagent-open:") {
                    if let Some(row) = self.subagent_rows().iter().find(|r| r.key() == key) {
                        if !self.opens_in_sheet(ui, row) {
                            self.close_modal(cx, ui);
                        } else {
                            self.end_track_input(cx);
                            self.modal = None;
                        }
                        self.open_subagent(cx, ui, row);
                    }
                } else if let Some(key) = other.strip_prefix("subagent-archive:") {
                    if let Some(row) = self.subagent_rows().iter().find(|r| r.key() == key) {
                        self.ask_archive_subagent(ui, row.clone());
                    }
                } else if let Some(key) = other.strip_prefix("subagent-detach:")
                    && let Some(row) = self.subagent_rows().iter().find(|r| r.key() == key)
                {
                    self.ask_detach_subagent(ui, row.clone());
                }
            }
        }
        self.redraw_modal(cx);
        if id == "unarchive" {
            self.redraw_chrome_part(cx, CALLOUTS);
        }
    }

    fn open_lightbox(&mut self, ui: &UiContext, source: LightboxSource) {
        let Some(target) = &self.target else {
            return;
        };
        let (export_available, file_route) = if MOBILE || cfg!(target_arch = "wasm32") {
            match source.original(target.cwd.as_deref()) {
                Some(Original::File { .. }) => {
                    let route = HostRoute::capture(ui, &target.host_id);
                    (route.is_some(), route)
                }
                Some(_) => (true, None),
                None => (false, None),
            }
        } else {
            (false, None)
        };
        self.clear_modal_surface();
        self.detail_motion = SheetMotion::default();
        if !matches!(
            source,
            LightboxSource::Assistant {
                sheet_kind: Some(_),
                ..
            }
        ) {
            self.modal_state = RowState::default();
        }
        self.modal = Some(Modal::Lightbox {
            source,
            epoch: self.snap.as_ref().and_then(|snap| snap.epoch.clone()),
            file_route,
            export_available,
            export: LightboxExport::default(),
            view: Box::default(),
        });
    }

    fn export_lightbox(&mut self, ui: &UiContext, mode: ExportMode) {
        let (
            Some(target),
            Some(Modal::Lightbox {
                source,
                export_available: true,
                file_route,
                export,
                ..
            }),
        ) = (&self.target, &mut self.modal)
        else {
            return;
        };
        if let Some(original) = source.original(target.cwd.as_deref()) {
            export.start(ui, file_route.as_ref(), mode, original);
        }
    }

    fn release_inactive_tracks(&mut self, cx: &mut Cx, active: TrackPanel) {
        for (panel, layer) in TRACKS_PANELS.into_iter().zip(&mut self.track_layers) {
            if panel != active
                && self
                    .track_motion
                    .pair
                    .is_none_or(|(a, b)| panel != a && panel != b)
                && let Some(mut outgoing) = layer.take()
            {
                outgoing.release_capture(cx);
            }
        }
    }

    fn open_track(&mut self, cx: &mut Cx, ui: &mut UiContext, panel: TrackPanel) {
        let compact = self.look(self.content_rect.size.x).compact;
        if !compact {
            match AnchoredPopover::toggle(
                &mut self.track_popover,
                cx,
                self.track_anchors[panel as usize],
            ) {
                Some(true) => {}
                Some(false) => {
                    self.close_track(cx);
                    return;
                }
                None => return,
            }
        }
        let same_layer = self.track_painted_panel == Some(panel);
        if panel == TrackPanel::Background {
            self.show_all_jobs = false;
            self.selected_job = None;
        } else if panel == TrackPanel::Subagents {
            self.subagent_limit = tracks::SUBAGENT_BATCH;
            self.modal_state.scroll_y.remove("track-panel:y");
        }
        self.track_motion.show(cx, panel, compact);
        self.release_inactive_tracks(cx, panel);
        self.track_hit_rect = None;
        self.modal = Some(Modal::Track(panel));
        if !same_layer {
            self.modal_state = RowState::default();
        }
        self.modal_pressed.cancel();
        self.bar_drag = None;
        self.modal_touch_scroll.reset();
        self.modal_horizontal_scroll.reset();
        self.redraw_modal(cx);
        self.redraw_chrome_part(cx, TRACKS);
        if panel == TrackPanel::Subagents {
            self.ensure_providers(cx, ui);
        }
    }

    fn ensure_providers(&mut self, _cx: &mut Cx, ui: &mut UiContext) {
        if self.providers_requested || self.providers_request.is_some() {
            return;
        }
        let Some(target) = self.target.as_ref() else {
            return;
        };
        self.providers_requested = true;
        self.providers_request = Some(crate::features::composer::service::with(|svc| {
            svc.request_providers(&ui.core, &target.host_id, target.cwd())
        }));
    }

    // ── attention ───────────────────────────────────────────────────────

    fn attention_state(&self, ui: &UiContext) -> attention::State {
        let id = self
            .target
            .as_ref()
            .filter(|t| !t.is_subagent())
            .map(|t| t.agent_id.clone());
        let own = self.snap.as_ref().map(|s| &*s.agent);
        let agent = self
            .host
            .agent_row
            .as_deref()
            .map(agent_of)
            .or(own)
            .unwrap_or(&Value::Null);
        attention::State {
            agent_id: id,
            connected: self.host.connected,
            requires_attention: is_true(get(agent, "requiresAttention")),
            attention_reason: optional(get(agent, "attentionReason")),
            screen_focused: self.focused,
            app_visible: ui.activity.app_active,
        }
    }

    fn sync_attention(&mut self, cx: &mut Cx, ui: &mut UiContext) {
        if self.target.as_ref().is_none_or(|t| t.sheet) {
            return;
        }
        let next = self.attention_state(ui);
        let focused = next.screen_focused;
        match &mut self.attention {
            None => self.attention = Some(AttentionClear::new(next)),
            Some(a) => a.update(next),
        }
        if self.attention_focused
            && !focused
            && let Some(a) = &mut self.attention
        {
            a.clear_on(attention::Trigger::AgentBlur);
        }
        self.attention_focused = focused;
        self.flush_attention(cx, ui);
    }

    fn flush_attention(&mut self, cx: &mut Cx, ui: &mut UiContext) {
        let cleared = self
            .attention
            .as_mut()
            .map(|a| std::mem::take(&mut a.cleared))
            .unwrap_or_default();
        for agent_id in cleared {
            // daemon-client clearAgentAttention; failures are ignored.
            self.with_session(cx, ui, |s, io| {
                s.host_request(
                    io,
                    ActionKind::ClearAttention,
                    "clear_agent_attention",
                    "clear_agent_attention_response",
                    json!({"agentId": agent_id}),
                )
            });
        }
    }

    // ── composer ────────────────────────────────────────────────────────

    fn composer_shown(&self) -> bool {
        let Some(target) = &self.target else {
            return false;
        };
        let archived = self.snap.as_ref().is_some_and(|s| s.archived);
        !target.is_subagent() && !target.sheet && !archived && !self.archiving
    }

    fn sync_composer(&mut self, cx: &mut Cx) {
        let Some(target) = &self.target else {
            return;
        };
        let composer = self.composer.as_composer_panel();
        if self.composer_target_dirty {
            composer.set_target(
                cx,
                bridge::target(
                    &target.host_id,
                    &target.workspace_id,
                    target.cwd(),
                    target.shown_id(),
                    target.is_subagent(),
                    &target.tab_key,
                    if target.sheet {
                        json!({"paneHost": "sheet"})
                    } else {
                        json!({})
                    },
                ),
            );
            self.composer_target_dirty = false;
            self.composer_sig = None;
        }
        if let Some(snap) = &self.snap {
            let sig = snap.composer_sig(self.host.managed_children_running);
            if self.composer_sig.as_ref() == Some(&sig) {
                return;
            }
            composer.set_agent(
                cx,
                bridge::snapshot(snap.agent.clone(), sig.busy, sig.authorized, sig.pending)
                    .with_reply_context(&snap.timeline),
            );
            self.composer_sig = Some(sig);
        }
    }
}

// ── side questions ──────────────────────────────────────────────────────
impl ChatPanel {
    /// The main agent can be asked beside its turn, from a pane with a composer.
    fn aside_available(&self) -> bool {
        self.composer_shown()
            && self.snap.as_ref().is_some_and(|snap| {
                is_true(get(
                    get(&snap.agent, "capabilities"),
                    "supportsSideQuestions",
                ))
            })
    }

    /// A narrow pane has no room for a column: the thread rises as a sheet.
    fn aside_as_sheet(&self) -> bool {
        self.pane_rect.size.x < aside::DOCK_MIN_PANE
    }

    /// The conversation's share of the pane beside a docked thread.
    fn main_rect(&self, pane: Rect) -> Rect {
        if self.aside.open && !self.aside.sheet {
            Rect {
                pos: pane.pos,
                size: dvec2(pane.size.x - aside::dock_width(pane.size.x), pane.size.y),
            }
        } else {
            pane
        }
    }

    /// Follows the session's side turns: the thread, its unread mark and the
    /// echo of a question sent from here.
    fn sync_aside(&mut self, cx: &mut Cx) {
        let Some(snap) = self.snap.clone() else {
            return;
        };
        if self.aside.absorbed == Some(snap.version) || !self.aside_available() {
            return;
        }
        self.aside.absorbed = Some(snap.version);
        let seen = self.aside.threads.absorb(&snap.timeline, snap.hydrated);
        let outcome = self
            .aside
            .pending
            .as_ref()
            .and_then(|q| q.outcome(&snap.timeline, &self.aside.threads));
        let submitted_here = outcome.is_some();
        if let Some(outcome) = outcome {
            let pending = self.aside.pending.take().unwrap();
            match outcome {
                Ok(()) => {
                    // Only an echo of this question can consume its draft. A
                    // new edit while the RPC was in flight belongs to the user.
                    if aside::compose(&self.aside_field.text(), self.aside.quote.as_deref())
                        == pending.text
                    {
                        self.aside_field.set_text(cx, "");
                        self.aside.has_text = false;
                        self.aside.quote = None;
                        self.aside.new_topic = false;
                    }
                }
                Err(error) => {
                    self.aside.error = Some(error);
                    self.aside.unread = !self.aside.badge().open;
                }
            }
        }
        if seen.started {
            self.aside.follow();
        }
        let watching = self.visible && self.aside.badge().open;
        if seen.started && !watching && !submitted_here {
            // A question typed as a command gets the same place as one asked here.
            let free = self.visible
                && self.pane_rect.size.x > 0.0
                && !self.modal_blocks()
                && !self.composer.as_composer_panel().captures_input();
            if free {
                self.open_aside(cx, false);
            } else {
                self.aside.unread = true;
            }
        } else if seen.finished && !watching {
            self.aside.unread = true;
        }
        if seen.changed || submitted_here {
            self.aside_list.redraw(cx);
            self.composer_list.redraw(cx);
        }
    }

    /// `focus`: the question field takes the keyboard.
    fn open_aside(&mut self, cx: &mut Cx, focus: bool) {
        if !self.aside_available() {
            return;
        }
        if !self.aside.open {
            let sheet = self.aside_as_sheet();
            if sheet {
                // One sheet at a time over a narrow pane.
                self.dismiss_modal(cx);
            }
            self.aside.open = true;
            self.aside.sheet = sheet;
            self.aside.motion = SheetMotion::default();
            self.aside.follow();
        }
        if self.aside.sheet && !self.aside.motion.open {
            self.aside.motion.set_open(cx, true);
        }
        self.aside.unread = false;
        self.aside.focus = focus;
        self.redraw_session(cx);
    }

    fn toggle_aside(&mut self, cx: &mut Cx, ui: &mut UiContext) {
        if self.aside.badge().open {
            self.close_aside(cx, ui);
        } else {
            // A sheet opened to read an answer keeps its room; a phone's keyboard
            // rises by itself for a first question only.
            let reading = self.aside.unread || self.aside.busy();
            let phone = self.painted_look.is_some_and(|look| look.typo.mobile);
            let started = !self.aside.threads.turns().is_empty();
            self.open_aside(
                cx,
                !(self.aside_as_sheet() && reading) && !(phone && started),
            );
        }
    }

    /// Closes the thread; its sheet first slides away.
    fn close_aside(&mut self, cx: &mut Cx, ui: &mut UiContext) {
        if !self.aside.open {
            return;
        }
        // Once hidden the field won't receive its KeyFocusLost action.
        ui.push(UiEffect::SetFocusScope {
            owner: self.aside_field.widget_uid(),
            scope: None,
        });
        if self.aside.sheet {
            self.aside.focus = false;
            self.aside_field.as_ptext_field().release_focus(cx);
            self.aside.pressed.cancel();
            self.aside_touch_scroll.reset();
            self.aside.bar_drag = None;
            self.aside.motion.set_open(cx, false);
            self.window_modal = None;
            self.area.redraw(cx);
            if self.aside.motion.is_moving() {
                return;
            }
        }
        self.close_aside_now(cx);
    }

    fn close_aside_now(&mut self, cx: &mut Cx) {
        if !self.aside.open {
            return;
        }
        if self.aside.sheet {
            self.aside_list.set_view_transform(cx, &Mat4::identity());
            self.window_modal = None;
        }
        self.aside.open = false;
        self.aside.motion = SheetMotion::default();
        self.aside.focus = false;
        self.aside.focused = false;
        self.aside.reveal = None;
        self.aside.field = None;
        self.aside.pressed.cancel();
        self.aside.bar_drag = None;
        self.aside.state.hover_hit = None;
        self.aside_touch_scroll.reset();
        self.aside_field.as_ptext_field().release_focus(cx);
        self.redraw_session(cx);
    }

    /// Retain the draft, reader's position and focus across pane resizes.
    fn reconcile_aside(&mut self, cx: &mut Cx, ui: &mut UiContext) {
        if !self.aside.open {
            return;
        }
        let sheet = self.aside_as_sheet();
        if !self.aside_available()
            || (sheet
                && !self.aside.sheet
                && (self.modal_blocks() || self.composer.as_composer_panel().captures_input()))
        {
            ui.push(UiEffect::SetFocusScope {
                owner: self.aside_field.widget_uid(),
                scope: None,
            });
            self.close_aside_now(cx);
        } else if self.aside.sheet != sheet {
            if !self.aside.badge().open {
                self.close_aside_now(cx);
                return;
            }
            self.aside.sheet = sheet;
            self.aside.motion = if sheet {
                SheetMotion::opened()
            } else {
                self.aside_list.set_view_transform(cx, &Mat4::identity());
                SheetMotion::default()
            };
            self.aside.pressed.cancel();
            self.aside_touch_scroll.reset();
            self.aside.bar_drag = None;
            self.aside.state.dragging_bar = None;
            self.aside.state.hover_hit = None;
            self.sync_window_modal(cx, ui);
            self.redraw_session(cx);
        }
    }

    fn send_side_command(
        &mut self,
        cx: &mut Cx,
        ui: &mut UiContext,
        kind: ActionKind,
        text: String,
    ) {
        let message_id = match kind {
            ActionKind::SideQuestion { message_id } => message_id,
            _ => uuid::Uuid::new_v4(),
        };
        self.with_session(cx, ui, |s, io| {
            s.action(
                io,
                kind,
                "send_agent_message_request",
                "send_agent_message_response",
                json!({"text": text, "messageId": message_id.to_string(),
                    "unarchive": false, "activeTurnBehavior": "steer"}),
            )
        });
    }

    fn ask_aside(&mut self, cx: &mut Cx, ui: &mut UiContext) {
        let typed = self.aside_field.text();
        let question = typed.trim();
        if question.is_empty()
            || self.aside.busy()
            || !self.aside_available()
            || !self.host.connected
        {
            return;
        }
        let text = aside::compose(question, self.aside.quote.as_deref());
        let topic = self.aside.topic().map(str::to_owned);
        let command = aside::command(topic.as_deref(), &text);
        let message_id = uuid::Uuid::new_v4();
        self.send_side_command(cx, ui, ActionKind::SideQuestion { message_id }, command);
        self.aside.pending = Some(aside::Pending {
            message_id,
            topic,
            text,
            floor: self.aside.threads.tail(),
        });
        self.aside.error = None;
        self.aside.follow();
        if MOBILE {
            self.aside_field.as_ptext_field().release_focus(cx);
        }
        self.aside_list.redraw(cx);
        self.composer_list.redraw(cx);
    }

    fn on_aside_tap(&mut self, cx: &mut Cx, ui: &mut UiContext, id: &str) {
        match id {
            "aside:close" | "aside:scrim" => self.close_aside(cx, ui),
            "aside:new" => {
                self.aside.new_topic = !self.aside.new_topic;
                self.aside.focus = true;
                self.aside.follow();
            }
            "aside:send" => self.ask_aside(cx, ui),
            "aside:quote-clear" => self.aside.quote = None,
            "aside:error-clear" => self.aside.error = None,
            _ => {
                if let Some(call) = id.strip_prefix("aside:stop:") {
                    self.send_side_command(
                        cx,
                        ui,
                        ActionKind::SideQuestionStop,
                        format!("/btw-stop {call}"),
                    );
                } else if let Some(call) = id.strip_prefix("aside:copy:") {
                    if let Some(turn) = self.aside.threads.find(call) {
                        cx.copy_html_to_clipboard(
                            turn.answer(),
                            &super::markdown::copy::document(
                                turn.answer(),
                                self.target
                                    .as_ref()
                                    .and_then(|target| target.cwd.as_deref()),
                            ),
                        );
                        self.aside
                            .state
                            .copied
                            .insert(id.to_owned(), std::time::Instant::now());
                    }
                } else if let Some(call) = id.strip_prefix("aside:forward:")
                    && let Some(turn) = self.aside.threads.find(call)
                {
                    // The operator reviews and sends it: nothing reaches the main turn unseen.
                    let text = aside::forward_text(turn.question(), turn.answer());
                    self.composer.as_composer_panel().insert_quote(cx, ui, text);
                    if self.aside.sheet {
                        self.close_aside(cx, ui);
                    }
                }
            }
        }
        self.aside_list.redraw(cx);
    }

    fn aside_hover(&mut self, cx: &mut Cx, abs: Option<DVec2>) {
        let target = abs.and_then(|abs| self.aside.hit(abs));
        let passive = matches!(
            &target,
            None | Some(HitTarget::ScrollY(_) | HitTarget::ScrollX(_))
        ) || matches!(&target, Some(HitTarget::Chrome(id)) if id == "aside:surface" || id == "aside:scrim");
        let key = target
            .filter(|_| !passive)
            .map(|target| super::chat_row::hover_key(&target));
        if self.aside.state.hover_hit != key {
            self.aside.state.hover_hit = key;
            self.aside_list.redraw(cx);
        }
        if abs.is_some() {
            cx.set_cursor(if passive {
                MouseCursor::Default
            } else {
                MouseCursor::Hand
            });
        }
    }

    /// The side thread's input; returns the control a tap activated.
    fn handle_aside(&mut self, cx: &mut Cx, event: &Event, scope: &mut Scope) -> Option<String> {
        // An outgoing sheet is paint only.
        if !self.aside.open || (self.aside.sheet && !self.aside.motion.open) {
            return None;
        }
        self.aside_field.handle_event(cx, event, scope);
        if let Event::Scroll(se) = event
            && self.aside.surface.contains(se.abs)
            && (self.aside.sheet || !cx.pointer_shielded(self.area, se.abs))
        {
            self.aside.pressed.cancel();
            self.aside_touch_scroll.reset();
            if self.aside.scroll(se.abs, se.scroll) {
                self.aside_list.redraw(cx);
            }
        }
        let bounds = self.aside.bounds;
        let field = self.aside.field;
        let hit = event.hits_with_test(cx, self.aside.area, |abs, _, _| {
            bounds.contains(abs) && !field.is_some_and(|field| field.contains(abs))
        });
        if self.aside.bar_drag.is_some() {
            self.aside_touch_scroll.reset();
        } else if let Some(delta) = self.aside_touch_scroll.handle_event(cx, event, &hit) {
            self.aside.pressed.cancel();
            let origin = self.aside_touch_scroll.origin();
            if self.aside.scroll(origin, dvec2(0.0, delta)) {
                self.aside_list.redraw(cx);
            } else {
                self.aside_touch_scroll.stop_at_edge();
            }
        }
        match hit {
            Hit::FingerHoverIn(e) | Hit::FingerHoverOver(e) => self.aside_hover(cx, Some(e.abs)),
            Hit::FingerHoverOut(_) => self.aside_hover(cx, None),
            Hit::FingerDown(e) => {
                if !e.device.is_primary_hit() {
                    self.aside.pressed.cancel();
                    return None;
                }
                let target = self.aside.hit(e.abs);
                let rel = self.aside.rel(e.abs);
                let drag = target.as_ref().and_then(|target| {
                    super::scrollbar::BarDrag::press(target, rel, &mut self.aside.state)
                });
                if drag.is_some() {
                    self.aside.bar_drag = drag;
                    self.aside.detach();
                    self.aside.pressed.cancel();
                    self.aside_list.redraw(cx);
                } else {
                    self.aside.pressed.press(target);
                }
            }
            Hit::FingerMove(e) => {
                let rel = self.aside.rel(e.abs);
                if let Some(drag) = self.aside.bar_drag.clone()
                    && drag.drag_to(rel, &mut self.aside.state)
                {
                    self.aside.detach();
                    self.aside_list.redraw(cx);
                }
            }
            Hit::FingerUp(e) => {
                if self.aside.bar_drag.take().is_some() {
                    self.aside.state.dragging_bar = None;
                    self.aside_list.redraw(cx);
                }
                let valid = e.is_over
                    && !e.has_long_press_occurred
                    && (!e.device.is_touch() || e.was_tap());
                let target = self.aside.hit(e.abs);
                let target = self.aside.pressed.release(target, valid)?;
                self.aside_list.redraw(cx);
                match target {
                    HitTarget::Chrome(id) if id != "aside:surface" => return Some(id),
                    HitTarget::Copy { key, text } => {
                        cx.copy_to_clipboard(&text);
                        self.aside
                            .state
                            .copied
                            .insert(key, std::time::Instant::now());
                    }
                    HitTarget::Toggle(key) => self.aside.state.toggle(&key),
                    HitTarget::MarkdownTab { key, index } => {
                        self.aside.state.select_markdown_tab(&key, index);
                    }
                    HitTarget::Link { .. } | HitTarget::OpenFile(_) => {
                        cx.action(ChatRowEvent {
                            panel: self.uid,
                            row: String::new(),
                            kind: RowEventKind::Tap {
                                target,
                                rect: Rect::default(),
                                intent: FileLinkIntent::from_pointer(
                                    e.modifiers,
                                    e.device.is_touch(),
                                ),
                            },
                        });
                    }
                    _ => {}
                }
            }
            _ => {}
        }
        None
    }

    /// Paints the thread and its field into the list that is open.
    fn paint_aside(
        &mut self,
        cx: &mut Cx2d,
        scope: &mut Scope,
        look: Look,
        bounds: Rect,
        mode: aside::Mode,
    ) {
        let target = self.target.clone().unwrap_or_default();
        let core = scope
            .data
            .get::<UiContext>()
            .map(|ui| ui.core.clone())
            .or_else(|| self.core.clone());
        let kit = match mode {
            aside::Mode::Sheet => &mut self.modal_kit,
            aside::Mode::Dock => &mut self.kit,
        };
        kit.begin_layer(cx);
        cx.add_aligned_rect_area(&mut self.aside.ink, bounds);
        let (painted, animating) = {
            let Aside {
                threads,
                canvas,
                state,
                pending,
                error,
                quote,
                reveal,
                new_topic,
                has_text,
                focused,
                ink,
                ..
            } = &mut self.aside;
            canvas.begin(bounds.pos);
            let mut d = Draw {
                kit,
                canvas,
                look,
                state,
                owner: None,
                now: now_seconds(),
                area: *ink,
                animating: false,
                indicators: None,
            };
            let mut view = aside::View {
                mode,
                threads: &*threads,
                pending: pending.is_some(),
                error: error.as_deref(),
                quote: quote.as_deref(),
                new_topic: *new_topic,
                can_send: *has_text && self.host.connected,
                focused: *focused,
                reveal: reveal.as_deref(),
                env: aside::Env {
                    core: core.as_ref(),
                    host_id: &target.host_id,
                    cwd: Some(target.cwd()).filter(|cwd| !cwd.is_empty()),
                },
            };
            let painted = aside::paint(cx, &mut d, bounds, &mut view);
            (painted, d.animating)
        };
        if painted.revealed {
            self.aside.reveal = None;
        }
        self.aside.surface = painted.surface;
        self.aside.field = Some(painted.field);
        let field = self.aside_field.as_ptext_field();
        field.set_placeholder(
            cx,
            &t(if self.aside.topic().is_some() {
                "sideQuestions.followUp"
            } else {
                "sideQuestions.placeholder"
            }),
        );
        let _ = self.aside_field.draw_walk(
            cx,
            scope,
            Walk {
                abs_pos: Some(painted.field.pos),
                margin: Margin::default(),
                width: Size::Fixed(painted.field.size.x),
                height: Size::Fixed(painted.field.size.y),
            },
        );
        if animating {
            crate::common::clock::register_every(
                cx,
                self.aside.ink,
                crate::common::clock::MOTION_PERIOD,
            );
        }
    }

    /// The docked thread beside the conversation, or its sheet over the pane.
    fn draw_aside(&mut self, cx: &mut Cx2d, scope: &mut Scope, look: Look, pane: Rect) {
        if !self.aside.open {
            self.aside_list.release(cx);
            return;
        }
        if self.aside.sheet {
            self.aside_overlay.begin_overlay_last(cx);
            cx.begin_pass_sized_turtle(Layout::flow_overlay());
            self.aside.bounds = pane;
            self.aside
                .motion
                .draw_scrim(cx, &mut self.track_scrim, pane);
            cx.add_aligned_rect_area(&mut self.aside.area, pane);
            if self.aside_list.begin(cx, Walk::abs_rect(pane)).is_ok() {
                self.paint_aside(cx, scope, look, pane, aside::Mode::Sheet);
                self.aside_list.end(cx);
            }
            self.aside
                .motion
                .compose_travel(cx, &self.aside_list, pane, aside::SHEET_TRAVEL);
            if self.aside.modal() {
                overlay::modal_float(self.widget_uid().0, self.aside.area);
            }
            cx.end_pass_sized_turtle();
            self.aside_overlay.end(cx);
        } else {
            let width = aside::dock_width(pane.size.x);
            let dock = rect_xywh(
                pane.pos.x + pane.size.x - width,
                pane.pos.y,
                width,
                pane.size.y,
            );
            self.aside.bounds = dock;
            if self.aside_list.begin(cx, Walk::abs_rect(dock)).is_ok() {
                self.paint_aside(cx, scope, look, dock, aside::Mode::Dock);
                self.aside.area = self.aside.ink;
                self.aside_list.end(cx);
            }
        }
        if std::mem::take(&mut self.aside.focus) {
            self.aside_field.as_ptext_field().set_key_focus(cx);
        }
    }
}

impl Widget for ChatPanel {
    fn handle_event(&mut self, cx: &mut Cx, event: &Event, scope: &mut Scope) {
        self.rail.advance(cx, event);
        if self.target.is_none() {
            return;
        }
        let composer_visible = self.visible && self.composer_shown();
        self.advance_tracks(cx, event);
        if self.aside.motion.advance(cx, event) && self.aside.open && self.aside.sheet {
            let bounds = self.aside.bounds;
            self.aside
                .motion
                .compose_travel(cx, &self.aside_list, bounds, aside::SHEET_TRAVEL);
            if !self.aside.motion.open && !self.aside.motion.is_moving() {
                self.close_aside_now(cx);
            }
        }
        if self.detail_motion.advance(cx, event) && matches!(self.modal, Some(Modal::Sheet { .. }))
        {
            self.detail_motion
                .compose(cx, &self.modal_content_list, self.modal_rect);
            self.detail_motion.finish_open(cx, self.modal_rect);
            if !self.detail_motion.open && !self.detail_motion.is_moving() {
                self.dismiss_modal(cx);
            }
        }
        if self
            .timeline_texture_wait
            .is_some_and(|rev| rev != crate::features::composer::texture_revision())
        {
            self.timeline_texture_wait = None;
            self.redraw_timeline(cx);
        }
        if self
            .modal_texture_wait
            .is_some_and(|rev| rev != crate::features::composer::texture_revision())
        {
            self.modal_texture_wait = None;
            self.redraw_modal(cx);
        }
        self.reconcile_track_popover(cx);
        let modal_open = self.input_is_modal();
        let own_modal = self.modal_blocks();
        if let Event::KeyFocus(e) = event
            && self
                .track_anchors
                .iter()
                .any(|area| !area.is_empty() && (*area == e.focus || *area == e.prev))
        {
            self.redraw_chrome_part(cx, TRACKS);
        }
        let modal_input = crate::common::is_user_input(event);
        if matches!(event, Event::Foreground | Event::Resume) {
            self.release_reveal_backlog();
        }
        if matches!(
            event,
            Event::TextHandle(_) | Event::Pause | Event::AppLostFocus
        ) || matches!(event, Event::TouchUpdate(update) if update.cancelled)
        {
            self.pressed.cancel();
            self.cancel_modal_input();
            self.aside.pressed.cancel();
            self.aside_touch_scroll.reset();
        }
        if modal_input
            && scope
                .data
                .get::<UiContext>()
                .is_some_and(|ui| !self.modal_branch_accepts_input(&ui.window_id))
        {
            self.pressed.cancel();
            self.cancel_modal_input();
            self.aside.pressed.cancel();
            self.aside_touch_scroll.reset();
            return;
        }
        // Composer sheets are painted above the stream. Dispatch them before
        // any row can take the pointer/key focus, and retain ownership on close.
        if self.visible
            && !modal_open
            && self.composer_shown()
            && self.composer.as_composer_panel().captures_input()
            && modal_input
        {
            self.composer.handle_event(cx, event, scope);
            if let Some(ui) = scope.data.get::<UiContext>() {
                self.sync_window_modal(cx, ui);
            }
            return;
        }
        // Snapshot descendants before dispatch. A child closing itself still owns
        // the event; an ancestor claims dismissal only when no descendant needs it.
        let child = matches!(self.modal, Some(Modal::Subagent { .. }))
            .then(|| self.sheet_panel.clone())
            .flatten();
        let child_owns_input = child.as_ref().is_some_and(|panel| {
            panel.as_chat_panel().borrow().is_some_and(|p| {
                let composer = p.composer.as_composer_panel();
                p.input_is_modal()
                    || composer.captures_input()
                    || composer.consumes_escape(cx, event)
            })
        });
        if modal_open
            && !child_owns_input
            && matches!(
                event,
                Event::BackPressed { .. }
                    | Event::KeyDown(KeyEvent {
                        key_code: KeyCode::Escape,
                        ..
                    })
            )
        {
            if overlay::take_dismissal(event)
                && let Some(ui) = scope.data.get_mut::<UiContext>()
            {
                self.close_modal(cx, ui);
                self.sync_window_modal(cx, ui);
            }
            return;
        }
        if let Some(panel) = child {
            if let Some(mut child) = panel.as_chat_panel().borrow_mut() {
                child.input_parent = Some(self.widget_uid().0);
            }
            panel.handle_event(cx, event, scope);
            if child_owns_input && modal_input {
                return;
            }
        }
        if let Event::KeyDown(ke) = event {
            self.last_shift = ke.modifiers.shift;
        }
        if !modal_open
            && self.painted_look.is_some_and(|look| !look.compact)
            && let Event::KeyDown(key) = event
            && matches!(key.key_code, KeyCode::ReturnKey | KeyCode::Space)
            && key.modifiers == KeyModifiers::default()
            && let Some(panel) = TRACKS_PANELS.into_iter().find(|panel| {
                let area = self.track_anchors[*panel as usize];
                !area.is_empty() && cx.has_key_focus(area)
            })
            && let Some(ui) = scope.data.get_mut::<UiContext>()
        {
            if !key.is_repeat {
                self.open_track(cx, ui, panel);
            }
            return;
        }
        // Wheel over a row's inner scroll region (code panes, capped details)
        // moves that region instead of the stream.
        let mut swallow_scroll = false;
        if let Event::Scroll(se) = event {
            self.modal_touch_scroll.reset();
            self.modal_horizontal_scroll.reset();
            self.pressed.cancel();
            self.modal_pressed.cancel();
            let over_popover = self.track_popover.is_some()
                && self.track_hit_rect.is_some()
                && self.track_popover_area.clipped_rect(cx).contains(se.abs)
                && !cx.pointer_shielded(self.track_popover_area, se.abs);
            if modal_open || over_popover {
                swallow_scroll = true;
                if own_modal || over_popover {
                    self.modal_scroll(cx, se.abs, se.scroll);
                }
            } else if self.stream_rect.contains(se.abs) && !cx.pointer_shielded(self.area, se.abs) {
                let list = self.list.as_portal_list();
                swallow_scroll = list.any_item_at(cx, se.abs, |cx, item| {
                    item.as_chat_row().scroll_inner(cx, se.abs, se.scroll)
                });
                if !swallow_scroll && se.scroll.y != 0.0 {
                    // PortalList's at_end still describes the previous draw.
                    // Release tail mode before the wheel delta reaches it.
                    self.reader_scrolled = true;
                    self.at_bottom = false;
                    self.detach();
                }
            }
        }
        if !modal_open {
            let reader_input = match event {
                Event::MouseDown(e)
                    if self.stream_rect.contains(e.abs)
                        && e.abs.x >= self.stream_rect.pos.x + self.stream_rect.size.x - 16.0
                        && !cx.pointer_shielded(self.area, e.abs) =>
                {
                    // Focus only the scrollbar gutter, not selectable rows or
                    // their inputs, so Home/End navigate the list afterwards.
                    cx.set_key_focus(self.list.area());
                    true
                }
                Event::KeyDown(e) => {
                    cx.has_key_focus(self.list.area())
                        && matches!(
                            e.key_code,
                            KeyCode::Home
                                | KeyCode::End
                                | KeyCode::PageUp
                                | KeyCode::PageDown
                                | KeyCode::ArrowUp
                                | KeyCode::ArrowDown
                        )
                }
                _ => false,
            };
            if reader_input {
                self.reader_scrolled = true;
                self.at_bottom = false;
                self.detach();
            }
        }
        // The find field sits on the find card above the stream: it claims the
        // pointer before the card's chrome hit or any row underneath.
        let block_pointer = modal_open && modal_input;
        if self.find_open && !block_pointer {
            self.find_field.handle_event(cx, event, scope);
        }
        // The side thread: a column beside the stream, or the sheet that holds the pane's input.
        let aside_tap = if own_modal {
            None
        } else {
            self.handle_aside(cx, event, scope)
        };
        // Modal hit testing covers its backdrop; an anchored popover only hits the card.
        // Releasing an outside click can still activate its original press target.
        let mut hit = if own_modal {
            let rect = self.modal_rect;
            let child =
                matches!(self.modal, Some(Modal::Subagent { .. })).then_some(self.sheet_content);
            let (area, rect) = if matches!(self.modal, Some(Modal::Track(_))) {
                (self.track_backdrop, self.track_bounds)
            } else if matches!(self.modal, Some(Modal::Sheet { .. })) {
                (self.detail_area, rect)
            } else {
                (self.modal_area, rect)
            };
            event.hits_with_test(cx, area, |abs, _, _| {
                rect.contains(abs) && !child.is_some_and(|r| r.contains(abs))
            })
        } else if self.track_popover.is_some() && self.track_hit_rect.is_some() {
            event.hits(cx, self.track_popover_area)
        } else {
            Hit::Nothing
        };
        if own_modal
            && let Some(Modal::Lightbox { view, .. }) = &mut self.modal
            && matches!(
                event,
                Event::TouchUpdate(_)
                    | Event::MouseDown(_)
                    | Event::MouseMove(_)
                    | Event::MouseUp(_)
                    | Event::LongPress(_)
            )
        {
            let motion = view.gesture(cx, event, &hit, &self.modal_canvas);
            if motion.consumed {
                self.modal_pressed.cancel();
                hit = Hit::Nothing;
            }
            if motion.changed {
                self.redraw_modal(cx);
            }
        }
        if self.modal.is_none()
            || matches!(self.modal, Some(Modal::Lightbox { .. }))
            || self.bar_drag.is_some()
        {
            self.modal_touch_scroll.reset();
            self.modal_horizontal_scroll.reset();
        } else {
            let dy = self.modal_touch_scroll.handle_event(cx, event, &hit);
            let dx = self
                .modal_horizontal_scroll
                .handle_axis_event(cx, event, &hit, Vec2Index::X);
            let origin = self.modal_touch_scroll.origin();
            if let Some(delta) = dy {
                self.modal_pressed.cancel();
                if !self.modal_scroll(cx, origin, dvec2(0.0, delta)) {
                    self.modal_touch_scroll.stop_at_edge();
                }
            }
            if let Some(delta) = dx {
                self.modal_pressed.cancel();
                if !self.modal_scroll(cx, origin, dvec2(delta, 0.0)) {
                    self.modal_horizontal_scroll.stop_at_edge();
                }
            }
        }
        let ui = scope.data.get::<UiContext>();
        let mut chrome_tap = self.handle_chrome_hit(cx, hit, true, ui);
        if !modal_open {
            let find_field = self.find_field_rect.filter(|_| self.find_open);
            let area = if self.cover_area.is_empty() {
                self.area
            } else {
                self.cover_area
            };
            let hit = event.hits_with_test(cx, area, |abs, _, _| {
                !find_field.is_some_and(|r| r.contains(abs))
                    && self
                        .overlay_canvas
                        .hit_at(abs - self.overlay_canvas.origin)
                        .is_some()
            });
            chrome_tap = self.handle_chrome_hit(cx, hit, false, ui).or(chrome_tap);
        }
        // Children: the stream and the composer.
        if !swallow_scroll && !block_pointer {
            let list = self.list.as_portal_list();
            let previous_scroll = list.scroll_position();
            self.list.handle_event(cx, event, scope);
            // Selection and horizontal child drags are not timeline scrolling.
            // Classify only after the common gesture owner has applied a delta.
            if matches!(event, Event::TouchUpdate(_)) && list.scroll_position() != previous_scroll {
                self.reader_scrolled = true;
                self.at_bottom = false;
                self.detach();
            }
        }
        // file-drop-zone.tsx: files dropped anywhere on the pane go to its composer. No
        // composer (archived, archiving, a subagent) or a busy one refuses the drag.
        let drop_ready = !modal_open
            && self.non_ready().is_none()
            && self
                .composer
                .as_composer_panel()
                .accepts_file_drop(composer_visible);
        if let Some(paths) = self.file_drop.handle_event(cx, event, drop_ready)
            && let Some(ui) = scope.data.get_mut::<UiContext>()
        {
            self.composer.as_composer_panel().drop_files(cx, ui, paths);
        }
        let effects_before = scope
            .data
            .get::<UiContext>()
            .map(|ui| ui.effects.len())
            .unwrap_or(0);
        if !block_pointer || !composer_visible {
            let activity = scope.data.get::<UiContext>().map(|ui| ui.activity);
            if let Some(ui) = scope.data.get_mut::<UiContext>() {
                ui.activity.visible = composer_visible && ui.activity.visible;
            }
            self.composer.handle_event(cx, event, scope);
            if let (Some(activity), Some(ui)) = (activity, scope.data.get_mut::<UiContext>()) {
                ui.activity = activity;
            }
        }
        let Some(ui) = scope.data.get_mut::<UiContext>() else {
            return;
        };
        // composer/index.tsx handleFocusChange → onAttentionInputFocus.
        let input_focused = ui.effects[effects_before.min(ui.effects.len())..]
            .iter()
            .any(|e| matches!(e, UiEffect::SetFocusScope { scope: Some(s), .. } if s == "message-input"));
        if let Some(id) = aside_tap {
            self.on_aside_tap(cx, ui, &id);
        }
        self.ui_pass(cx, event, ui, chrome_tap, input_focused);
        self.sync_window_modal(cx, ui);
    }

    fn draw_walk(&mut self, cx: &mut Cx2d, scope: &mut Scope, walk: Walk) -> DrawStep {
        cx.begin_turtle(walk, self.layout);
        let pane = cx.turtle().rect();
        self.pane_rect = pane;
        self.content_rect = self.main_rect(pane);
        while self.chrome_layers.len() < CHROME_LAYERS {
            self.chrome_layers.push(ChromeLayer::new(cx));
        }
        self.cover_area = Area::Empty;
        if let Some(ui) = scope.data.get_mut::<UiContext>() {
            if self.visible && ui.activity.visible {
                self.ensure_session(cx, ui, true);
            }
            self.refresh_host(cx, ui);
        }
        let changed = self.refresh_snapshot(cx);
        if self.visible
            && (changed || self.snapshot_stale)
            && let Some(ui) = scope.data.get_mut::<UiContext>()
        {
            self.snapshot_stale = false;
            self.on_session_changed(cx, ui);
        }
        // A docked side thread takes its column before anything else is laid out.
        if let Some(ui) = scope.data.get_mut::<UiContext>() {
            self.reconcile_aside(cx, ui);
        }
        let rect = self.main_rect(pane);
        self.content_rect = rect;
        let look = self.look(rect.size.x);
        self.reconcile_track_popover(cx);
        if self.track_motion.panel.is_some() && look.compact != self.track_motion.compact {
            if matches!(self.modal, Some(Modal::Track(_))) {
                self.dismiss_modal(cx);
            } else {
                self.reset_tracks(cx);
            }
        }
        if self.painted_look != Some(look) {
            self.painted_look = Some(look);
            self.redraw_session(cx);
        }
        let p = look.palette;
        self.kit.begin_layer(cx);
        self.kit.rect(cx, rect, p.surface0, 0.0);
        let target = self.target.clone().unwrap_or_default();
        // Keep the submitted bubble on screen between the creation receipt and
        // the first visible row. A preview never overrides errors or permissions.
        let starting = self
            .snap
            .as_deref()
            .filter(|s| {
                !target.is_subagent()
                    && !s.hydrated
                    && !s.archived
                    && self.host.connected
                    && !s.initial_sync_failed
                    && s.error.is_none()
                    && s.preparation_error.is_none()
                    && s.permissions.is_empty()
                    && !s.has_visible_history()
            })
            .and_then(|_| bridge::handoff_preview(&target.host_id, &target.agent_id));
        if let Some(view) = self.non_ready().filter(|_| starting.is_none()) {
            if self.modal.is_some() {
                self.dismiss_modal(cx);
            } else {
                self.reset_tracks(cx);
            }
            self.track_overlay.release(cx);
            if let Some(center) = self.chrome_layers[NON_READY].paint(
                cx,
                &mut self.kit,
                &mut self.chrome_state,
                look,
                rect,
                |cx, d| chrome::non_ready(cx, d, &view, rect),
            ) {
                self.non_ready_indicator = center;
            }
            if let Some(center) = self.non_ready_indicator {
                self.chrome_layers[NON_READY_INDICATOR].paint(
                    cx,
                    &mut self.kit,
                    &mut self.chrome_state,
                    look,
                    rect,
                    |cx, d| chrome::spinner(cx, d, center, 24.0, p.muted),
                );
            }
            self.timeline_list.release(cx);
            self.composer_list.release(cx);
            self.find_list.release(cx);
            self.aside_list.release(cx);
            self.modal_content_list.release(cx);
            self.finish_chrome(cx);
            cx.end_turtle_with_area(&mut self.area);
            return DrawStep::done();
        }
        let compact = look.compact;
        let (rows, track_height) = self.track_layout(cx, look);
        let tracks_visible = track_height > 0.0;
        let snap = self.snap.clone();
        let subagent = target.is_subagent();
        let archived = snap.as_ref().is_some_and(|s| s.archived);
        let connected = self.host.connected;

        // ── geometry ────────────────────────────────────────────────────
        let facts = if target.sheet && !subagent {
            snap.as_ref()
                .and_then(|s| tracks::facts_line(&self.providers, &s.agent))
        } else {
            None
        };
        let mut callouts = Vec::new();
        if let Some(s) = &snap {
            if !connected {
                callouts.push(Callout::Disconnected {
                    host: self.host.label.clone(),
                });
            }
            if connected && !archived && matches!(s.sync, SyncStatus::Error | SyncStatus::Retrying)
            {
                callouts.push(Callout::SyncError {
                    retrying: s.sync == SyncStatus::Retrying,
                    history_unavailable: s.history_unavailable,
                });
            }
            let same_failure = connected && s.history_unavailable && s.preparation_unavailable;
            if !subagent && !archived && s.execution != ExecutionStatus::Ready && !same_failure {
                callouts.push(Callout::Preparation {
                    subagent: false,
                    failed: s.execution == ExecutionStatus::Failed,
                    recover_model: self.composer_shown() && can_recover_model(&s.agent),
                    error: if s.preparation_unavailable {
                        Some(super::session::unavailable_history_message())
                    } else {
                        s.preparation_error.clone()
                    },
                    retrying: s.preparation_retrying,
                });
            }
            if subagent && (s.child_refreshing || s.child_refresh_error.is_some()) {
                callouts.push(Callout::Preparation {
                    subagent: true,
                    failed: s.child_refresh_error.is_some(),
                    recover_model: false,
                    error: s.child_refresh_error.clone(),
                    retrying: s.preparation_retrying,
                });
            }
        }
        let show_archived_callout = !subagent && !target.sheet && archived;
        let (facts_h, callouts_h, archived_h) = {
            let mut d = Draw {
                kit: &mut self.kit,
                canvas: &mut self.overlay_canvas,
                look,
                state: &mut self.chrome_state,
                owner: None,
                now: now_seconds(),
                area: self.area,
                animating: false,
                indicators: None,
            };
            d.measure(|d| {
                let facts_h = facts
                    .as_ref()
                    .map(|f| chrome::pane_subtitle(cx, d, f, rect.pos.x, rect.pos.y, rect.size.x))
                    .unwrap_or(0.0);
                let callouts_h: f64 = callouts
                    .iter()
                    .map(|c| chrome::callout(cx, d, c, rect.pos.x, 0.0, rect.size.x))
                    .sum();
                let archived_h = if show_archived_callout {
                    chrome::archived_callout(
                        cx,
                        d,
                        connected,
                        self.unarchiving,
                        self.unarchive_error.as_deref(),
                        rect.pos.x,
                        0.0,
                        rect.size.x,
                    )
                } else {
                    0.0
                };
                (facts_h, callouts_h, archived_h)
            })
        };
        // ── the composer (drawn first so the stream gets its exact height) ─
        let composer_shown = self.composer_shown();
        let composer_h = if composer_shown {
            self.sync_composer(cx);
            let badge = self.aside_available().then(|| self.aside.badge());
            self.composer.as_composer_panel().set_side_badge(cx, badge);
            let extension = snap
                .as_ref()
                .filter(|_| connected && !subagent)
                .and_then(|snap| ExtensionDock::new(&snap.agent, rect.size.y, look));
            let viewport = extension.as_ref().map_or(rect, |dock| dock.viewport(rect));
            let walk = Walk::abs_rect(viewport);
            if self.composer_list.begin(cx, walk).is_ok() {
                let _ = self.composer.draw_walk(cx, scope, walk);
                if let Some(extension) = &extension {
                    self.kit.begin_layer(cx);
                    extension.draw_around(cx, &mut self.kit, look, self.composer.area().rect(cx));
                }
                self.composer_list.end(cx);
            }
            self.composer.area().rect(cx).size.y
                + extension.as_ref().map_or(0.0, ExtensionDock::height)
        } else {
            self.composer_list.release(cx);
            0.0
        };
        let stream_h = (rect.size.y - facts_h - callouts_h - archived_h - composer_h).max(0.0);
        let stream_rect = rect_xywh(rect.pos.x, rect.pos.y + facts_h, rect.size.x, stream_h);
        self.stream_rect = stream_rect;
        let timeline_drawn = self
            .timeline_list
            .begin(cx, Walk::abs_rect(stream_rect))
            .is_ok();
        if timeline_drawn {
            let texture_misses = crate::features::composer::texture_misses();
            let texture_revision = crate::features::composer::texture_revision();
            // Even an empty transcript retains a draw item, so composer/chrome
            // paints can replay it without entering ModelSig or row layout.
            self.kit.begin_layer(cx);
            self.kit.rect(cx, stream_rect, p.surface0, 0.0);
            self.rebuild_items(look, track_height);
            if let Some(Modal::Lightbox {
                source:
                    LightboxSource::Assistant {
                        row,
                        sheet_kind: Some(_),
                        ..
                    },
                ..
            }) = &self.modal
                && !self.items.iter().rev().any(|item| item.id == *row)
            {
                self.dismiss_modal(cx);
            }
            if let Some((seq, offset, find)) = self.pending_jump.take()
                && let Some(id) = self.row_id_of_seq(seq)
            {
                self.scroll_to_row(cx, &id, offset);
                if find {
                    self.find_scroll = Some((id, 0));
                }
            }
            if self.reveal_attention && self.snap.is_some() {
                self.reveal_attention = false;
                self.find_scroll = None;
                self.attention_row = self.first_permission.map(|i| self.items[i].id.clone());
                self.jump_to_latest(cx);
            }
            let core = scope
                .data
                .get::<UiContext>()
                .map(|ui| ui.core.clone())
                .or_else(|| self.core.clone());
            if let Some(core) = &core {
                self.ctx = Some(self.row_context(look, core));
            }
            let empty = self.stream_empty();
            let loading = snap.as_ref().is_some_and(|s| s.loading);

            // ── the stream ──────────────────────────────────────────────────
            if starting.is_none() && (!empty || loading) {
                let walk = Walk {
                    abs_pos: Some(stream_rect.pos),
                    margin: Margin::default(),
                    width: Size::Fixed(stream_rect.size.x),
                    height: Size::Fixed(stream_rect.size.y.max(1.0)),
                };
                let list_ref = self.list.clone();
                let portal = list_ref.as_portal_list();
                if self.sticky {
                    // view.tsx scrollToBottom: a sticky stream rests on its newest
                    // edge (the last item drawn first, then the list scans up and
                    // aligns its bottom), however its rows grow.
                    portal.set_first_id_and_scroll(self.items.len().saturating_sub(1), 0.0);
                    portal.set_tail_range(true);
                }
                let mut peek = None;
                while list_ref.draw_walk(cx, scope, walk).is_step() {
                    let Some(mut list) = portal.borrow_mut() else {
                        break;
                    };
                    list.set_item_range(cx, 0, self.items.len());
                    list.begin_measurement();
                    // An unmounted row won't receive the next frame or release.
                    // Keep its captured owner until we know which rows survive.
                    let captured = if cx.fingers.any_areas_captured() {
                        self.presentations.mounted.iter().find_map(|&index| {
                            let (_, widget) = list.get_item(index)?;
                            cx.fingers
                                .is_area_captured(widget.area())
                                .then_some((index, widget))
                        })
                    } else {
                        None
                    };
                    self.presentations.mounted.clear();
                    while let Some(index) = list.next_visible_item(cx) {
                        let Some(item) = self.items.get(index).cloned() else {
                            continue;
                        };
                        let widget = list.item(cx, index, live_id!(Row));
                        if let Some(ctx) = self.ctx.clone() {
                            let state = self.row_state(&item.id);
                            self.presentations.present(&state);
                            self.presentations.mounted.push(index);
                            widget.as_chat_row().set_model(
                                cx,
                                RowModel {
                                    panel: self.uid,
                                    index,
                                    item,
                                    ctx,
                                    state,
                                },
                            );
                        }
                        let width = cx.turtle().rect().size.x;
                        let height = widget.as_chat_row().measure(cx, width);
                        cx.walk_turtle(Walk {
                            abs_pos: None,
                            margin: Margin::default(),
                            width: Size::Fill,
                            height: Size::Fixed(height),
                        });
                    }
                    if let Some((index, widget)) = captured
                        && !self.presentations.mounted.contains(&index)
                        && let Some(mut row) = widget.as_chat_row().borrow_mut()
                    {
                        row.release_model(cx);
                    }
                    while let Some((index, walk, viewport)) = list.next_final_item(cx) {
                        if let Some((_, widget)) = list.get_item(index) {
                            let row = widget.as_chat_row();
                            row.paint_final(cx, scope, walk, viewport);
                            if peek.is_none() && !look.mobile {
                                peek = row.read_peek();
                            }
                        }
                    }
                }
                if let (Some(peek), Some(ctx)) = (peek, &self.ctx) {
                    peek.draw(cx, &mut self.kit, ctx, stream_rect);
                }
                self.presentations.finish_frame();
                if self.reader_scrolled {
                    // Only layout can determine whether the reader reached the
                    // newest edge. Scroll actions arrive before that layout.
                    let at_end = portal.is_at_end();
                    self.sticky = at_end;
                    // strategy-native.tsx isNearBottom: the jump button hides
                    // within 32px of the newest edge, where it would only cover it.
                    self.at_bottom = portal
                        .end_overflow()
                        .is_some_and(|overflow| overflow <= 32.0);
                    portal.set_tail_range(at_end);
                }
                self.sync_history_hold();
            } else {
                self.presentations.release(cx, &self.list);
            }
            self.timeline_texture_wait = (crate::features::composer::texture_misses()
                != texture_misses)
                .then_some(texture_revision);
            self.timeline_list.end(cx);
        }
        let empty = self.stream_empty();
        let loading = snap.as_ref().is_some_and(|s| s.loading);

        let dock_top = stream_rect.pos.y + stream_rect.size.y;

        // ── chrome over the stream ──────────────────────────────────────
        let tasks = snap
            .as_deref()
            .filter(|_| tracks_visible && !subagent)
            .map(Snap::latest_tasks)
            .unwrap_or_default();
        let provider_tasks = self.offered_provider_tasks(snap.as_deref());
        let job_history = snap
            .as_deref()
            .filter(|_| !subagent)
            .map(|snap| snap.job_history.as_slice())
            .unwrap_or_default();
        let toast = self.panel_toast();
        let prompts_active = self.active_prompt;
        let find_open = self.find_open;
        let history_overlay = snap.as_ref().is_some_and(|s| {
            connected
                && !archived
                && s.sync == SyncStatus::Pending
                && !s.hydrated
                && !s.initial_sync_failed
                && !s.create_handoff
                && starting.is_none()
                && !s.has_visible_history()
        });
        let outline_shown = !subagent && self.outline_enabled();
        let host_labels = self.host.labels.clone();
        let host_label_fn = move |id: &str| {
            host_labels
                .get(id)
                .cloned()
                .unwrap_or_else(|| id.to_owned())
        };
        let can_detach = self.feature("agentDetach");
        let delete_status = self.delete_status;
        if match self.modal {
            Some(Modal::Track(TrackPanel::Background)) => {
                job_history.is_empty() && !provider_tasks.iter().any(task_controls::is_background)
            }
            Some(Modal::Track(TrackPanel::Tasks)) => {
                tasks.is_empty() && provider_tasks.iter().all(task_controls::is_background)
            }
            Some(Modal::Track(TrackPanel::Subagents)) => rows.is_empty(),
            _ => false,
        } {
            self.close_track(cx);
        }
        let open_track = match &self.modal {
            Some(Modal::Track(panel)) => Some(*panel),
            _ => None,
        };
        let jump = if empty {
            None
        } else if let Some(index) = self.first_permission {
            // Never float a jump target over a card's response buttons. A
            // parallel call may push the first approval *above* the live tail.
            (!self.permission_visible(cx)).then(|| chrome::Jump::Approval {
                above: self.above_stream(cx, index),
            })
        } else {
            (!self.at_bottom).then_some(chrome::Jump::Latest)
        };
        macro_rules! chrome_part {
            ($part:expr, $bounds:expr, $paint:expr) => {
                self.chrome_layers[$part].paint(
                    cx,
                    &mut self.kit,
                    &mut self.chrome_state,
                    look,
                    $bounds,
                    $paint,
                )
            };
        }
        if let Some(f) = &facts {
            chrome_part!(SUBTITLE, rect, |cx, d| {
                chrome::pane_subtitle(cx, d, f, rect.pos.x, rect.pos.y, rect.size.x);
            });
        }
        if let Some(preview) = starting
            && let Some(ui) = scope.data.get::<UiContext>()
        {
            preview.draw(cx, ui, &mut self.painter, stream_rect, connected);
        } else if empty && !loading {
            chrome_part!(EMPTY, stream_rect, |cx, d| {
                chrome::empty_state(
                    cx,
                    d,
                    stream_rect.pos.x,
                    stream_rect.pos.y + stream_rect.size.y,
                    stream_rect.size.x,
                );
            });
        }
        if outline_shown {
            chrome_part!(RAIL, stream_rect, |cx, d| {
                self.rail.draw(cx, d, stream_rect, prompts_active);
            });
        } else {
            self.rail.hide(cx);
        }
        // A native view (an `ask` form's web view) paints over everything the app draws,
        // so it stays inside the stream band this chrome leaves clear. Each layer's last
        // paint stays on screen until it repaints, so its recorded reach counts.
        let chrome_gap = tracks::pill_clearance(compact);
        let stream_top = stream_rect.pos.y;
        let stream_bottom = stream_top + stream_rect.size.y;
        let mut clear_top = stream_top;
        let mut clear_bottom = stream_bottom;
        if tracks_visible {
            let model = TrackModel {
                tasks,
                provider_tasks,
                job_history,
                show_all_jobs: self.show_all_jobs,
                selected_job: self.selected_job.as_deref(),
                can_rerun_job: self.can_rerun_job(),
                can_acknowledge_job: self.can_acknowledge_job(),
                job_cwd: target.cwd(),
                selected_job_context: None,
                requested_task_stops: &self.requested_task_stops,
                rows: &rows,
                subagent_limit: self.subagent_limit,
                delete: delete_status,
                can_delete_finished: !subagent,
                can_detach,
                host_id: &target.host_id,
                providers: &self.providers,
                host_label: &host_label_fn,
            };
            if let Some(top) = chrome_part!(TRACKS, stream_rect, |cx, d| {
                tracks::draw_bar(
                    cx,
                    d,
                    &model,
                    open_track,
                    stream_rect.pos.x,
                    stream_bottom,
                    stream_rect.size.x,
                    track_height,
                    &mut self.track_anchors,
                )
            }) {
                self.chrome_layers[TRACKS].reach = stream_bottom - top;
            }
            clear_bottom =
                clear_bottom.min(stream_bottom - self.chrome_layers[TRACKS].reach - chrome_gap);
        } else {
            self.track_anchors = [Area::Empty; TRACKS_PANELS.len()];
        }
        if let Some(jump) = jump {
            let clearance = if tracks_visible {
                tracks::control_clearance(compact, track_height)
            } else {
                0.0
            };
            let bottom = stream_bottom - clearance.max(16.0);
            if let Some(button) = chrome_part!(JUMP, stream_rect, |cx, d| {
                chrome::jump_button(
                    cx,
                    d,
                    stream_rect.center().x,
                    bottom,
                    stream_rect.size.x - 32.0,
                    jump,
                )
            }) {
                self.chrome_layers[JUMP].reach = stream_bottom - button.pos.y;
            }
            clear_bottom =
                clear_bottom.min(stream_bottom - self.chrome_layers[JUMP].reach - chrome_gap);
        }
        if find_open {
            let find_status = self.find_status();
            let find_failure = self.find.failure;
            let find_can_navigate = self.find.phase == FindPhase::Ready && self.find.count > 0;
            if let Some((field, card_h)) = chrome_part!(FIND, stream_rect, |cx, d| {
                find_card(
                    cx,
                    d,
                    stream_rect,
                    &find_status,
                    find_can_navigate,
                    find_failure,
                )
            }) {
                self.find_field_rect = Some(field);
                self.find_card_h = card_h;
                // The card rests 8px below the stream top, as find scrolling assumes.
                self.chrome_layers[FIND].reach = 8.0 + card_h;
            }
            clear_top = clear_top.max(stream_top + self.chrome_layers[FIND].reach + chrome_gap);
        } else {
            self.find_field_rect = None;
        }
        let callout_rect = rect_xywh(rect.pos.x, dock_top, rect.size.x, callouts_h + archived_h);
        if !callouts.is_empty() || show_archived_callout {
            let unarchiving = self.unarchiving;
            let unarchive_error = self.unarchive_error.as_deref();
            chrome_part!(CALLOUTS, callout_rect, |cx, d| {
                let mut cy = dock_top;
                for callout in &callouts {
                    cy += chrome::callout(cx, d, callout, rect.pos.x, cy, rect.size.x);
                }
                if show_archived_callout {
                    chrome::archived_callout(
                        cx,
                        d,
                        connected,
                        unarchiving,
                        unarchive_error,
                        rect.pos.x,
                        cy,
                        rect.size.x,
                    );
                }
            });
        }
        let covered = history_overlay || self.archiving;
        if covered {
            // Keep the input cover outside underlying inputs' lists. Its children
            // preserve toast ordering above history sync and below archiving.
            self.cover_list.begin_always(cx);
            cx.add_aligned_rect_area(&mut self.cover_area, rect);
            overlay::float(self.cover_area);
            self.find_field_rect = None;
        }
        if history_overlay {
            chrome_part!(HISTORY, rect, |cx, d| chrome::history_overlay(cx, d, rect));
        }
        if let Some(toast) = &toast {
            if let Some(card) = chrome_part!(TOAST, rect, |cx, d| chrome::toast(cx, d, toast, rect))
            {
                self.chrome_layers[TOAST].reach = card.pos.y + card.size.y - stream_top;
            }
            clear_top = clear_top.max(stream_top + self.chrome_layers[TOAST].reach + chrome_gap);
        }
        if self.archiving {
            chrome_part!(ARCHIVING, rect, |cx, d| chrome::archiving_overlay(
                cx, d, rect
            ));
        }
        if covered {
            self.cover_list.end(cx);
        }
        self.finish_chrome(cx);
        if let Some(ctx) = &self.ctx {
            ctx.native_bounds.set(Some(rect_xywh(
                stream_rect.pos.x,
                clear_top,
                stream_rect.size.x,
                (clear_bottom - clear_top).max(0.0),
            )));
        }
        let find_field_rect = self.find_field_rect;

        // ── the find field ──────────────────────────────────────────────
        if let Some(field) = find_field_rect {
            if self.find_list.begin(cx, Walk::abs_rect(field)).is_ok() {
                let walk = Walk {
                    abs_pos: Some(field.pos),
                    margin: Margin::default(),
                    width: Size::Fixed(field.size.x),
                    height: Size::Fixed(field.size.y),
                };
                let _ = self.find_field.draw_walk(cx, scope, walk);
                self.find_list.end(cx);
            }
            if self.find_focus_seen != self.find.focus_requests {
                self.find_focus_seen = self.find.focus_requests;
                let field = self.find_field.as_ptext_field();
                field.set_key_focus(cx);
                field.select_all(cx);
            }
        } else {
            self.find_list.release(cx);
        }

        // ── the file drop backdrop, over the stream and the composer ────
        self.file_drop.draw(cx, rect);

        // ── the side thread ─────────────────────────────────────────────
        self.draw_aside(cx, scope, look, pane);

        if self.pending_background
            && !self.track_anchors[TrackPanel::Background as usize].is_empty()
        {
            crate::common::wake::notify(cx.timer_owner());
        }
        // ── modal surfaces ──────────────────────────────────────────────
        if self.track_motion.panel.is_some() {
            self.paint_tracks(
                cx,
                look,
                rect,
                &target,
                tasks,
                provider_tasks,
                job_history,
                &rows,
                &host_label_fn,
            );
        } else {
            self.track_overlay.release(cx);
        }
        if self.modal.is_some() && !matches!(self.modal, Some(Modal::Track(_))) {
            self.modal_list.begin_overlay_last(cx);
            // Nested sheets escape their parent's content clip, and root
            // subagent sheets cover the shell header/sidebar as Flutter does.
            cx.begin_pass_sized_turtle(Layout::flow_overlay());
            let full_window = matches!(self.modal, Some(Modal::Subagent { .. }))
                || self.target.as_ref().is_some_and(|t| t.sheet);
            let bounds = if full_window {
                Rect {
                    pos: DVec2::default(),
                    size: cx.current_pass_size(),
                }
            } else {
                rect
            };
            // sheet-tabs.tsx: a sheet that reaches the bottom of the screen owns the system
            // navigation inset. A panel-sized modal ends above it, with the shell body.
            let bottom_inset = if full_window {
                crate::shell::platform::safe_insets().bottom
            } else {
                0.0
            };
            self.modal_rect = bounds;
            let detail = matches!(self.modal, Some(Modal::Sheet { .. }));
            let detail_scrim = if detail {
                self.detail_motion
                    .draw_scrim(cx, &mut self.track_scrim, bounds);
                cx.add_aligned_rect_area(&mut self.detail_area, bounds);
                self.detail_motion.scrim
            } else {
                Area::Empty
            };
            if self
                .modal_content_list
                .begin(cx, Walk::abs_rect(bounds))
                .is_ok()
            {
                let texture_misses = crate::features::composer::texture_misses();
                let texture_revision = crate::features::composer::texture_revision();
                cx.begin_turtle(Walk::abs_rect(bounds), Layout::default());
                self.modal_kit.begin_layer(cx);
                self.modal_canvas.begin(bounds.pos);
                self.draw_modal(cx, scope, look, bounds, bottom_inset);
                self.modal_texture_wait = (crate::features::composer::texture_misses()
                    != texture_misses)
                    .then_some(texture_revision);
                cx.end_turtle_with_area(&mut self.modal_area);
                self.modal_content_list.end(cx);
            }
            if detail {
                if matches!(self.modal, Some(Modal::Sheet { .. })) {
                    self.detail_motion
                        .compose(cx, &self.modal_content_list, bounds);
                } else {
                    // The backing tool row vanished while the modal was drawn.
                    overlay::update_scrim(cx, detail_scrim, 0.0);
                    self.area.redraw(cx);
                }
            } else {
                self.modal_content_list
                    .set_view_transform(cx, &Mat4::identity());
            }
            if self.input_is_modal() {
                let area = if detail {
                    self.detail_area
                } else {
                    self.modal_area
                };
                overlay::modal_float(self.widget_uid().0, area);
            }
            cx.end_pass_sized_turtle();
            self.modal_list.end(cx);
        } else {
            if !matches!(self.modal, Some(Modal::Track(_))) {
                self.modal_canvas.begin(rect.pos);
            }
            self.modal_content_list.release(cx);
        }
        cx.end_turtle_with_area(&mut self.area);

        // ── after layout ────────────────────────────────────────────────
        if timeline_drawn {
            self.after_draw(cx);
        }
        if self.visible
            && let Some(ui) = scope.data.get_mut::<UiContext>()
        {
            self.sync_tool_details(cx, ui);
        }
        // A reply must be rebuilt and laid out before deciding whether the
        // reader is still at history start. Old indices can queue every page.
        if timeline_drawn
            && let Some(ui) = scope.data.get_mut::<UiContext>()
            && self.wants_older()
        {
            self.load_older(cx, ui);
        }
        if let Some(target) = &self.target {
            MENUS.with(|m| {
                m.borrow_mut().insert(
                    (target.host_id.clone(), target.agent_id.clone()),
                    MenuFacts {
                        expanded_tools: self.expanded_tools,
                        archived,
                        outline_enabled: self.outline_enabled(),
                        detachable: self.snap.as_ref().is_some_and(|s| {
                            get(get(&s.agent, "labels"), "paseo.parent-agent-id")
                                .as_str()
                                .is_some_and(|p| !p.trim().is_empty())
                        }),
                    },
                )
            });
        }
        if let Some(toast) = &toast
            && self.toast_shown.as_ref().map(|(id, _)| id) != Some(&toast.id)
        {
            self.toast_shown = Some((toast.id.clone(), now_seconds()));
            if let Some(duration) = toast.duration {
                self.toast_timer = cx.start_timeout(duration);
            }
        }
        DrawStep::done()
    }
}

/// pane-find/index.tsx PaneFind: a 340px surface1 card 8px from the top and
/// 12px from the right edge holding the query field (with the match status
/// inside it), previous / next / close, and the failure row under it.
/// Returns the field rect and the card's height.
fn find_card(
    cx: &mut Cx2d,
    d: &mut Draw,
    stream: Rect,
    status: &str,
    can_navigate: bool,
    failure: Option<find::Failure>,
) -> (Rect, f64) {
    let p = d.look.palette;
    let w = 340.0f64.min(stream.size.x - 24.0).max(120.0);
    let x = stream.pos.x + stream.size.x - 12.0 - w;
    let y = stream.pos.y + 8.0;
    let field_h = 32.0;
    let card_h = field_h + 12.0;
    let failure_text = failure.map(|f| {
        t(match f {
            find::Failure::Connection => "paneFind.connectionFailure",
            find::Failure::HistoryChanged => "paneFind.historyChangedFailure",
            find::Failure::Reveal => "paneFind.revealFailure",
        })
    });
    let small = d.look.ui(12.0);
    let failure_h = failure_text
        .as_ref()
        .map(|f| {
            d.kit
                .measure(cx, Font::Regular, small, 1.4, f, Some(w - 16.0 - 60.0))
                .y
                .max(28.0)
                + 16.0
        })
        .unwrap_or(0.0);
    let shadow = if d.look.dark() {
        rgba(0x33000000)
    } else {
        rgba(0x0a000000)
    };
    d.kit
        .rect(cx, rect_xywh(x, y + 4.0, w, card_h), shadow, 8.0);
    d.kit.bordered(
        cx,
        rect_xywh(x, y, w, card_h),
        p.surface1,
        8.0,
        p.border,
        1.0,
    );
    d.canvas.add_hit(
        rect_xywh(x, y, w, card_h + failure_h),
        HitTarget::Chrome("find:card".into()),
    );
    let buttons_w = 3.0 * 28.0 + 2.0 * 4.0;
    let mut bx = x + w - 6.0 - buttons_w;
    let mut field = rect_xywh(x + 6.0, y + 6.0, w - 12.0 - buttons_w - 4.0, field_h);
    // The native input paints an opaque layer after this card. Give the
    // count its own space without moving the navigation buttons.
    if !status.is_empty() {
        let s = d.kit.measure(cx, Font::Regular, small, 1.3, status, None);
        if field.size.x >= 64.0 + s.x + 12.0 {
            field.size.x -= s.x + 12.0;
            d.kit.label(
                cx,
                Font::Regular,
                small,
                1.3,
                p.muted,
                dvec2(bx - 8.0 - s.x, field.pos.y + (field_h - s.y) * 0.5),
                status,
                None,
            );
        }
    }
    for (icon, id, enabled) in [
        ("chevron-up", "find:previous", can_navigate),
        ("chevron-down", "find:next", can_navigate),
        ("x", "find:close", true),
    ] {
        let r = rect_xywh(bx, y + 8.0, 28.0, 28.0);
        let hovered = d.state.hover_hit.as_deref() == Some(id);
        if hovered && enabled {
            d.kit.rect(cx, r, p.surface2, 6.0);
        }
        d.kit.icon(
            cx,
            icon,
            r,
            16.0,
            if enabled {
                if hovered { p.foreground } else { p.muted }
            } else {
                with_alpha(p.muted, 0.5)
            },
        );
        if enabled {
            d.canvas.add_hit(r, HitTarget::Chrome(id.into()));
        }
        bx += 32.0;
    }
    if let Some(text) = failure_text {
        let fy = y + card_h;
        d.kit
            .rect(cx, rect_xywh(x, fy, w, failure_h), p.surface1, 0.0);
        d.kit.label(
            cx,
            Font::Regular,
            small,
            1.4,
            p.foreground,
            dvec2(x + 8.0, fy + 8.0),
            &text,
            Some(w - 16.0 - 60.0),
        );
        let label = t("paneFind.retry");
        let lw = d.kit.measure(cx, Font::Medium, small, 1.3, &label, None).x + 16.0;
        let r = rect_xywh(x + w - 8.0 - lw, fy + 8.0, lw, 24.0);
        let hovered = d.state.hover_hit.as_deref() == Some("find:retry");
        if hovered {
            d.kit.rect(cx, r, p.surface2, 6.0);
        }
        d.kit.label(
            cx,
            Font::Medium,
            small,
            1.3,
            p.foreground,
            dvec2(r.pos.x + 8.0, r.pos.y + 4.0),
            &label,
            None,
        );
        d.canvas.add_hit(r, HitTarget::Chrome("find:retry".into()));
    }
    (field, card_h + failure_h)
}

impl ChatPanel {
    /// agent-panel.tsx renderChatAgentNonReadyView.
    fn non_ready(&self) -> Option<NonReady> {
        let target = self.target.as_ref()?;
        if target.is_subagent() {
            return None;
        }
        let Some(snap) = &self.snap else {
            return Some(NonReady::Loading);
        };
        if !map(&snap.agent).is_empty()
            || snap.hydrated
            || snap.create_handoff
            || snap.has_visible_history()
        {
            return None;
        }
        if !self.host.connected {
            return Some(NonReady::Unavailable {
                label: self.host.label.clone(),
                connecting: self.host.connecting,
                error: self.host.host_error.clone(),
            });
        }
        if let (Some(message), SyncStatus::Error) = (&snap.error, snap.sync) {
            // A missing provider transcript is retryable, unlike a deleted agent.
            if snap.history_unavailable {
                return Some(NonReady::LoadError(
                    super::session::unavailable_history_message(),
                ));
            }
            let lower = message.to_lowercase();
            if lower.contains("agent not found") || lower.contains("not found") {
                return Some(NonReady::NotFound);
            }
            return Some(NonReady::LoadError(message.clone()));
        }
        Some(NonReady::Loading)
    }

    fn find_status(&self) -> String {
        match self.find.phase {
            FindPhase::Searching => t("paneFind.searching"),
            FindPhase::Loading => t("paneFind.loading"),
            FindPhase::Error => t("paneFind.failed"),
            _ if !self.find.query.trim().is_empty() => {
                if self.find.count > 0 {
                    ta(
                        "paneFind.position",
                        &[
                            ("current", &(self.find.occurrence + 1).to_string()),
                            ("total", &self.find.count.to_string()),
                        ],
                    )
                } else {
                    t("paneFind.noMatches")
                }
            }
            _ => String::new(),
        }
    }

    fn modal_content_pos(&self, abs: DVec2) -> Option<DVec2> {
        if matches!(self.modal, Some(Modal::Track(_))) {
            let (rect, scale) = self.track_hit_rect?;
            return (self.track_bounds.contains(abs) && rect.contains(abs))
                .then(|| (abs - rect.pos) / scale);
        }
        let shift = if matches!(self.modal, Some(Modal::Sheet { .. })) {
            self.detail_motion.offset
        } else {
            DVec2::default()
        };
        Some(abs - self.modal_canvas.origin - shift)
    }

    fn chrome_hit(&self, abs: DVec2, surface: bool) -> Option<HitTarget> {
        if surface {
            return self
                .modal_canvas
                .hit_at(self.modal_content_pos(abs)?)
                .cloned();
        }
        self.overlay_canvas
            .hit_at(abs - self.overlay_canvas.origin)
            .cloned()
    }

    fn post_sheet_link(&self, cx: &mut Cx, kind: RowEventKind) {
        let row = match &self.modal {
            Some(Modal::Sheet { row, .. }) => row.clone(),
            _ => String::new(),
        };
        cx.action(ChatRowEvent {
            panel: self.uid,
            row,
            kind,
        });
    }

    fn handle_chrome_hit(
        &mut self,
        cx: &mut Cx,
        hit: Hit,
        modal: bool,
        ui: Option<&UiContext>,
    ) -> Option<String> {
        match hit {
            Hit::FingerHoverIn(e) | Hit::FingerHoverOver(e) => {
                self.chrome_hover(cx, Some(e.abs), modal);
            }
            Hit::FingerHoverOut(_) => self.chrome_hover(cx, None, modal),
            Hit::FingerDown(e) => {
                let target = self.modal_tap_target(e.abs, modal);
                if !e.device.is_primary_hit() {
                    if modal {
                        self.modal_pressed.cancel();
                    } else {
                        self.pressed.cancel();
                    }
                    if e.mouse_button().is_some_and(|b| b.is_secondary())
                        && let Some(link) = target.filter(HitTarget::is_link)
                    {
                        self.post_sheet_link(
                            cx,
                            RowEventKind::ContextMenu {
                                at: e.abs,
                                link: Some(link),
                                selection: None,
                            },
                        );
                    }
                    return None;
                }
                let pos = if modal {
                    self.modal_content_pos(e.abs)
                } else {
                    Some(e.abs - self.overlay_canvas.origin)
                };
                let (state, pressed) = if modal {
                    (&mut self.modal_state, &mut self.modal_pressed)
                } else {
                    (&mut self.chrome_state, &mut self.pressed)
                };
                let drag = target
                    .as_ref()
                    .and_then(|target| super::scrollbar::BarDrag::press(target, pos?, state));
                if let Some(drag) = drag {
                    if drag.vertical && drag.key == "sheet:y" {
                        state.expanded.insert("sheet:detached".into(), true);
                    }
                    self.bar_drag = Some((drag, modal));
                    pressed.cancel();
                    if modal {
                        self.redraw_modal(cx);
                    } else {
                        self.redraw_chrome(cx);
                    }
                } else {
                    self.bar_drag = None;
                    pressed.press(target);
                }
            }
            Hit::FingerMove(e) => {
                let pos = if modal {
                    self.modal_content_pos(e.abs)
                } else {
                    Some(e.abs - self.overlay_canvas.origin)
                };
                if let Some((drag, _)) = self
                    .bar_drag
                    .as_mut()
                    .filter(|(_, surface)| *surface == modal)
                {
                    let state = if modal {
                        &mut self.modal_state
                    } else {
                        &mut self.chrome_state
                    };
                    if pos.is_some_and(|pos| drag.drag_to(pos, state)) {
                        if modal {
                            self.redraw_modal(cx);
                        } else {
                            self.redraw_chrome(cx);
                        }
                    }
                }
            }
            Hit::FingerLongPress(e) => {
                let target = self
                    .modal_tap_target(e.abs, modal)
                    .filter(HitTarget::is_link);
                let pressed = if modal {
                    &mut self.modal_pressed
                } else {
                    &mut self.pressed
                };
                if let Some(link) = pressed.release(target, true) {
                    self.post_sheet_link(
                        cx,
                        RowEventKind::ContextMenu {
                            at: e.abs,
                            link: Some(link),
                            selection: None,
                        },
                    );
                }
            }
            Hit::FingerUp(e) => {
                if self
                    .bar_drag
                    .as_ref()
                    .is_some_and(|(_, surface)| *surface == modal)
                {
                    self.bar_drag = None;
                    if modal {
                        self.modal_state.dragging_bar = None;
                        self.redraw_modal(cx);
                    } else {
                        self.chrome_state.dragging_bar = None;
                        self.redraw_chrome(cx);
                    }
                }
                let target = self.modal_tap_target(e.abs, modal);
                let valid = e.is_over
                    && !e.has_long_press_occurred
                    && (!e.device.is_touch() || e.was_tap());
                let pressed = if modal {
                    &mut self.modal_pressed
                } else {
                    &mut self.pressed
                };
                let target = pressed.release(target, valid)?;
                if modal {
                    self.redraw_modal(cx);
                }
                if super::mermaid::tap(&mut self.modal_state, &target) {
                    return None; // Export owns its native completion, even after the sheet closes.
                }
                match target {
                    HitTarget::Chrome(id) => match id.as_str() {
                        "outline" => {
                            if let Some(RailEvent::Jump(seq)) = self.rail.tap(e.abs) {
                                return Some(format!("outline:{seq}"));
                            }
                        }
                        "lightbox:image" => {
                            if e.was_tap()
                                && let Some(Modal::Lightbox { view, .. }) = &mut self.modal
                            {
                                view.tap(e.abs, e.time);
                            }
                        }
                        "track-panel" | "lightbox:footer" | "sheet:body" => {}
                        _ => return Some(id),
                    },
                    HitTarget::Copy { key, text } => {
                        cx.copy_to_clipboard(&text);
                        self.modal_state
                            .copied
                            .insert(key, std::time::Instant::now());
                    }
                    HitTarget::Toggle(key) => self.modal_state.toggle(&key),
                    HitTarget::RetryToolDetail(token) => self.retry_tool(cx, token),
                    HitTarget::Image { key } if modal => {
                        if let (Some(ui), Some(Modal::Sheet { row, kind })) = (ui, &mut self.modal)
                        {
                            let source = LightboxSource::Assistant {
                                url: key,
                                row: std::mem::take(row),
                                sheet_kind: Some(std::mem::take(kind)),
                            };
                            self.open_lightbox(ui, source);
                        }
                    }
                    HitTarget::Link { .. } | HitTarget::OpenFile(_) => {
                        self.post_sheet_link(
                            cx,
                            RowEventKind::Tap {
                                target,
                                rect: Rect::default(),
                                intent: FileLinkIntent::from_pointer(
                                    e.modifiers,
                                    e.device.is_touch(),
                                ),
                            },
                        );
                    }
                    _ => {}
                }
            }
            _ => {}
        }
        None
    }

    fn chrome_hover(&mut self, cx: &mut Cx, abs: Option<DVec2>, surface: bool) {
        if !surface && self.rail.hover(cx, abs) {
            self.redraw_chrome_part(cx, RAIL);
        }
        let key = abs
            .and_then(|abs| self.chrome_hit(abs, surface))
            .map(|t| super::chat_row::hover_key(&t));
        let state = if surface {
            &mut self.modal_state
        } else {
            &mut self.chrome_state
        };
        if state.hover_hit != key {
            let previous = std::mem::replace(&mut state.hover_hit, key.clone());
            state.hovered = abs.is_some();
            if surface {
                self.redraw_modal(cx);
            } else {
                for layer in &self.chrome_layers {
                    if layer.canvas.hits.iter().any(|(_, target)| {
                        let hit = super::chat_row::hover_key(target);
                        previous.as_ref() == Some(&hit) || key.as_ref() == Some(&hit)
                    }) {
                        layer.list.redraw(cx);
                    }
                }
            }
        }
        if abs.is_some() {
            cx.set_cursor(if key.is_some() {
                MouseCursor::Hand
            } else {
                MouseCursor::Default
            });
        }
    }

    fn modal_scroll(&mut self, cx: &mut Cx, abs: DVec2, delta: DVec2) -> bool {
        if let Some(Modal::Lightbox { view, .. }) = &mut self.modal {
            if delta.y == 0.0
                || !self.modal_rect.contains(abs)
                || cx.pointer_shielded(self.modal_area, abs)
            {
                return false;
            }
            view.zoom(if delta.y < 0.0 { 1.1 } else { 1.0 / 1.1 }, Some(abs));
            self.redraw_modal(cx);
            return true;
        }
        let Some(rel) = self.modal_content_pos(abs) else {
            return false;
        };
        let vertical = delta.x.abs() <= delta.y.abs();
        let amount = if vertical { delta.y } else { delta.x };
        // The deepest region that can still move takes the delta.
        for key in self.modal_canvas.scroll_regions_at(rel, vertical) {
            let (offsets, extents) = if vertical {
                (&mut self.modal_state.scroll_y, &self.modal_state.extent_y)
            } else {
                (&mut self.modal_state.scroll_x, &self.modal_state.extent_x)
            };
            let max = extents.get(key).copied().unwrap_or(0.0);
            let current = offsets.get(key).copied().unwrap_or(0.0).clamp(0.0, max);
            let next = (current + amount).clamp(0.0, max);
            if next == current {
                continue;
            }
            offsets.insert(key.to_owned(), next);
            if key == "sheet:y" {
                // An overview sheet stays pinned to its newest call until scrolled.
                self.modal_state
                    .expanded
                    .insert("sheet:detached".into(), true);
            }
            self.redraw_modal(cx);
            return true;
        }
        false
    }

    /// Everything that needs the UiContext: commands, overlay answers,
    /// session completions, row/composer/find actions, timers, attention.
    fn ui_pass(
        &mut self,
        cx: &mut Cx,
        event: &Event,
        ui: &mut UiContext,
        chrome_tap: Option<String>,
        input_focused: bool,
    ) {
        let Some(target) = self.target.clone() else {
            return;
        };
        let visible = self.visible && ui.activity.visible;
        self.ensure_session(cx, ui, visible);
        with_store(|store| store.set_view_visible(cx, self.uid, visible));
        if visible {
            self.refresh_host(cx, ui);
        }
        let changed = self.refresh_snapshot(cx);
        if self.pending_background
            && self.visible
            && !self.track_anchors[TrackPanel::Background as usize].is_empty()
        {
            self.pending_background = false;
            self.open_track(cx, ui, TrackPanel::Background);
        }

        // Commands addressed to this tab, and overlay answers by id.
        let mut overlay_answers = Vec::new();
        let mut actions = std::mem::take(&mut self.pending_actions);
        for command in ui.commands.iter_mut() {
            if command.handled {
                continue;
            }
            if let Some((id, args)) = overlay::result_of(command) {
                if self.asks.contains_key(&id) {
                    overlay_answers.push((id, args.clone()));
                    command.handled = true;
                }
                continue;
            }
            if command.tab_key != target.tab_key {
                continue;
            }
            let action = command
                .action
                .strip_prefix("conversation.")
                .or_else(|| command.action.strip_prefix("conversation:"));
            if let Some(action) = action {
                actions.push(action.to_owned());
                command.handled = true;
            }
        }
        for action in actions {
            self.conversation_action(cx, ui, &action);
        }
        for (id, args) in overlay_answers {
            self.on_overlay(cx, ui, id, &args);
        }

        // Each window drains only its own outcomes, even for identical queries.
        let completions = self.replies.take();
        for completion in completions {
            self.on_completion(cx, ui, completion);
        }
        let mut i = 0;
        while i < self.reveals.len() {
            if let Some(ok) = self.reveals[i].result.get() {
                let reveal = self.reveals.remove(i);
                self.on_reveal(cx, ui, reveal.purpose, ok);
            } else {
                i += 1;
            }
        }
        self.sync_history_hold();
        if self.visible && (changed || self.snapshot_stale) {
            self.snapshot_stale = false;
            self.on_session_changed(cx, ui);
        }
        if let Some(Modal::Lightbox {
            epoch, file_route, ..
        }) = &self.modal
            && (!visible
                || epoch.as_deref() != self.snap.as_ref().and_then(|snap| snap.epoch.as_deref())
                || file_route
                    .as_ref()
                    .is_some_and(|route| !route.still_current(ui, &target.host_id)))
        {
            self.dismiss_modal(cx);
        }

        // Provider catalog pushes for this cwd (use-providers-snapshot.ts).
        let provider_update = ui
            .host_events()
            .filter_map(|(host, event)| {
                if host != target.host_id || get(event, "type") != "providers_snapshot_update" {
                    return None;
                }
                let payload = get(event, "payload");
                (bridge::provider_scope(str_of(get(payload, "cwd")))
                    == bridge::provider_scope(target.cwd()))
                .then_some(payload)
            })
            .last();
        for core_event in ui.events.iter() {
            match core_event {
                psess_gui_core::CoreEvent::Response {
                    request_id, result, ..
                } if self.providers_request.as_ref() == Some(request_id) => {
                    self.providers_request = None;
                    if provider_update.is_some() {
                        continue;
                    }
                    match result {
                        Ok(body) => {
                            if let Some(error) = psess_gui_core::response_error(
                                body,
                                "get_providers_snapshot_request",
                            ) {
                                self.show_failure(cx, error.message);
                            } else {
                                self.providers = bridge::provider_entries(body);
                            }
                        }
                        Err(error) => self.show_failure(cx, error.message.clone()),
                    }
                    if self.visible {
                        self.redraw_chrome(cx);
                        self.redraw_modal(cx);
                    }
                }
                psess_gui_core::CoreEvent::Connected { host_id, .. }
                | psess_gui_core::CoreEvent::Disconnected { host_id, .. }
                    if host_id == &target.host_id =>
                {
                    self.providers_request = None;
                    self.providers_requested = false;
                }
                _ => {}
            }
        }
        if let Some(payload) = provider_update {
            if !get(payload, "entries").is_null() || !get(payload, "compactSnapshot").is_null() {
                // The push supersedes a pending catalog pull, not just the other pushes
                // in this batch. Its late response must not roll the picker back.
                self.providers_request = None;
                self.providers_requested = true;
                self.providers = bridge::provider_entries(payload);
                if self.visible {
                    self.redraw_chrome(cx);
                    self.redraw_modal(cx);
                }
            } else if self.providers_requested {
                self.providers_requested = false;
                self.ensure_providers(cx, ui);
            }
        }
        if target.sheet && !target.is_subagent() {
            self.ensure_providers(cx, ui);
        }

        // Row, composer, find field and list actions.
        if let Event::Actions(actions) = event {
            let rows: Vec<ChatRowEvent> = actions
                .iter()
                .filter_map(|a| a.downcast_ref::<ChatRowEvent>())
                .filter(|e| e.panel == self.uid)
                .cloned()
                .collect();
            for row in rows {
                self.on_row_event(cx, ui, row);
            }
            let list = self.list.as_portal_list();
            if list.scrolled(actions) {
                // Never consult is_at_end here: it is from the frame before
                // this scroll. draw_walk reconciles the laid-out position.
                self.redraw_timeline(cx);
                self.redraw_chrome_part(cx, JUMP);
            }
            let composer = self.composer.as_composer_panel();
            if composer.prompt_submitted(actions).is_some() {
                if let Some(a) = &mut self.attention {
                    a.clear_on(attention::Trigger::PromptSend);
                }
                self.jump_to_latest(cx);
            }
            if composer.reload_agent(actions).is_some() {
                self.with_session(cx, ui, |s, io| s.reload(io));
            }
            if composer.side_questions(actions) {
                self.toggle_aside(cx, ui);
            }
            if self.aside.open {
                let field = self.aside_field.as_ptext_field();
                if let Some(text) = field.changed(actions) {
                    let has_text = !text.trim().is_empty();
                    if self.aside.has_text != has_text {
                        self.aside.has_text = has_text;
                        self.aside_list.redraw(cx);
                    }
                }
                if field.returned(actions).is_some() {
                    self.ask_aside(cx, ui);
                    if !MOBILE {
                        field.set_key_focus(cx);
                    }
                }
                if let Some(focused) = field.focus_changed(actions)
                    && self.aside.focused != focused
                {
                    self.aside.focused = focused;
                    self.aside_list.redraw(cx);
                }
                if field.escaped(actions) {
                    self.close_aside(cx, ui);
                    composer.command(cx, bridge::ComposerCommand::Focus);
                }
            }
            if self.find_open {
                let field = self.find_field.as_ptext_field();
                if let Some(text) = field.changed(actions) {
                    self.cancel_find_work(cx);
                    self.find.set_query(&text);
                    self.pump_find(cx, ui);
                }
                if field.returned(actions).is_some() {
                    let (epoch, rows) = self
                        .snap
                        .as_ref()
                        .map(|s| (s.epoch.clone(), s.timeline.clone()))
                        .unwrap_or_default();
                    if self.last_shift {
                        self.find.previous(epoch.as_deref(), &rows)
                    } else {
                        self.find.next(epoch.as_deref(), &rows)
                    }
                    self.pump_find(cx, ui);
                    field.set_key_focus(cx);
                }
                if field.escaped(actions) {
                    self.close_find(cx, ui);
                }
            }
        }

        // Timers.
        if let Event::Timer(_) = event {
            if let Some((_, token, wait)) = self
                .find_timer
                .take_if(|(timer, _, _)| timer.is_event(event).is_some())
            {
                if wait {
                    self.find.wait_expired(token);
                } else {
                    self.find.search_due(token);
                }
                self.pump_find(cx, ui);
            }
            if self.toast_timer.is_event(event).is_some()
                && let Some((id, _)) = self.toast_shown.clone()
            {
                self.dismiss_toast(cx, ui, &id);
            }
        }

        if let Some(tap) = chrome_tap {
            if let Some(seq) = tap
                .strip_prefix("outline:")
                .and_then(|s| s.parse::<i64>().ok())
            {
                self.jump_to_prompt(cx, ui, seq);
            } else {
                self.on_chrome_tap(cx, ui, &tap);
            }
        }
        // A valid close tap in this event wins over an already-prepared file.
        let owner = self.widget_uid().0;
        if let Some(Modal::Lightbox { export, .. }) = &mut self.modal
            && export.busy()
            && export.poll(
                ui,
                visible
                    && ui.activity.app_active
                    && overlay::window_modal_accepts_owner(&ui.window_id, owner),
            )
        {
            self.redraw_modal(cx);
        }

        // Attention.
        if input_focused && let Some(a) = &mut self.attention {
            a.clear_on(attention::Trigger::InputFocus);
        }
        self.sync_attention(cx, ui);

        // Providers for the subagent facts line.
        if visible
            && self.modal.is_none()
            && !self.track_anchors[TrackPanel::Subagents as usize].is_empty()
            && !self.providers_requested
            && !self.host.managed_children.is_empty()
        {
            self.ensure_providers(cx, ui);
        }
    }

    fn on_session_changed(&mut self, cx: &mut Cx, ui: &mut UiContext) {
        let Some(snap) = self.snap.clone() else {
            return;
        };
        if !snap.loading {
            self.older.settled(snap.start_cursor.as_ref());
        }
        let rows = snap.timeline.clone();
        self.find.history_changed(snap.epoch.as_deref(), &rows);
        self.pump_find(cx, ui);
        self.refresh_prompts(cx, ui);
    }

    fn wants_older(&mut self) -> bool {
        let Some(snap) = &self.snap else { return false };
        let available = self.visible
            && snap.has_older
            && !snap.loading
            && snap.start_cursor.is_some()
            && !self.stream_empty();
        let list = self.list.as_portal_list();
        let at_start = list.scroll_anchor(1).is_some_and(|(index, _)| index == 1);
        self.older
            .observe(at_start, list.not_filling_viewport(), available)
    }

    fn permission_visible(&self, cx: &Cx) -> bool {
        let list = self.list.as_portal_list();
        self.presentations.mounted.iter().any(|&index| {
            matches!(self.items[index].kind, RowKind::Permission { .. })
                && list.get_item(index).is_some_and(|(_, widget)| {
                    let rect = widget.as_chat_row().rect(cx);
                    rect.pos.y < self.stream_rect.pos.y + self.stream_rect.size.y
                        && rect.pos.y + rect.size.y > self.stream_rect.pos.y
                })
        })
    }

    fn above_stream(&self, cx: &Cx, index: usize) -> bool {
        let list = self.list.as_portal_list();
        let first = list.first_id();
        index < first
            || (index == first
                && list.get_item(index).is_some_and(|(_, w)| {
                    w.as_chat_row().rect(cx).pos.y < self.stream_rect.pos.y - 0.5
                }))
    }

    /// Post-layout bookkeeping: the active prompt, the find match position
    /// and a pending row-top reveal.
    fn after_draw(&mut self, cx: &mut Cx2d) {
        let list = self.list.as_portal_list();
        let first = list.first_id();
        // resolveActivePromptSeq: the last prompt at or before the first row on screen.
        if self.rail.prompts.len() >= 2 {
            let anchor = self.items.iter().skip(first).find_map(RowItem::seq);
            let active = outline::active_prompt_seq(&self.rail.prompts, anchor);
            if active != self.active_prompt {
                self.active_prompt = active;
                self.redraw_chrome_part(cx, RAIL);
            }
        }
        // chatFindScrollToMatch: the highlighted match sits just under the find card.
        if let Some((row, attempts)) = self.find_scroll.clone() {
            let index = self.items.iter().position(|i| i.id == row);
            let found = index
                .and_then(|i| list.get_item(i))
                .and_then(|(_, w)| w.as_chat_row().find_y());
            match (index, found) {
                (Some(index), Some(y)) => {
                    let clearance = self.find_card_h + 8.0;
                    list.set_first_id_and_scroll(index, clearance - y);
                    self.find_scroll = None;
                    self.redraw_timeline(cx);
                }
                _ if attempts < 3 => {
                    self.find_scroll = Some((row, attempts + 1));
                    self.redraw_timeline(cx);
                }
                _ => self.find_scroll = None,
            }
        }
        if let Some(row) = self.reveal_top.take()
            && let Some(index) = self.items.iter().position(|i| i.id == row)
            && let Some((_, widget)) = list.get_item(index)
            && widget.as_chat_row().rect(cx).pos.y < self.stream_rect.pos.y - 0.5
        {
            self.scroll_to_row(cx, &row, 0.0);
        }
        if let Some(row) = self.attention_row.take()
            && let Some(index) = self.items.iter().position(|i| i.id == row)
            && self.above_stream(cx, index)
        {
            self.scroll_to_row(cx, &row, 0.0);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn paint_tracks(
        &mut self,
        cx: &mut Cx2d,
        look: Look,
        rect: Rect,
        target: &ChatTarget,
        tasks: &[Value],
        provider_tasks: &[Value],
        job_history: &[Value],
        rows: &[SubagentRow],
        host_label: &dyn Fn(&str) -> String,
    ) {
        let Some(active) = self.track_motion.panel else {
            return;
        };
        self.track_overlay.begin_overlay_last(cx);
        cx.begin_pass_sized_turtle(Layout::flow_overlay());
        let compact = self.track_motion.compact;
        let (bounds, bottom_inset) = if target.sheet {
            (
                Rect {
                    pos: DVec2::default(),
                    size: cx.current_pass_size(),
                },
                crate::shell::platform::safe_insets().bottom,
            )
        } else {
            (rect, 0.0)
        };
        let anchor = self
            .track_motion
            .anchor
            .map(|panel| self.track_anchors[panel as usize])
            .filter(|area| area.is_valid(cx))
            .unwrap_or(self.track_anchors[active as usize]);
        let anchor = anchor.is_valid(cx).then(|| anchor.rect(cx));
        let dpi = cx.current_dpi_factor();
        let geometry_changed = (bounds, anchor, bottom_inset, dpi)
            != (
                self.track_bounds,
                self.track_anchor_rect,
                self.track_inset,
                self.track_dpi,
            );
        self.track_bounds = bounds;
        self.track_anchor_rect = anchor;
        self.track_inset = bottom_inset;
        self.track_dpi = dpi;
        self.track_scrim_area = Area::Empty;
        if compact {
            self.track_scrim.color = vec4(0.0, 0.0, 0.0, self.track_scrim_alpha());
            self.track_scrim.draw_abs(cx, bounds);
            self.track_scrim_area = self.track_scrim.area();
            if self.track_motion.open {
                cx.add_aligned_rect_area(&mut self.track_backdrop, bounds);
                overlay::modal_float(self.widget_uid().0, self.track_backdrop);
            }
        }

        let capture = self.track_motion.needs_capture();
        let previous = self
            .track_motion
            .pair
            .map(|(a, b)| if active == a { b } else { a });
        let can_detach = self.feature("agentDetach");
        let dirty = self.track_dirty.get();
        let can_rerun_job = self.can_rerun_job();
        let can_acknowledge_job = self.can_acknowledge_job();
        let selected_job_context = self
            .selected_job
            .as_deref()
            .and_then(|id| {
                provider_tasks
                    .iter()
                    .chain(job_history)
                    .find(|job| task_controls::id(job) == id)
            })
            .and_then(|job| job["toolCallId"].as_str())
            .filter(|call| self.job_context(call).is_some());
        let incoming_needs_hits = self.track_painted_panel != Some(active);
        let mut hit = None;
        for panel in previous.into_iter().chain(std::iter::once(active)) {
            let index = panel as usize;
            let above = previous
                .and_then(|other| self.track_layers[other as usize].as_ref())
                .and_then(|layer| layer.layout.as_ref())
                .map(|layout| layout.above);
            let layer = self.track_layers[index].get_or_insert_with(|| TrackLayer::new(cx));
            let repaint = panel == active
                && self.track_motion.open
                && (geometry_changed
                    || layer.layout.is_none()
                    || incoming_needs_hits
                    || (!capture
                        && (dirty
                            || (panel == TrackPanel::Background
                                && cx.draw_event.draw_list_will_redraw(cx, layer.list.id())))));
            if repaint {
                self.track_dirty.set(false);
                let texture_misses = crate::features::composer::texture_misses();
                let texture_revision = crate::features::composer::texture_revision();
                let model = TrackModel {
                    tasks,
                    provider_tasks,
                    job_history,
                    show_all_jobs: self.show_all_jobs,
                    selected_job: self.selected_job.as_deref(),
                    can_rerun_job,
                    can_acknowledge_job,
                    job_cwd: target.cwd(),
                    selected_job_context,
                    requested_task_stops: &self.requested_task_stops,
                    rows,
                    subagent_limit: self.subagent_limit,
                    delete: self.delete_status,
                    can_delete_finished: !target.is_subagent(),
                    can_detach,
                    host_id: &target.host_id,
                    providers: &self.providers,
                    host_label,
                };
                self.modal_canvas.begin(DVec2::default());
                let mut d = Draw {
                    kit: &mut self.modal_kit,
                    canvas: &mut self.modal_canvas,
                    look,
                    state: &mut self.modal_state,
                    owner: None,
                    now: now_seconds(),
                    area: self.area,
                    animating: false,
                    indicators: None,
                };
                layer.layout = tracks::measure_panel(
                    cx,
                    &mut d,
                    &mut self.painter,
                    &mut self.provider_icon,
                    &model,
                    panel,
                    anchor,
                    bounds,
                    bottom_inset,
                    above,
                );
                if let Some(layout) = &layer.layout {
                    let size = TrackLayer::paint_size(layout.card.size, compact);
                    if capture {
                        layer
                            .capture
                            .get_or_insert_with(|| LayerTexture::new(cx))
                            .begin(cx, size);
                    }
                    layer.list.begin_always(cx);
                    cx.begin_sized_turtle(size, Layout::flow_overlay());
                    d.kit.begin_layer(cx);
                    tracks::draw_panel(
                        cx,
                        &mut d,
                        &mut self.painter,
                        &mut self.provider_icon,
                        &model,
                        panel,
                        layout,
                    );
                    cx.end_pass_sized_turtle();
                    layer.list.end(cx);
                    if capture {
                        layer.list.set_view_transform(cx, &Mat4::identity());
                        layer.capture.as_mut().unwrap().end(cx);
                    }
                    self.track_painted_panel = Some(panel);
                }
                self.modal_texture_wait = (crate::features::composer::texture_misses()
                    != texture_misses)
                    .then_some(texture_revision);
            }
            if !capture {
                layer.release_capture(cx);
            }
            layer.quad = Area::Empty;
            let Some(layout) = &layer.layout else {
                continue;
            };
            let visual = self.track_motion.visual(panel, layout.card.size);
            let body = TrackLayer::visual_rect(layout, visual, compact);
            if capture {
                let texture = layer.capture.get_or_insert_with(|| {
                    layer.list.set_view_transform(cx, &Mat4::identity());
                    let mut texture = LayerTexture::new(cx);
                    texture.capture(
                        cx,
                        TrackLayer::paint_size(layout.card.size, compact),
                        &layer.list,
                    );
                    texture
                });
                let output = Rect {
                    pos: body.pos,
                    size: texture.size * visual.scale,
                };
                layer.quad = self.track_composite.draw_texture(
                    cx,
                    output,
                    &texture.texture,
                    visual.opacity as f32,
                );
            } else {
                if !repaint {
                    // The retained card already exists; reattach without relayout.
                    if layer.list.begin_maybe(cx, false).is_ok() {
                        layer.list.end(cx);
                    }
                }
                overlay::place_layer(cx, &layer.list, body, visual.scale);
            }
            if panel == active && self.track_motion.open {
                hit = Some((body, visual.scale, visual.opacity));
            }
        }
        if !compact && self.track_motion.open {
            // Allocate once per structural draw, even when the first sample is transparent.
            let rect = hit.map_or(Rect::default(), |(rect, _, _)| rect);
            cx.add_aligned_rect_area(&mut self.track_popover_area, rect);
        }
        self.set_track_hit(hit);
        cx.end_pass_sized_turtle();
        self.track_overlay.end(cx);
    }

    fn track_scrim_alpha(&self) -> f32 {
        (TRACK_SCRIM_ALPHA
            * self
                .track_motion
                .intent()
                .resolve()
                .sample(self.track_motion.presence.value(), self.track_bounds.size)
                .scrim) as f32
    }

    fn set_track_hit(&mut self, hit: Option<(Rect, f64, f64)>) {
        self.track_hit_rect = hit
            .filter(|_| self.track_motion.panel == self.track_painted_panel)
            .filter(|(_, scale, alpha)| *alpha > 0.0 && *scale > 0.0)
            .map(|(rect, scale, _)| (rect, scale));
        if let Some(popup) = &self.track_popover
            && let Some(panel) = self.track_motion.panel
        {
            popup.drawn_with_peers(
                self.track_anchors[panel as usize],
                &self.track_anchors,
                if self.track_hit_rect.is_some() {
                    self.track_popover_area
                } else {
                    Area::Empty
                },
            );
        }
    }

    fn advance_tracks(&mut self, cx: &mut Cx, event: &Event) {
        if !self.track_motion.advance(cx, event) {
            return;
        }
        let Some(active) = self.track_motion.panel else {
            return;
        };
        let mut hit = None;
        for (panel, layer) in TRACKS_PANELS.into_iter().zip(&self.track_layers) {
            let Some(layer) = layer else {
                continue;
            };
            let Some(layout) = &layer.layout else {
                continue;
            };
            let visual = self.track_motion.visual(panel, layout.card.size);
            let body = TrackLayer::visual_rect(layout, visual, self.track_motion.compact);
            if let Some(texture) = &layer.capture {
                let output = Rect {
                    pos: body.pos,
                    size: texture.size * visual.scale,
                };
                DrawLayerTexture::update(cx, layer.quad, output, visual.opacity as f32);
            } else if self.track_motion.compact && panel == active {
                overlay::place_layer(cx, &layer.list, body, visual.scale);
            }
            if panel == active && self.track_motion.open {
                hit = Some((body, visual.scale, visual.opacity));
            }
        }
        if let Some((rect, _, _)) = hit
            && self.track_popover_area.is_valid(cx)
        {
            self.track_popover_area.set_rect(cx, &rect);
        }
        self.set_track_hit(hit);
        if self.track_motion.compact {
            overlay::update_scrim(cx, self.track_scrim_area, self.track_scrim_alpha());
        }
        if !self.track_motion.open && !self.track_motion.presence.is_moving() {
            self.reset_tracks(cx);
            self.area.redraw(cx);
        } else if !self.track_motion.needs_capture()
            && (self.track_motion.pair.take().is_some()
                || self.track_layers[active as usize]
                    .as_ref()
                    .is_some_and(|layer| layer.capture.is_some()))
        {
            self.release_inactive_tracks(cx, active);
            if let Some(layer) = &mut self.track_layers[active as usize] {
                layer.release_capture(cx);
            }
            self.area.redraw(cx);
        }
    }

    /// Compact detail sheets, the usage sheet, the lightbox and the subagent sheet.
    fn draw_modal(
        &mut self,
        cx: &mut Cx2d,
        scope: &mut Scope,
        look: Look,
        rect: Rect,
        bottom_inset: f64,
    ) {
        let p = look.palette;
        let Some(mut modal) = self.modal.take() else {
            return;
        };
        match &mut modal {
            Modal::Track(_) => unreachable!("track lists paint in their own retained layer"),
            Modal::Sheet { row, kind } => {
                let item = self.items.iter().find(|i| i.id == *row).cloned();
                // A row that left the stream closes its sheet.
                let (Some(item), Some(ctx)) = (item, self.ctx.clone()) else {
                    self.dismiss_modal(cx);
                    return;
                };
                let Some(header) = rows::sheet_header(&ctx, &item, kind) else {
                    self.dismiss_modal(cx);
                    return;
                };
                self.detail_motion.mark_cover(cx, rect, p.surface2.w >= 1.0);
                let mut d = Draw {
                    kit: &mut self.modal_kit,
                    canvas: &mut self.modal_canvas,
                    look,
                    state: &mut self.modal_state,
                    owner: None,
                    now: now_seconds(),
                    area: self.area,
                    animating: false,
                    indicators: None,
                };
                let kind_ref = kind.as_str();
                super::tool_sheet::paint_detail_sheet(
                    cx,
                    &mut d,
                    rect,
                    bottom_inset,
                    &header,
                    kind == "group",
                    &|cx, d, x, y, w, fill| {
                        rows::sheet_body(cx, d, &ctx, &item, kind_ref, x, y, w, fill)
                    },
                );
                if let Some(peek) =
                    super::details::ReadPeek::hovered(d.canvas, d.state.hover_hit.as_deref())
                {
                    peek.draw(cx, d.kit, &ctx, rect);
                }
            }
            Modal::Usage => {
                let agent = self
                    .snap
                    .as_ref()
                    .map(|s| s.agent.clone())
                    .unwrap_or_default();
                let mut d = Draw {
                    kit: &mut self.modal_kit,
                    canvas: &mut self.modal_canvas,
                    look,
                    state: &mut self.modal_state,
                    owner: None,
                    now: now_seconds(),
                    area: self.area,
                    animating: false,
                    indicators: None,
                };
                usage_sheet(cx, &mut d, &agent, rect, bottom_inset);
            }
            Modal::Lightbox {
                source,
                export_available,
                export,
                view,
                ..
            } => {
                let texture = match source {
                    LightboxSource::Assistant { url, row, .. } => {
                        let core = scope
                            .data
                            .get::<UiContext>()
                            .map(|ui| ui.core.clone())
                            .or_else(|| self.core.clone());
                        let target = self.target.clone().unwrap_or_default();
                        match images::original_image(
                            cx,
                            core.as_ref(),
                            &target.host_id,
                            target.cwd.as_deref(),
                            url,
                            row,
                            None,
                        ) {
                            ImageState::Ready {
                                texture,
                                width,
                                height,
                                ..
                            } => Some((texture, width as f64, height as f64)),
                            _ => None,
                        }
                    }
                    LightboxSource::User {
                        entry,
                        index,
                        texture,
                    } => {
                        if texture.is_none() {
                            *texture = LightboxSource::user_image(entry, *index)
                                .and_then(|image| bridge::image_texture(cx, image, false));
                        }
                        texture.as_ref().map(|texture| {
                            let size = texture.get_format(cx).vec_width_height().unwrap_or((1, 1));
                            (texture.clone(), size.0 as f64, size.1 as f64)
                        })
                    }
                };
                let mut d = Draw {
                    kit: &mut self.modal_kit,
                    canvas: &mut self.modal_canvas,
                    look,
                    state: &mut self.modal_state,
                    owner: None,
                    now: now_seconds(),
                    area: self.area,
                    animating: false,
                    indicators: None,
                };
                let footer = MOBILE.then_some(LightboxFooter {
                    bottom_inset,
                    export: export_available.then_some(export),
                });
                lightbox(cx, &mut d, rect, texture, view, footer);
            }
            Modal::Subagent {
                label, provider, ..
            } => {
                let d = Draw {
                    kit: &mut self.modal_kit,
                    canvas: &mut self.modal_canvas,
                    look,
                    state: &mut self.modal_state,
                    owner: None,
                    now: now_seconds(),
                    area: self.area,
                    animating: false,
                    indicators: None,
                };
                d.kit.rect(cx, rect, rgba(0x73000000), 0.0);
                d.canvas.add_hit(rect, HitTarget::Chrome("scrim".into()));
                let h = rect.size.y * 0.92;
                let sheet = rect_xywh(rect.pos.x, rect.pos.y + rect.size.y - h, rect.size.x, h);
                d.kit.rect_full(
                    cx,
                    sheet,
                    p.surface0,
                    vec4(16.0, 16.0, 0.0, 0.0),
                    TRANSPARENT,
                    0.0,
                );
                if p.surface0.w >= 1.0 {
                    // Rounded corners and the translucent top scrim do not occlude.
                    crate::common::clock::occlude(
                        cx,
                        rect_xywh(
                            sheet.pos.x,
                            sheet.pos.y + 16.0,
                            sheet.size.x,
                            sheet.size.y - 16.0,
                        ),
                    );
                }
                d.canvas
                    .add_hit(sheet, HitTarget::Chrome("sheet:body".into()));
                // SheetContents header: provider icon, label, open-as-tab, close.
                let measurement =
                    RowMetrics::new(0.0, 0.0, 0.0).layout(sheet, 16.0, 16.0, 72.0, 8.0);
                let title = d.kit.layout_clamped(
                    cx,
                    Font::Medium,
                    look.ui(14.0),
                    1.3,
                    label,
                    measurement.title.size.x,
                    1,
                );
                let metrics = RowMetrics::new(laidout_size(&title).y, 0.0, 0.0);
                let header_h = metrics.height(52.0, 10.0, 32.0);
                let slots = metrics.layout(
                    rect_xywh(sheet.pos.x, sheet.pos.y, sheet.size.x, header_h),
                    16.0,
                    16.0,
                    72.0,
                    8.0,
                );
                let icon_rect = rect_xywh(
                    slots.leading.pos.x,
                    sheet.pos.y + (header_h - 16.0) * 0.5,
                    16.0,
                    16.0,
                );
                if !d.dry() {
                    let svg = bridge::provider_svg(&self.providers, provider);
                    ProviderIcon::paint(
                        &mut self.painter,
                        &mut self.provider_icon,
                        cx,
                        icon_rect,
                        provider,
                        svg.as_deref(),
                        p.muted,
                    );
                }
                d.kit
                    .draw_laidout(cx, Font::Medium, p.foreground, slots.title.pos, &title);
                let open = rect_xywh(
                    slots.trailing.pos.x,
                    sheet.pos.y + (header_h - 32.0) * 0.5,
                    32.0,
                    32.0,
                );
                let close = rect_xywh(
                    slots.trailing.pos.x + slots.trailing.size.x - 32.0,
                    open.pos.y,
                    32.0,
                    32.0,
                );
                for (r, icon, id) in [
                    (open, "maximize-2", "sheet:open-tab"),
                    (close, "x", "sheet:close"),
                ] {
                    let hovered = d.state.hover_hit.as_deref() == Some(id);
                    if hovered {
                        d.kit.rect(cx, r, p.surface2, 8.0);
                    }
                    d.kit.icon(
                        cx,
                        icon,
                        r,
                        16.0,
                        if hovered { p.foreground } else { p.muted },
                    );
                    d.canvas.add_hit(r, HitTarget::Chrome(id.into()));
                }
                let content = rect_xywh(
                    sheet.pos.x,
                    sheet.pos.y + header_h,
                    sheet.size.x,
                    (sheet.size.y - header_h - bottom_inset).max(1.0),
                );
                self.sheet_content = content;
                if let Some(panel) = self.sheet_panel.clone() {
                    let walk = Walk {
                        abs_pos: Some(content.pos),
                        margin: Margin::default(),
                        width: Size::Fixed(content.size.x),
                        height: Size::Fixed(content.size.y),
                    };
                    let _ = panel.draw_walk(cx, scope, walk);
                }
            }
        }
        self.modal = Some(modal);
    }
}

/// components/context-window-sheet.tsx: the agent's facts and usage in the
/// adaptive sheet (bottom sheet on compact, centered dialog elsewhere).
fn usage_sheet(cx: &mut Cx2d, d: &mut Draw, agent: &Value, rect: Rect, bottom_inset: f64) {
    let p = d.look.palette;
    d.kit.rect(cx, rect, rgba(0x73000000), 0.0);
    d.canvas.add_hit(rect, HitTarget::Chrome("scrim".into()));
    let usage = get(agent, "lastUsage");
    let model = get(agent, "model");
    let provider = get(agent, "provider");
    let omp_label;
    let provider = if provider == "omp" || get(agent, "providerFamily") == "omp" {
        let id = str_of(model).split_once('/').map_or("", |(id, _)| id);
        omp_label = Value::String(psess_protocol::providers::omp_usage_label(id));
        &omp_label
    } else {
        provider
    };
    let pairs: Vec<(String, &Value)> = vec![
        (t("agentPanel.usage.provider"), provider),
        (t("agentPanel.usage.model"), model),
        (t("agentPanel.usage.status"), get(agent, "status")),
        (t("agentPanel.usage.created"), get(agent, "createdAt")),
        (t("agentPanel.usage.updated"), get(agent, "updatedAt")),
        (
            t("agentPanel.usage.lastPrompt"),
            get(agent, "lastUserMessageAt"),
        ),
        (t("agentPanel.usage.inputTokens"), get(usage, "inputTokens")),
        (
            t("agentPanel.usage.cachedInput"),
            get(usage, "cachedInputTokens"),
        ),
        (
            t("agentPanel.usage.outputTokens"),
            get(usage, "outputTokens"),
        ),
        (
            t("agentPanel.usage.contextUsed"),
            get(usage, "contextWindowUsedTokens"),
        ),
        (
            t("agentPanel.usage.contextMaximum"),
            get(usage, "contextWindowMaxTokens"),
        ),
        (t("agentPanel.usage.cost"), get(usage, "totalCostUsd")),
    ];
    let title = t("agentPanel.usage.title");
    let runtime_label = t("agentPanel.usage.runtimeDetails");
    let compact = d.look.compact;
    let w = if compact {
        rect.size.x
    } else {
        rect.size.x.min(480.0) - 32.0
    };
    let base = d.look.ui(14.0);
    let paint = |cx: &mut Cx2d, d: &mut Draw, x: f64, y: f64| -> f64 {
        let mut cy = y + 16.0;
        d.kit.label(
            cx,
            Font::Semibold,
            d.look.ui(16.0),
            1.3,
            p.foreground,
            dvec2(x + 16.0, cy),
            &title,
            Some(w - 64.0),
        );
        cy += d.look.ui(16.0) * 1.3 + 16.0;
        for (label, value) in &pairs {
            if value.is_null() {
                continue;
            }
            let text = match value {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            };
            d.kit.label(
                cx,
                Font::Regular,
                base,
                1.4,
                p.muted,
                dvec2(x + 16.0, cy),
                label,
                Some(w * 0.45),
            );
            let laid = d.kit.layout(
                cx,
                Font::Regular,
                base,
                1.4,
                &text,
                Some(w * 0.5 - 16.0),
                0.0,
            );
            let s = laidout_size(&laid);
            let pos = dvec2(x + w - 16.0 - s.x, cy);
            d.kit
                .draw_laidout(cx, Font::Regular, p.foreground, pos, &laid);
            d.canvas.add_run(laid, pos, Some('\n'));
            cy += s.y.max(base * 1.4) + 8.0;
        }
        if let Some(error) = non_empty_str(get(agent, "lastError")) {
            let laid = d
                .kit
                .layout(cx, Font::Regular, base, 1.4, error, Some(w - 32.0), 0.0);
            let pos = dvec2(x + 16.0, cy);
            d.kit.draw_laidout(cx, Font::Regular, p.danger, pos, &laid);
            cy += laidout_size(&laid).y + 8.0;
            d.canvas.add_run(laid, pos, Some('\n'));
        }
        // Runtime details (ExpansionTile with JsonDetails).
        let expanded = d.state.is_expanded("usage:runtime", false);
        let header = rect_xywh(x + 16.0, cy, w - 32.0, 40.0);
        d.kit.label(
            cx,
            Font::Regular,
            base,
            1.4,
            p.foreground,
            dvec2(header.pos.x, cy + 10.0),
            &runtime_label,
            None,
        );
        d.kit.icon(
            cx,
            if expanded {
                "chevron-up"
            } else {
                "chevron-down"
            },
            rect_xywh(header.pos.x + header.size.x - 20.0, cy, 20.0, 40.0),
            16.0,
            p.muted,
        );
        d.canvas
            .add_hit(header, HitTarget::Toggle("usage:runtime".into()));
        cy += 40.0;
        if expanded {
            let blocks = vec![super::tools::DetailBlock::JsonBox(pretty(get(
                agent,
                "runtimeInfo",
            )))];
            cy += super::details::draw_details(
                cx,
                d,
                None,
                &blocks,
                false,
                false,
                "usage:runtime:json",
                x + 16.0,
                cy,
                w - 32.0,
                None,
                None,
            ) + 8.0;
        }
        cy + 16.0 - y
    };
    // The compact sheet's background runs to the bottom edge; its content ends above the inset.
    let content = d.measure(|d| paint(cx, d, 0.0, 0.0));
    let inset = if compact { bottom_inset } else { 0.0 };
    let h = (content + inset).min(rect.size.y * 0.9);
    let (x, y) = if compact {
        (rect.pos.x, rect.pos.y + rect.size.y - h)
    } else {
        (
            rect.pos.x + (rect.size.x - w) * 0.5,
            rect.pos.y + (rect.size.y - h) * 0.5,
        )
    };
    let radii = if compact {
        vec4(16.0, 16.0, 0.0, 0.0)
    } else {
        vec4(12.0, 12.0, 12.0, 12.0)
    };
    d.kit
        .rect_full(cx, rect_xywh(x, y, w, h), p.surface1, radii, p.border, 1.0);
    d.canvas.add_hit(
        rect_xywh(x, y, w, h),
        HitTarget::Chrome("sheet:body".into()),
    );
    let close = rect_xywh(x + w - 44.0, y + 8.0, 32.0, 32.0);
    let key = "usage:y".to_owned();
    let view = rect_xywh(x, y, w, (h - inset).max(0.0));
    let max_y = (content - view.size.y).max(0.0);
    d.state.extent_y.insert(key.clone(), max_y);
    let sy = d
        .state
        .scroll_y
        .get(&key)
        .copied()
        .unwrap_or(0.0)
        .clamp(0.0, max_y);
    if max_y > 0.0 {
        d.canvas.add_hit(view, HitTarget::ScrollY(key.clone()));
    }
    cx.begin_turtle(
        Walk {
            abs_pos: Some(view.pos),
            margin: Margin::default(),
            width: Size::Fixed(w),
            height: Size::Fixed(view.size.y.max(1.0)),
        },
        Layout::default(),
    );
    d.canvas.push_clip(view);
    paint(cx, d, x, y - sy);
    d.canvas.pop_clip();
    cx.end_turtle();
    super::scrollbar::draw(
        cx,
        d,
        view,
        None,
        None,
        Some(super::scrollbar::Axis {
            key: &key,
            offset: sy,
            max: max_y,
        }),
    );
    d.kit.icon(cx, "x", close, 18.0, p.muted);
    d.canvas
        .add_hit(close, HitTarget::Chrome("sheet:close".into()));
}

struct LightboxFooter<'a> {
    bottom_inset: f64,
    export: Option<&'a LightboxExport>,
}

/// components/attachment-lightbox.tsx: a 90% black backdrop over the image
/// fitted inside 16px padding and at most 960×640, zoom in / out / reset and
/// close 8px from the top-right corner; "Couldn't load image" on failure.
fn lightbox(
    cx: &mut Cx2d,
    d: &mut Draw,
    rect: Rect,
    image: Option<(Texture, f64, f64)>,
    view: &mut lightbox::View,
    footer: Option<LightboxFooter<'_>>,
) {
    let p = d.look.palette;
    d.kit.rect(cx, rect, rgba(0xe6000000), 0.0);
    let mut content = rect;
    let (status, footer_height) = if let Some(footer) = &footer {
        let status = match footer.export {
            Some(export) => export.status(),
            None => Some((t("message.attachments.lightbox.originalUnavailable"), false)),
        };
        let height = footer.bottom_inset + if footer.export.is_some() { 90.0 } else { 30.0 };
        content.size.y = (content.size.y - height).max(0.0);
        (status, height.min(rect.size.y))
    } else {
        (None, 0.0)
    };
    match image {
        Some((texture, w, h)) => {
            let r = view.layout(cx, content, w, h);
            cx.begin_turtle(
                Walk {
                    abs_pos: Some(content.pos),
                    margin: Margin::default(),
                    width: Size::Fixed(content.size.x),
                    height: Size::Fixed(content.size.y),
                },
                Layout::default(),
            );
            d.kit.texture(cx, r, &texture, 0.0);
            cx.end_turtle();
            d.canvas.add_hit(
                r.clip((content.pos, content.pos + content.size)),
                HitTarget::Chrome("lightbox:image".into()),
            );
        }
        None => {
            let text = t("message.attachments.imageLoadFailed");
            let s = d
                .kit
                .measure(cx, Font::Regular, d.look.ui(14.0), 1.4, &text, None);
            d.kit.label(
                cx,
                Font::Regular,
                d.look.ui(14.0),
                1.4,
                p.muted,
                content.center() - s * 0.5,
                &text,
                None,
            );
        }
    }
    let mut x = rect.pos.x + rect.size.x - 8.0;
    for (icon, id) in [
        ("x", "lightbox:close"),
        ("rotate-ccw", "lightbox:reset"),
        ("zoom-out", "lightbox:zoom-out"),
        ("zoom-in", "lightbox:zoom-in"),
    ] {
        x -= 36.0;
        let r = rect_xywh(x, rect.pos.y + 8.0, 32.0, 32.0);
        let hovered = d.state.hover_hit.as_deref() == Some(id);
        d.kit.rect(
            cx,
            r,
            if hovered {
                rgba(0x66ffffff)
            } else {
                rgba(0x33ffffff)
            },
            16.0,
        );
        d.kit.icon(cx, icon, r, 16.0, vec4(1.0, 1.0, 1.0, 1.0));
        d.canvas.add_hit(r, HitTarget::Chrome(id.into()));
        if id == "lightbox:close" {
            x -= 8.0;
        }
    }
    if let Some(footer) = footer {
        let top = content.pos.y + content.size.y;
        let area = rect_xywh(rect.pos.x, top, rect.size.x, footer_height);
        d.kit.rect(cx, area, rgba(0xe6000000), 0.0);
        d.canvas
            .add_hit(area, HitTarget::Chrome("lightbox:footer".into()));
        if let Some((status, error)) = &status {
            let size = d.look.ui(13.0);
            let width = (area.size.x - 24.0).max(0.0);
            let measured = d.kit.measure(cx, Font::Regular, size, 1.3, status, None).x;
            d.kit.label_line(
                cx,
                Font::Regular,
                size,
                1.3,
                if *error { p.danger } else { rgba(0xffffffff) },
                dvec2(area.center().x - measured.min(width) * 0.5, top + 8.0),
                status,
                width,
            );
        }
        if let Some(export) = footer.export {
            let y = top + 38.0;
            let buttons = [
                ("lightbox:save", "message.attachments.lightbox.saveImage"),
                #[cfg(not(target_arch = "wasm32"))]
                ("lightbox:share", "message.attachments.lightbox.share"),
            ];
            let count = buttons.len() as f64;
            let w = ((area.size.x - 32.0) / count).clamp(0.0, 156.0);
            let left = area.center().x - (w * count + 8.0 * (count - 1.0)) * 0.5;
            for (i, (id, key)) in buttons.into_iter().enumerate() {
                let button = rect_xywh(left + i as f64 * (w + 8.0), y, w, 44.0);
                let busy = export.busy();
                let hovered = d.state.hover_hit.as_deref() == Some(id);
                d.kit.rect(
                    cx,
                    button,
                    rgba(if hovered && !busy {
                        0x66ffffff
                    } else {
                        0x33ffffff
                    }),
                    8.0,
                );
                let label = t(key);
                let size = d.look.ui(14.0);
                let width = (w - 12.0).max(0.0);
                let measured = d.kit.measure(cx, Font::Medium, size, 1.3, &label, None);
                d.kit.label_line(
                    cx,
                    Font::Medium,
                    size,
                    1.3,
                    rgba(if busy { 0x99ffffff } else { 0xffffffff }),
                    button.center() - dvec2(measured.x.min(width), measured.y) * 0.5,
                    &label,
                    width,
                );
                if !busy {
                    d.canvas.add_hit(button, HitTarget::Chrome(id.into()));
                }
            }
        }
    }
}

impl ChatPanelRef {
    pub(crate) fn composer_consumes_escape(&self, cx: &Cx, event: &Event) -> bool {
        self.borrow().is_some_and(|panel| {
            panel.composer_shown()
                && panel
                    .composer
                    .as_composer_panel()
                    .consumes_escape(cx, event)
        })
    }

    pub fn open_background_work(&self, cx: &mut Cx, ui: &mut UiContext, target: &PanelTarget) {
        if let Some(mut panel) = self.borrow_mut()
            && panel.target.as_ref().is_some_and(|chat| {
                chat.host_id == target.server_id
                    && Some(&chat.agent_id) == target.id.as_ref()
                    && !chat.is_subagent()
            })
            && !matches!(panel.modal, Some(Modal::Track(TrackPanel::Background)))
        {
            if panel.track_anchors[TrackPanel::Background as usize].is_empty() {
                panel.pending_background = true;
                panel.redraw_chrome_part(cx, TRACKS);
            } else {
                panel.open_track(cx, ui, TrackPanel::Background);
            }
        }
    }

    pub fn set_target(&self, cx: &mut Cx, target: ChatTarget) {
        if let Some(mut inner) = self.borrow_mut() {
            inner.set_target(cx, target);
        }
    }

    pub fn set_visible(&self, cx: &mut Cx, visible: bool) {
        if let Some(mut inner) = self.borrow_mut() {
            inner.set_visible(cx, visible);
        }
    }

    pub(crate) fn release_field_focus(&self, cx: &mut Cx) -> [Option<WidgetUid>; 2] {
        let Some(mut panel) = self.borrow_mut() else {
            return [None; 2];
        };
        let find = panel.find_open.then(|| panel.release_find_focus(cx));
        let aside = panel.aside.open.then(|| {
            panel.aside.focus = false;
            panel.aside.focused = false;
            panel.aside_field.as_ptext_field().release_focus(cx);
            panel.aside_field.widget_uid()
        });
        [find, aside]
    }

    /// Closing one tab must not release a sheet or another tab with the same session key.
    pub(crate) fn release(&self, cx: &mut Cx) {
        if let Some(mut inner) = self.borrow_mut() {
            inner.set_visible(cx, false);
            inner.cancel_find_work(cx);
            inner.reveals.clear();
            inner.pending_fork = None;
            inner.replies = Rc::default();
            with_store(|store| store.release_view(cx, inner.uid));
            inner.ensured = false;
        }
    }

    pub fn set_focused(&self, cx: &mut Cx, focused: bool) {
        if let Some(mut inner) = self.borrow_mut() {
            inner.set_focused(cx, focused);
        }
    }

    /// The template nested subagent sheets are built from (a sheet's own
    /// panel gets its parent's, so a subagent opened inside it stacks).
    pub fn set_sheet_template(&self, ptr: Option<LivePtr>) {
        if let Some(mut inner) = self.borrow_mut() {
            inner.sheet_template = ptr;
        }
    }

    pub fn run_conversation_action(&self, cx: &mut Cx, action: &str) {
        if let Some(mut inner) = self.borrow_mut() {
            inner.run_conversation_action(cx, action);
        }
    }

    pub fn reveal_attention(&self, cx: &mut Cx) {
        if let Some(mut inner) = self.borrow_mut() {
            inner.reveal_attention(cx);
        }
    }
}

#[cfg(test)]
mod modal_layer_tests {
    use super::*;

    fn track_tick(motion: &mut TrackMotion, cx: &mut Cx, time: f64) -> bool {
        let set = [
            motion.presence.scheduled_frame(),
            motion.peer.scheduled_frame(),
        ]
        .into_iter()
        .flatten()
        .collect();
        let event = Event::NextFrame(NextFrameEvent {
            frame: 0,
            time,
            set,
        });
        crate::common::transition::begin_event(&event);
        motion.advance(cx, &event)
    }

    #[test]
    fn track_popover_opens_switches_in_place_and_closes() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut motion = TrackMotion::default();
        let size = dvec2(420.0, 100.0);
        use TrackPanel::{Subagents, Tasks};

        motion.show(&mut cx, Tasks, false);
        assert_eq!(motion.visual(Tasks, size).opacity, 0.0);
        assert!(motion.needs_capture());
        track_tick(&mut motion, &mut cx, 0.0);
        track_tick(&mut motion, &mut cx, 1.0);
        assert_eq!(motion.visual(Tasks, size).opacity, 1.0);
        assert!(!motion.needs_capture());

        motion.show(&mut cx, Subagents, false);
        assert_eq!(motion.panel, Some(Subagents));
        assert_eq!(motion.anchor, Some(Tasks));
        assert_eq!(motion.pair, Some((Tasks, Subagents)));
        assert_eq!(motion.visual(Tasks, size).opacity, 1.0);
        assert_eq!(motion.visual(Subagents, size).opacity, 0.0);
        track_tick(&mut motion, &mut cx, 2.0);
        track_tick(&mut motion, &mut cx, 2.05);
        assert!(motion.visual(Tasks, size).opacity < 1.0);
        let elapsed = motion.peer.value();
        let outgoing = motion.visual(Tasks, size);
        let incoming = motion.visual(Subagents, size);
        motion.show(&mut cx, Tasks, false);
        assert_eq!(motion.panel, Some(Tasks));
        assert_eq!(motion.peer.value(), elapsed);
        assert_eq!(motion.visual(Tasks, size), outgoing);
        assert_eq!(motion.visual(Subagents, size), incoming);
        track_tick(&mut motion, &mut cx, 2.05);
        track_tick(&mut motion, &mut cx, 3.0);
        assert_eq!(motion.visual(Tasks, size).opacity, 1.0);
        assert_eq!(motion.visual(Subagents, size).opacity, 0.0);

        motion.close(&mut cx);
        assert!(!motion.open);
        assert!(motion.needs_capture());
        track_tick(&mut motion, &mut cx, 4.0);
        track_tick(&mut motion, &mut cx, 5.0);
        assert_eq!(motion.visual(Tasks, size).opacity, 0.0);
        assert!(!motion.needs_capture());
        assert!(motion.presence.scheduled_frame().is_none());
        assert!(motion.peer.scheduled_frame().is_none());
        assert!(!track_tick(&mut motion, &mut cx, 6.0));
    }

    #[test]
    fn track_switch_to_third_pill_before_the_first_crossfade_finishes() {
        use TrackPanel::{Background, Subagents, Tasks};
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut motion = TrackMotion::default();
        motion.show(&mut cx, Background, false);
        track_tick(&mut motion, &mut cx, 0.0);
        track_tick(&mut motion, &mut cx, 1.0);
        motion.show(&mut cx, Tasks, false);
        motion.show(&mut cx, Subagents, false);
        assert_eq!(motion.pair, Some((Background, Subagents)));
        track_tick(&mut motion, &mut cx, 2.0);
        track_tick(&mut motion, &mut cx, 3.0);
        let size = dvec2(420.0, 100.0);
        assert_eq!(motion.visual(Subagents, size).opacity, 1.0);
        assert_eq!(motion.visual(Background, size).opacity, 0.0);
    }

    #[test]
    fn track_bottom_sheet_reopens_from_mid_close_without_jump_or_idle_frames() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut motion = TrackMotion::default();
        let panel = TrackPanel::Tasks;
        let size = dvec2(390.0, 200.0);

        motion.show(&mut cx, panel, true);
        assert_eq!(motion.visual(panel, size).offset.y, size.y);
        assert!(!motion.needs_capture());
        track_tick(&mut motion, &mut cx, 0.0);
        track_tick(&mut motion, &mut cx, 1.0);
        assert_eq!(motion.visual(panel, size).offset.y, 0.0);
        assert!(motion.presence.scheduled_frame().is_none());

        motion.close(&mut cx);
        track_tick(&mut motion, &mut cx, 2.0);
        track_tick(&mut motion, &mut cx, 2.08);
        let closing = motion.visual(panel, size);
        assert!((0.0..size.y).contains(&closing.offset.y));
        assert!(!motion.open);
        motion.show(&mut cx, panel, true);
        assert!(motion.open);
        assert_eq!(motion.visual(panel, size), closing);
        track_tick(&mut motion, &mut cx, 2.08);
        track_tick(&mut motion, &mut cx, 3.0);
        assert_eq!(motion.visual(panel, size).offset.y, 0.0);

        motion.close(&mut cx);
        track_tick(&mut motion, &mut cx, 4.0);
        track_tick(&mut motion, &mut cx, 5.0);
        assert_eq!(motion.visual(panel, size).offset.y, size.y);
        assert!(motion.presence.scheduled_frame().is_none());
        assert!(!track_tick(&mut motion, &mut cx, 6.0));
    }

    #[test]
    fn cached_tool_sheet_stays_above_streaming_subagent() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        makepad_draw::live_design(&mut cx);
        makepad_draw::shader::draw_trapezoid::DrawTrapezoidVector::register_main_module(&mut cx);
        cx.live_expand();
        let pass = Pass::new(&mut cx);
        let size = dvec2(100.0, 100.0);
        pass.set_size(&mut cx, size);
        let bounds = rect_xywh(0.0, 0.0, size.x, size.y);
        let viewport = rect_xywh(0.0, 20.0, size.x, 80.0);
        let overlay = Overlay::new(&mut cx);
        let mut window = DrawList2d::new(&mut cx);
        let mut subagent = DrawList2d::new(&mut cx);
        let mut subagent_content = DrawList2d::new(&mut cx);
        let mut stream = DrawList2d::new(&mut cx);
        let mut tool = DrawList2d::new(&mut cx);
        let mut tool_content = DrawList2d::new(&mut cx);
        // A retained list with a draw item can replay rather than repaint.
        let mut detail = DrawList2d::new(&mut cx);
        let mut detail_area = Area::Empty;
        let window_id = window.draw_list_id();
        let stream_id = stream.draw_list_id();
        let detail_id = detail.draw_list_id();

        fn paint_order(cx: &Cx, id: DrawListId, order: &mut Vec<DrawListId>) {
            order.push(id);
            let items = &cx.draw_lists[id].draw_items;
            for i in 0..items.len() {
                if let Some(child) = items[i].sub_list() {
                    paint_order(cx, child, order);
                }
            }
        }

        // Open both sheets, repaint just the parent window, then repaint the child's stream.
        // Neither subsequent repaint should change sheet order or repaint the tool itself.
        for (dirty, draws_stream) in [(detail_id, true), (window_id, false), (stream_id, true)] {
            {
                let mut event = DrawEvent::default();
                event.redraw_list(dirty);
                let mut draw = CxDraw::new(&mut cx, &event);
                draw.begin_pass(&pass, Some(1.0));
                window.begin_always(&mut draw);
                let mut cx = Cx2d::new(&mut draw);
                overlay.begin(&mut cx);
                subagent.begin_overlay_last(&mut cx);
                cx.begin_pass_sized_turtle(Layout::flow_overlay());
                let repaint = subagent_content
                    .begin(&mut cx, Walk::abs_rect(bounds))
                    .is_ok();
                assert_eq!(repaint, draws_stream);
                if repaint {
                    cx.begin_turtle(Walk::abs_rect(viewport), Layout::flow_overlay());
                    stream.begin_always(&mut cx);
                    stream.end(&mut cx);
                    tool.begin_overlay_last(&mut cx);
                    cx.begin_pass_sized_turtle(Layout::flow_overlay());
                    if tool_content.begin(&mut cx, Walk::abs_rect(bounds)).is_ok() {
                        assert_eq!(dirty, detail_id);
                        detail.begin_always(&mut cx);
                        cx.add_aligned_rect_area(&mut detail_area, bounds);
                        detail.end(&mut cx);
                        tool_content.end(&mut cx);
                    }
                    cx.end_pass_sized_turtle();
                    tool.end(&mut cx);
                    cx.end_turtle();
                    subagent_content.end(&mut cx);
                }
                cx.end_pass_sized_turtle();
                subagent.end(&mut cx);
                overlay.end(&mut cx);
                window.end(&mut cx);
                cx.end_pass(&pass);
            }

            let mut order = Vec::new();
            paint_order(&cx, window_id, &mut order);
            order.retain(|id| *id == stream_id || *id == detail_id);
            assert_eq!(order, [stream_id, detail_id], "dirty list: {dirty:?}");
            assert_eq!(detail_area.clipped_rect(&cx), bounds);
        }
    }
}

#[cfg(test)]
mod reading_hold_tests {
    use super::*;

    #[cfg(target_os = "linux")]
    fn with_native_panel(run: impl FnOnce(Cx, ChatPanel, UiContext)) {
        use psess_gui_core::{CoreConfig, GuiCore};

        let dir = std::env::temp_dir().join(format!("psess-chat-handoff-{}", uuid::Uuid::new_v4()));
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
        let mut cx = Cx::new(Box::new(|_, _| {}));
        ChatPanel::register_main_module(&mut cx);
        crate::app::live_design(&mut cx);
        cx.live_expand();
        cx.live_scan_dependencies();
        cx.native_load_dependencies();
        let module = ChatPanel::live_type_info(&mut cx).module_id;
        let panel = ChatPanel::new_from_module(&mut cx, module, live_id!(ChatPanelRoot)).unwrap();
        run(cx, panel, ui);
        drop(core);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(target_os = "linux")]
    fn painter(cx: &mut Cx) -> impl FnMut(&mut Cx, &mut ChatPanel, &mut UiContext) + use<> {
        let mut paint = resizable_painter(cx);
        move |cx, panel, ui| paint(cx, panel, ui, dvec2(420.0, 760.0))
    }

    #[cfg(target_os = "linux")]
    fn resizable_painter(
        cx: &mut Cx,
    ) -> impl FnMut(&mut Cx, &mut ChatPanel, &mut UiContext, DVec2) + use<> {
        let pass = Pass::new(cx);
        let mut window = DrawList2d::new(cx);
        let overlay = Overlay::new(cx);
        move |cx, panel, ui, size| {
            pass.set_size(cx, size);
            let mut event = DrawEvent::default();
            event.redraw_all = true;
            let mut draw = CxDraw::new(cx, &event);
            draw.begin_pass(&pass, Some(1.0));
            window.begin_always(&mut draw);
            let mut draw = Cx2d::new(&mut draw);
            overlay.begin(&mut draw);
            draw.begin_pass_sized_turtle(Layout::flow_overlay());
            let _ = panel.draw_walk(&mut draw, &mut Scope::with_data(ui), Walk::fill());
            draw.end_pass_sized_turtle();
            overlay.end(&mut draw);
            window.end(&mut draw);
            draw.end_pass(&pass);
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn failed_side_commands_retain_the_draft_and_late_errors_do_not_clear_a_retry() {
        with_native_panel(|mut cx, mut panel, mut ui| {
            let target = ChatTarget {
                host_id: "host".into(),
                agent_id: "retry".into(),
                ..Default::default()
            };
            let key = target.key();
            panel.set_target(&mut cx, target);
            panel.set_visible(&mut cx, true);
            panel.ensure_session(&mut cx, &mut ui, true);
            with_store(|store| {
                let session = store.sessions.get_mut(&key).unwrap();
                session.agent = Arc::new(json!({
                    "provider":"omp", "status":"idle", "capabilities":{"supportsSideQuestions":true}
                }));
                session.hydrated = true;
                session.touch();
            });
            painter(&mut cx)(&mut cx, &mut panel, &mut ui);
            panel.aside_field.set_text(&mut cx, "why");
            panel.aside.has_text = true;
            panel.aside.quote = Some("selection".into());
            panel.aside.new_topic = true;
            panel.host.connected = true;
            panel.ask_aside(&mut cx, &mut ui);
            let first = panel.aside.pending.as_ref().unwrap().message_id;
            let failed = || Completion {
                kind: ActionKind::SideQuestion { message_id: first },
                result: Ok(json!({"error":"could not send"})),
            };
            panel.on_completion(&mut cx, &mut ui, failed());
            assert_eq!(panel.aside.error.as_deref(), Some("could not send"));
            assert_eq!(panel.aside_field.text(), "why");
            assert_eq!(panel.aside.quote.as_deref(), Some("selection"));
            assert!(panel.aside.new_topic && !panel.aside.busy());
            panel.ask_aside(&mut cx, &mut ui);
            panel.on_completion(&mut cx, &mut ui, failed());
            assert!(panel.aside.busy() && panel.aside.error.is_none());
            panel.aside_field.set_text(&mut cx, "next question");
            with_store(|store| {
                let session = store.sessions.get_mut(&key).unwrap();
                session.timeline = Rc::new(vec![Rc::new(json!({
                    "seqStart":1, "seqEnd":1, "item":{
                        "type":"tool_call", "callId":"omp-btw:a:0", "status":"completed",
                        "metadata":{"source":"omp_btw","recordId":"a"},
                        "detail":{"label":"why\n\n> selection","text":"answer"}
                    }
                }))]);
                session.touch();
            });
            panel.refresh_snapshot(&mut cx);
            assert!(!panel.aside.busy());
            assert_eq!(panel.aside_field.text(), "next question");
            assert!(!panel.aside.open && panel.aside.unread);
            with_store(|store| store.release_view(&mut cx, panel.uid));
        });
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn compact_composer_explains_a_blocked_send_and_keeps_the_draft_until_ready() {
        use crate::features::composer::{service, ui::panel::Item};

        with_native_panel(|mut cx, mut panel, mut ui| {
            ui.compact = true;
            ui.state = Arc::new(psess_gui_core::CoreState::new(json!({
                "hosts":[{"serverId":"host","status":"connected"}]
            })));
            service::with(|svc| {
                svc.drafts.load(&json!({}));
                svc.handle_core_events(&mut cx, &mut ui);
            });
            panel.set_target(
                &mut cx,
                ChatTarget {
                    host_id: "host".into(),
                    agent_id: "return".into(),
                    ..Default::default()
                },
            );
            panel.set_visible(&mut cx, true);
            panel.ensure_session(&mut cx, &mut ui, true);
            let update = |panel: &ChatPanel, cx: &mut Cx, ui: &mut UiContext, agent: Value| {
                panel.with_session(cx, ui, |session, io| {
                    session.on_event(io, &json!({"type":"agent_update","payload":{"kind":"upsert","agent":agent}}));
                    session.project();
                }).unwrap();
            };
            update(
                &panel,
                &mut cx,
                &mut ui,
                json!({
                    "id":"return","provider":"omp","status":"idle","snapshotAvailability":"last_persisted"
                }),
            );
            let mut paint = painter(&mut cx);
            paint(&mut cx, &mut panel, &mut ui);
            let composer = panel.composer.as_composer_panel();
            composer.insert_quote(&mut cx, &mut ui, "이어서 진행해".into());
            paint(&mut cx, &mut panel, &mut ui);
            let waiting_height = panel.composer.area().rect(&cx).size.y;
            assert!(
                composer
                    .borrow()
                    .unwrap()
                    .st
                    .hits
                    .rect_of(&Item::Send)
                    .is_none()
            );

            update(
                &panel,
                &mut cx,
                &mut ui,
                json!({"id":"return","provider":"omp","status":"idle"}),
            );
            paint(&mut cx, &mut panel, &mut ui);
            let inner = composer.borrow().unwrap();
            assert_eq!(inner.input.text_ref(), "이어서 진행해");
            assert!(inner.st.hits.rect_of(&Item::Send).is_some());
            assert!(panel.composer.area().rect(&cx).size.y < waiting_height);
            with_store(|store| store.release_view(&mut cx, panel.uid));
        });
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn first_compact_frame_hits_the_toolbar_at_the_visible_pane_bottom() {
        use crate::features::composer::ui::panel::Item;

        with_native_panel(|mut cx, mut panel, mut ui| {
            // No disconnect callout between the stream and the composer.
            ui.state = Arc::new(psess_gui_core::CoreState::new(json!({
                "hosts":[{"serverId":"host","status":"connected"}]
            })));
            let target = ChatTarget {
                host_id: "host".into(),
                agent_id: "resize".into(),
                ..Default::default()
            };
            let key = target.key();
            panel.set_target(&mut cx, target);
            panel.set_visible(&mut cx, true);
            panel.ensure_session(&mut cx, &mut ui, true);
            with_store(|store| {
                let session = store.sessions.get_mut(&key).unwrap();
                session.agent = Arc::new(json!({
                    "provider":"omp", "status":"idle", "capabilities":{"supportsSideQuestions":true}
                }));
                session.touch();
            });
            let mut paint = resizable_painter(&mut cx);
            ui.compact = false;
            paint(&mut cx, &mut panel, &mut ui, dvec2(1560.0, 900.0));
            ui.compact = true;
            paint(&mut cx, &mut panel, &mut ui, dvec2(415.0, 783.0));

            let composer = panel.composer.as_composer_panel();
            let inner = composer.borrow().unwrap();
            let area = panel.composer.area().rect(&cx);
            assert_eq!(
                inner.st.hits.at(dvec2(92.0, 745.0)),
                Some(Item::SideQuestions)
            );
            assert!(
                inner
                    .st
                    .input_clip
                    .contains(inner.input.area().rect(&cx).center())
            );
            assert!((area.pos.y - panel.stream_rect.pos.y - panel.stream_rect.size.y).abs() < 0.5);
            with_store(|store| store.release_view(&mut cx, panel.uid));
        });
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn selection_scroll_rejects_a_recycled_portal_slot_even_if_the_old_row_survives() {
        with_native_panel(|mut cx, mut panel, mut ui| {
            panel.sticky = false;
            panel.items = ["new", "selected"]
                .into_iter()
                .map(|id| RowItem {
                    id: id.into(),
                    kind: RowKind::Inset(50.0),
                })
                .collect();
            panel.row_state("selected").borrow_mut().selection = Some((0, 2));
            let event = |index| ChatRowEvent {
                panel: 0,
                row: "selected".into(),
                kind: RowEventKind::SelectionScroll { index, delta: 10.0 },
            };
            panel.on_row_event(&mut cx, &mut ui, event(0));
            assert!(!panel.reader_scrolled);
            panel.on_row_event(&mut cx, &mut ui, event(1));
            assert!(panel.reader_scrolled);
        });
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn touch_selection_can_quote_a_word_or_message_without_sending() {
        use makepad_widgets::makepad_draw::event::{
            LongPressEvent, TouchPoint, TouchState, TouchUpdateEvent,
        };

        with_native_panel(|mut cx, mut panel, mut ui| {
            let target = ChatTarget {
                host_id: "host".into(),
                agent_id: "selection".into(),
                tab_key: "selection-tab".into(),
                ..Default::default()
            };
            ui.compact = true;
            ui.window_id = "selection-window".into();
            ui.tab_key = Some(target.tab_key.clone());
            let key = target.key();
            panel.set_target(&mut cx, target);
            panel.set_visible(&mut cx, true);
            panel.ensure_session(&mut cx, &mut ui, true);
            let message = "explain this word";
            with_store(|store| {
                let session = store.sessions.get_mut(&key).unwrap();
                session.agent = Arc::new(json!({
                    "provider":"omp", "status":"idle", "capabilities":{"supportsSideQuestions":true}
                }));
                session.timeline = Rc::new(vec![Rc::new(json!({
                    "seqStart":1, "seqEnd":1, "item":{"type":"user_message","text":message}
                }))]);
                session.touch();
            });
            let mut paint = resizable_painter(&mut cx);
            paint(&mut cx, &mut panel, &mut ui, dvec2(415.0, 783.0));
            let index = panel
                .items
                .iter()
                .position(|row| row.seq() == Some(1))
                .unwrap();
            let (_, widget) = panel.list.as_portal_list().get_item(index).unwrap();
            let abs = widget.as_chat_row().text_point(3).unwrap();
            let other = widget.as_chat_row().text_point(10).unwrap();
            let state = panel.row_states[&panel.items[index].id].clone();
            assert!(widget.area().clipped_rect(&cx).contains(abs));
            let entry = panel.entry_of(&panel.items[index].id);
            let window_id = WindowId(0, 0);
            let touch = |state, time, abs| {
                Event::TouchUpdate(TouchUpdateEvent {
                    window_id,
                    time,
                    cancelled: false,
                    modifiers: Default::default(),
                    touches: vec![TouchPoint {
                        uid: 1,
                        state,
                        time,
                        abs,
                        radius: DVec2::default(),
                        force: 1.0,
                        rotation_angle: 0.0,
                        handled: Cell::default(),
                        sweep_lock: Cell::default(),
                    }],
                })
            };
            let mut dispatch = |event: Event| {
                let mut scope = Scope::with_data(&mut ui);
                let actions = cx.capture_actions(|cx| panel.handle_event(cx, &event, &mut scope));
                if !actions.is_empty() {
                    panel.handle_event(&mut cx, &Event::Actions(actions), &mut scope);
                }
                if let Event::TouchUpdate(update) = &event
                    && matches!(update.touches[0].state, TouchState::Move)
                {
                    assert_eq!(update.touches[0].handled.get(), widget.area());
                }
                // Direct widget dispatch bypasses the platform's end-of-touch
                // release. The next tap needs its own capture and start time.
                if matches!(&event, Event::TouchUpdate(update) if matches!(update.touches[0].state, TouchState::Stop))
                {
                    cx.fingers = Default::default();
                }
            };
            dispatch(touch(TouchState::Start, 1.0, abs));
            dispatch(Event::LongPress(LongPressEvent {
                window_id,
                abs,
                uid: 1,
                time: 1.6,
            }));
            // Moving away and back must retain the whole held word, even if
            // the recognizer also reports stationary touch updates.
            dispatch(touch(TouchState::Move, 1.61, abs));
            dispatch(touch(TouchState::Move, 1.63, other));
            assert_eq!(state.borrow().selection, Some((0, "explain this".len())));
            dispatch(touch(TouchState::Move, 1.65, abs));
            dispatch(touch(TouchState::Stop, 1.7, abs));
            assert!(overlay::take_requests("selection-window").is_empty());
            dispatch(touch(TouchState::Start, 2.0, abs));
            dispatch(touch(TouchState::Stop, 2.1, abs));
            let request = overlay::take_requests(&ui.window_id)
                .pop()
                .expect("selection menu");
            panel.on_overlay(
                &mut cx,
                &mut ui,
                request.id,
                &json!({"value":"ask-selection"}),
            );
            assert_eq!(panel.aside.quote.as_deref(), Some("explain"));
            assert!(panel.aside.modal());
            panel.aside_field.set_text(&mut cx, "draft");
            ui.compact = false;
            paint(&mut cx, &mut panel, &mut ui, dvec2(1560.0, 900.0));
            assert!(panel.aside.open && !panel.aside.sheet);
            assert!(!overlay::window_modal_open(&ui.window_id));
            let menu = ContextMenu::text(
                Some(
                    context_menu::CopiedSelection {
                        text: "explain".into(),
                        html: Some("<p>explain</p>".into()),
                    }
                    .into(),
                ),
                entry,
                true,
                None,
            )
            .unwrap();
            let id = menu.show(&mut ui, abs);
            panel.asks.insert(id, Ask::Context(menu));
            panel.on_overlay(&mut cx, &mut ui, id, &json!({"value":"ask-message"}));
            assert_eq!(panel.aside.quote.as_deref(), Some(message));
            ui.compact = true;
            paint(&mut cx, &mut panel, &mut ui, dvec2(415.0, 783.0));
            assert!(panel.aside.modal() && overlay::window_modal_open(&ui.window_id));
            assert_eq!(panel.aside_field.text(), "draft");
            assert!(panel.aside.pending.is_none());
            panel.close_aside(&mut cx, &mut ui);
            assert!(!overlay::window_modal_open(&ui.window_id));
            overlay::take_requests(&ui.window_id);
            with_store(|store| store.release_view(&mut cx, panel.uid));
        });
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn chat_context_menu_copies_the_selected_fragment_or_the_full_assistant_source() {
        with_native_panel(|_, _, mut ui| {
            use crate::features::timeline::markdown;
            let source = "# **Heading**";
            let message = Rc::new(json!({"item":{"type":"assistant_message","text":source}}));
            let mut selection = None;
            markdown::view::font_epoch_tests::with_native_draw(|draw, d, opts| {
                markdown::draw(draw, d, opts, source, 0.0, 0.0, 400.0, true, false);
                d.canvas.selection = Some((1, 4));
                selection = context_menu::CopiedSelection::capture(d.canvas);
            });
            for (action, expected_text, expected_html) in [
                ("selection", "ead", "<h1><strong>ead</strong></h1>"),
                (
                    "message",
                    "# **Heading**",
                    "<h1><strong>Heading</strong></h1>",
                ),
            ] {
                let menu = ContextMenu::text(selection.clone(), Some(message.clone()), false, None)
                    .unwrap();
                menu.select(&mut ui, action);
                assert!(
                    matches!(ui.effects.as_slice(), [UiEffect::CopyHtml { text, html }] if text == expected_text && html == expected_html)
                );
                ui.effects.clear();
            }
        });
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_mouse_drag_out_of_a_link_and_back_selects_without_following_it() {
        with_native_panel(|mut cx, mut panel, mut ui| {
            let target = ChatTarget {
                host_id: "host".into(),
                agent_id: "link-drag".into(),
                tab_key: "link-drag".into(),
                ..Default::default()
            };
            ui.tab_key = Some(target.tab_key.clone());
            let key = target.key();
            panel.set_target(&mut cx, target);
            panel.set_visible(&mut cx, true);
            panel.ensure_session(&mut cx, &mut ui, true);
            let url = "https://example.org/guide";
            with_store(|store| {
                let session = store.sessions.get_mut(&key).unwrap();
                session.timeline = Rc::new(vec![Rc::new(json!({
                    "seqStart":1, "seqEnd":1, "turnId":"t",
                    "item":{"type":"user_message","text":format!("see {url}")}
                }))]);
                session.touch();
            });
            painter(&mut cx)(&mut cx, &mut panel, &mut ui);
            let index = panel
                .items
                .iter()
                .position(|row| row.seq() == Some(1))
                .unwrap();
            let (_, widget) = panel.list.as_portal_list().get_item(index).unwrap();
            let state = panel.row_states[&panel.items[index].id].clone();
            let link = widget.as_chat_row().link_point(&cx, url).unwrap();
            let start = widget.as_chat_row().text_point(1).unwrap();
            let window_id = WindowId(0, 0);
            let button = MouseButton::PRIMARY;
            cx.fingers.first_mouse_button = Some((button, window_id));
            ui.effects.clear();
            let mut dispatch = |event: Event| {
                let mut scope = Scope::with_data(&mut ui);
                let actions = cx.capture_actions(|cx| panel.handle_event(cx, &event, &mut scope));
                if !actions.is_empty() {
                    panel.handle_event(&mut cx, &Event::Actions(actions), &mut scope);
                }
            };
            dispatch(Event::MouseDown(MouseDownEvent {
                abs: link,
                button,
                window_id,
                modifiers: Default::default(),
                handled: Cell::default(),
                time: 1.0,
            }));
            dispatch(Event::MouseMove(MouseMoveEvent {
                abs: start,
                window_id,
                modifiers: Default::default(),
                handled: Cell::default(),
                time: 1.1,
            }));
            let (anchor, head) = state.borrow().selection.expect("reverse selection");
            assert!(anchor > "see ".len());
            assert_eq!(head, 1);
            dispatch(Event::MouseUp(MouseUpEvent {
                abs: link,
                button,
                window_id,
                modifiers: Default::default(),
                time: 1.2,
            }));
            assert!(!ui.effects.iter().any(|effect| matches!(
                effect,
                UiEffect::OpenExternal { .. } | UiEffect::OpenFileLink { .. }
            )));
            with_store(|store| store.release_view(&mut cx, panel.uid));
        });
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn holding_a_link_opens_its_menu_once_and_never_follows_on_release() {
        use makepad_widgets::makepad_draw::event::{
            LongPressEvent, TouchPoint, TouchState, TouchUpdateEvent,
        };
        // Zero is a real finger ID, not a wildcard. A cancelled touch has
        // no recognizer event and must not become a short tap.
        for gesture_id in [Some(1), Some(0), None] {
            with_native_panel(|mut cx, mut panel, mut ui| {
                let chat = ChatTarget {
                    host_id: "host".into(),
                    agent_id: "hold".into(),
                    tab_key: "held-tab".into(),
                    ..Default::default()
                };
                ui.tab_key = Some(chat.tab_key.clone());
                ui.window_id = "hold-window".into();
                let key = chat.key();
                panel.set_target(&mut cx, chat);
                panel.set_visible(&mut cx, true);
                panel.ensure_session(&mut cx, &mut ui, true);
                let url = "https://example.org/guide_(2)?q=%2F#목차";
                with_store(|store| {
                    let session = store.sessions.get_mut(&key).unwrap();
                    session.timeline = Rc::new(vec![Rc::new(json!({
                        "seqStart":1, "seqEnd":1, "turnId":"t",
                        "item":{"type":"user_message","text":format!("확인 ({url}).")}
                    }))]);
                    session.touch();
                });
                painter(&mut cx)(&mut cx, &mut panel, &mut ui);
                let index = panel
                    .items
                    .iter()
                    .position(|row| row.seq() == Some(1))
                    .unwrap();
                let (_, widget) = panel.list.as_portal_list().get_item(index).unwrap();
                let abs = widget
                    .as_chat_row()
                    .link_point(&cx, url)
                    .expect("visible URL without sentence punctuation");
                let window_id = WindowId(0, 0);
                let touch = |state, time| {
                    Event::TouchUpdate(TouchUpdateEvent {
                        window_id,
                        time,
                        cancelled: gesture_id.is_none() && matches!(state, TouchState::Stop),
                        modifiers: Default::default(),
                        touches: vec![TouchPoint {
                            uid: gesture_id.unwrap_or(1),
                            state,
                            time,
                            abs,
                            radius: DVec2::default(),
                            force: 1.0,
                            rotation_angle: 0.0,
                            handled: Cell::default(),
                            sweep_lock: Cell::default(),
                        }],
                    })
                };
                ui.effects.clear();
                let mut dispatch = |event: Event| {
                    let mut scope = Scope::with_data(&mut ui);
                    let actions =
                        cx.capture_actions(|cx| panel.handle_event(cx, &event, &mut scope));
                    if !actions.is_empty() {
                        panel.handle_event(&mut cx, &Event::Actions(actions), &mut scope);
                    }
                };
                dispatch(touch(TouchState::Start, 1.0));
                if let Some(uid) = gesture_id {
                    dispatch(Event::LongPress(LongPressEvent {
                        window_id,
                        abs,
                        uid,
                        time: 1.6,
                    }));
                }
                dispatch(touch(
                    TouchState::Stop,
                    if gesture_id.is_some() { 1.7 } else { 1.2 },
                ));
                assert!(
                    !ui.effects.iter().any(|effect| matches!(
                        effect,
                        UiEffect::OpenExternal { .. }
                            | UiEffect::OpenFileLink { .. }
                            | UiEffect::CopyText { .. }
                    )),
                    "a hold or cancellation must not activate the link: {:?}",
                    ui.effects
                );
                ui.effects.clear();
                let menus = overlay::take_requests(&ui.window_id);
                if gesture_id.is_some() {
                    assert_eq!(menus.len(), 1);
                    assert_eq!(menus[0].owner, "held-tab");
                    panel.on_overlay(&mut cx, &mut ui, menus[0].id, &json!({"value":"address"}));
                    assert!(
                        matches!(ui.effects.as_slice(), [UiEffect::CopyText {text, ..}] if text == url)
                    );
                } else {
                    assert!(menus.is_empty());
                }
                with_store(|store| store.release_view(&mut cx, panel.uid));
            });
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn link_menu_keeps_the_original_destination_and_discards_stale_answers() {
        use super::super::links::FileLinkSourceType;
        with_native_panel(|mut cx, mut panel, mut ui| {
            let mut target = ChatTarget {
                host_id: "source".into(),
                agent_id: "chat".into(),
                workspace_id: "workspace".into(),
                cwd: Some("/project".into()),
                tab_key: "chat".into(),
                ..Default::default()
            };
            panel.set_target(&mut cx, target.clone());
            panel.set_visible(&mut cx, true);
            ui.window_id = "link-menu-window".into();
            let show = |panel: &mut ChatPanel, cx: &mut Cx, ui: &mut UiContext, href: &str| {
                panel.on_row_event(
                    cx,
                    ui,
                    ChatRowEvent {
                        panel: panel.uid,
                        row: "row".into(),
                        kind: RowEventKind::ContextMenu {
                            at: dvec2(20., 30.),
                            selection: None,
                            link: Some(HitTarget::Link {
                                kind: FileLinkSourceType::Markdown,
                                href: href.into(),
                                text: "한글 문서".into(),
                            }),
                        },
                    },
                );
                assert!(
                    ui.effects
                        .iter()
                        .all(|e| matches!(e, UiEffect::RedrawOverlays)),
                    "unexpected activation: {:?}",
                    ui.effects
                );
                ui.effects.clear();
                overlay::take_requests(&ui.window_id).pop().unwrap().id
            };
            let url = "https://example.org/path%20name?lang=ko&n=1#item";
            let file = "src/a%20b.rs#L5-L8";
            for (href, key, text) in [
                (url, "address", url),
                (url, "label", "한글 문서"),
                (file, "address", file),
                (file, "path", "/project/src/a b.rs"),
            ] {
                let id = show(&mut panel, &mut cx, &mut ui, href);
                panel.on_overlay(&mut cx, &mut ui, id, &json!({"value":key}));
                assert!(
                    matches!(ui.effects.as_slice(), [UiEffect::CopyText {text: value, ..}] if value == text)
                );
                ui.effects.clear();
            }
            let id = show(&mut panel, &mut cx, &mut ui, file);
            panel.on_overlay(&mut cx, &mut ui, id, &json!({"value":"open"}));
            assert!(
                matches!(ui.effects.as_slice(), [UiEffect::OpenFileLink { target, .. }]
                if target.server_id == "source" && target.workspace_id == "workspace"
                && target.data["path"] == "src/a b.rs" && target.data["line"] == 5 && target.data["lineEnd"] == 8)
            );
            ui.effects.clear();
            let id = show(&mut panel, &mut cx, &mut ui, url);
            panel.on_overlay(&mut cx, &mut ui, id, &json!({"value":"open"}));
            assert!(
                matches!(ui.effects.as_slice(), [UiEffect::OpenExternal {url: value}] if value == url)
            );
            ui.effects.clear();
            let id = show(&mut panel, &mut cx, &mut ui, "javascript:alert(1)");
            panel.on_overlay(&mut cx, &mut ui, id, &json!({"value":"open"}));
            let id = show(&mut panel, &mut cx, &mut ui, url);
            panel.on_overlay(
                &mut cx,
                &mut ui,
                id,
                &json!({"cancelled":true,"value":"open"}),
            );
            let id = show(&mut panel, &mut cx, &mut ui, file);
            target.cwd = Some("/other".into());
            panel.set_target(&mut cx, target);
            panel.on_overlay(&mut cx, &mut ui, id, &json!({"value":"open"}));
            assert!(ui.effects.is_empty());
        });
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn find_opens_a_fold_that_only_exists_after_loading_an_older_page() {
        with_native_panel(|mut cx, mut panel, mut ui| {
            let target = ChatTarget {
                host_id: "host".into(),
                agent_id: "agent".into(),
                ..Default::default()
            };
            let key = target.key();
            panel.set_target(&mut cx, target);
            panel.set_visible(&mut cx, true);
            panel.ensure_session(&mut cx, &mut ui, true);
            let mut paint = painter(&mut cx);
            paint(&mut cx, &mut panel, &mut ui);
            panel.open_find(&mut cx, &mut ui);
            panel.find.set_query("needle");
            panel.pump_find_requests(&mut cx, &mut ui);
            panel.close_find(&mut cx, &mut ui);
            panel.open_find(&mut cx, &mut ui);
            assert!(
                panel.find_timer.is_some(),
                "an idle transcript must restart the saved query"
            );
            let entries = [
                (1, "user_message", "ask"),
                (2, "assistant_message", "needle"),
                (3, "assistant_message", "done"),
                (4, "user_message", "next"),
            ];
            with_store(|store| {
                let session = store.sessions.get_mut(&key).unwrap();
                session.timeline = Rc::new(entries.into_iter().map(|(seq,kind,text)| {
                    Rc::new(json!({"seqStart":seq,"seqEnd":seq,"turnId":if seq==4 {"b"}else{"a"},
                        "item":{"type":kind,"text":text}}))
                }).collect());
                session.touch();
            });
            panel.jump_to_seq(&mut cx, 2, 40., true);
            paint(&mut cx, &mut panel, &mut ui);
            assert_eq!(panel.row_id_of_seq(2).as_deref(), Some("stream:seq:2"));
            panel.close_find(&mut cx, &mut ui);
            assert!(panel.pending_jump.is_none() && panel.find_scroll.is_none());
            with_store(|store| store.release_view(&mut cx, panel.uid));
        });
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn deferred_tool_details_wait_for_the_open_body_and_offer_retry_without_copying_summaries() {
        use super::super::tool_detail::Body;

        with_native_panel(|mut cx, mut panel, mut ui| {
            let target = ChatTarget {
                host_id: "detail-host".into(),
                agent_id: "details".into(),
                ..Default::default()
            };
            let key = target.key();
            panel.set_target(&mut cx, target);
            panel.set_visible(&mut cx, true);
            panel.ensure_session(&mut cx, &mut ui, true);
            panel.refresh_host(&mut cx, &ui);
            panel.host.preferences = json!({"toolCallDetailLevel":"overview"});
            let source = |seq: i64| {
                Rc::new(json!({
                    "seqStart":seq,"seqEnd":seq,"turnId":"t",
                    "item":{"type":"tool_call","name":"eval","callId":format!("c{seq}"),
                        "status":"completed","detail":{"type":"unknown"},
                        "metadata":{"toolDetailDeferred":true}}
                }))
            };
            let first = source(1);
            let second = source(2);
            with_store(|store| {
                let session = store.sessions.get_mut(&key).unwrap();
                session.epoch = Some("e".into());
                session.agent = Arc::new(json!({"provider":"omp","status":"running",
                    "activeTurn":{"turnId":"t"}}));
                session.timeline = Rc::new(vec![first.clone(), second.clone()]);
                session.touch();
            });
            let mut paint = resizable_painter(&mut cx);
            let phone = dvec2(420.0, 760.0);
            paint(&mut cx, &mut panel, &mut ui, phone);
            panel.modal = Some(Modal::Sheet {
                row: "stream:group:c1".into(),
                kind: "group".into(),
            });
            panel.detail_motion = SheetMotion::opened();
            paint(&mut cx, &mut panel, &mut ui, phone);
            assert!(matches!(
                panel.tool_details.borrow().body(&first),
                Body::Loading
            ));
            panel.modal_state.toggle("tool:c1:embedded");
            paint(&mut cx, &mut panel, &mut ui, phone);
            paint(&mut cx, &mut panel, &mut ui, phone);
            let Body::Failed(token, DetailFailure::Offline) =
                panel.tool_details.borrow().body(&first)
            else {
                panic!("the expanded call needs the offline state");
            };
            assert!(matches!(
                panel.tool_details.borrow().body(&second),
                Body::Loading
            ));
            assert!(
                panel
                    .modal_canvas
                    .hits
                    .iter()
                    .any(|(_, hit)| { *hit == HitTarget::RetryToolDetail(token) })
            );
            panel.dismiss_modal(&mut cx);
            panel.host.preferences = json!({"toolCallDetailLevel":"detailed"});
            panel.expanded_tools = true;
            paint(&mut cx, &mut panel, &mut ui, dvec2(900.0, 760.0));
            assert!(matches!(
                panel.tool_details.borrow().body(&second),
                Body::Failed(_, _)
            ));
            paint(&mut cx, &mut panel, &mut ui, phone);
            panel.modal = Some(Modal::Sheet {
                row: panel.row_id_of_seq(2).unwrap(),
                kind: "tool".into(),
            });
            panel.detail_motion = SheetMotion::opened();
            paint(&mut cx, &mut panel, &mut ui, phone);
            paint(&mut cx, &mut panel, &mut ui, phone);
            assert!(
                panel
                    .modal_canvas
                    .hits
                    .iter()
                    .any(|(_, hit)| matches!(hit, HitTarget::RetryToolDetail(_)))
            );
            assert!(
                !panel
                    .modal_canvas
                    .hits
                    .iter()
                    .any(|(_, hit)| matches!(hit, HitTarget::Copy { .. }))
            );
            panel.set_visible(&mut cx, false);
            with_store(|store| store.release_view(&mut cx, panel.uid));
        });
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_running_wait_group_opens_in_the_compact_detail_sheet() {
        with_native_panel(|mut cx, mut panel, mut ui| {
            let target = ChatTarget {
                host_id: "host".into(),
                agent_id: "waits".into(),
                ..Default::default()
            };
            let key = target.key();
            panel.set_target(&mut cx, target);
            panel.set_visible(&mut cx, true);
            panel.ensure_session(&mut cx, &mut ui, true);
            let mut paint = painter(&mut cx);
            let wait = |seq: i64, call: &str, status: &str, open: bool| {
                Rc::new(json!({
                    "seqStart": seq, "seqEnd": seq, "turnId": "t",
                    "item": {"type": "tool_call", "callId": call, "name": "wait", "status": status,
                        "detail": {"type": "plain_text", "label": "bash running: sleep 70",
                            "text": "bash running: sleep 70"},
                        "metadata": {"ompWaitOpen": open}}
                }))
            };
            with_store(|store| {
                let session = store.sessions.get_mut(&key).unwrap();
                session.epoch = Some("e".into());
                session.agent = Arc::new(json!({"provider": "omp", "status": "running",
                    "activeTurn": {"turnId": "t"}}));
                session.timeline = Rc::new(vec![
                    Rc::new(json!({"seqStart": 1, "seqEnd": 1, "turnId": "t",
                        "item": {"type": "user_message", "text": "wait"}})),
                    wait(2, "first", "completed", true),
                    wait(3, "second", "running", true),
                ]);
                session.touch();
            });
            paint(&mut cx, &mut panel, &mut ui);
            let row = panel
                .items
                .iter()
                .find(|item| item.id == "stream:group:first")
                .map(|item| item.id.clone())
                .expect("consecutive waits share a group row");
            panel.modal = Some(Modal::Sheet {
                row,
                kind: "group".into(),
            });
            paint(&mut cx, &mut panel, &mut ui);
            assert!(matches!(panel.modal, Some(Modal::Sheet { .. })));
            // Each call in the sheet opens on tap, above the sheet's own body.
            let toggles: Vec<_> = panel
                .modal_canvas
                .hits
                .iter()
                .filter_map(|(rect, target)| match target {
                    HitTarget::Toggle(key) => Some((rect.center(), key.clone())),
                    _ => None,
                })
                .collect();
            assert_eq!(toggles.len(), 2);
            for (center, key) in toggles {
                assert!(matches!(
                    panel.modal_canvas.hit_at(center),
                    Some(HitTarget::Toggle(hit)) if *hit == key
                ));
            }
            with_store(|store| store.release_view(&mut cx, panel.uid));
        });
    }

    // Decoder results are process-wide; only one test UI can drain Signal at a time.
    #[cfg(target_os = "linux")]
    static IMAGE_EVENTS: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[cfg(target_os = "linux")]
    const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";

    #[cfg(target_os = "linux")]
    fn touch(
        cx: &mut Cx,
        panel: &mut ChatPanel,
        ui: &mut UiContext,
        time: f64,
        points: &[(u64, event::TouchState, DVec2)],
    ) {
        use makepad_widgets::event::{TouchPoint, TouchState, TouchUpdateEvent};

        let event = Event::TouchUpdate(TouchUpdateEvent {
            window_id: WindowId(0, 0),
            time,
            cancelled: false,
            modifiers: Default::default(),
            touches: points
                .iter()
                .map(|&(uid, state, abs)| TouchPoint {
                    uid,
                    state,
                    time,
                    abs,
                    radius: DVec2::default(),
                    force: 1.0,
                    rotation_angle: 0.0,
                    handled: Cell::default(),
                    sweep_lock: Cell::default(),
                })
                .collect(),
        });
        let mut scope = Scope::with_data(ui);
        let actions = cx.capture_actions(|cx| panel.handle_event(cx, &event, &mut scope));
        if !actions.is_empty() {
            panel.handle_event(cx, &Event::Actions(actions), &mut scope);
        }
        if points.iter().all(|(_, s, _)| matches!(s, TouchState::Stop)) {
            cx.fingers = Default::default();
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn chat_thumbnail_opens_for_pinch_pan_and_double_tap_without_scrolling_the_chat() {
        use makepad_widgets::event::TouchState::{Move, Start, Stop};

        with_native_panel(|mut cx, mut panel, mut ui| {
            let target = ChatTarget {
                host_id: "host".into(),
                agent_id: "chat-image".into(),
                ..Default::default()
            };
            ui.compact = true;
            ui.window_id = "image-window".into();
            let key = target.key();
            panel.set_target(&mut cx, target);
            panel.set_visible(&mut cx, true);
            panel.ensure_session(&mut cx, &mut ui, true);
            with_store(|store| {
                let session = store.sessions.get_mut(&key).unwrap();
                session.timeline = Rc::new(vec![Rc::new(json!({
                    "seqStart":1, "seqEnd":1, "turnId":"t",
                    "item":{"type":"user_message","images":[{"mimeType":"image/png","data":PNG}]}
                }))]);
                session.touch();
            });
            let mut paint = painter(&mut cx);
            paint(&mut cx, &mut panel, &mut ui);
            let index = panel.items.iter().position(|r| r.seq() == Some(1)).unwrap();
            let list = panel.list.as_portal_list();
            let (_, row) = list.get_item(index).unwrap();
            let thumb = row.as_chat_row().image_point(&cx, 0).unwrap();
            touch(&mut cx, &mut panel, &mut ui, 1.0, &[(0, Start, thumb)]);
            touch(&mut cx, &mut panel, &mut ui, 1.1, &[(0, Stop, thumb)]);
            assert!(matches!(panel.modal, Some(Modal::Lightbox { .. })));
            let image_rect = |panel: &ChatPanel| {
                panel.modal_canvas.hits.iter().find_map(|(rect, hit)| {
                    matches!(hit, HitTarget::Chrome(id) if id == "lightbox:image").then_some(*rect)
                })
            };
            let deadline = std::time::Instant::now() + Duration::from_secs(2);
            let fitted = loop {
                crate::features::composer::poll_background(&mut cx);
                paint(&mut cx, &mut panel, &mut ui);
                if let Some(rect) = image_rect(&panel) {
                    break rect;
                }
                assert!(std::time::Instant::now() < deadline, "missing attachment");
                std::thread::yield_now();
            };
            let start = list.scroll_position();
            let center = panel.modal_canvas.origin + fitted.center();
            let mut send = |time, points: &[_]| {
                touch(&mut cx, &mut panel, &mut ui, time, points);
                paint(&mut cx, &mut panel, &mut ui);
                match &panel.modal {
                    Some(Modal::Lightbox { view, .. }) => (view.scale, view.offset),
                    _ => panic!("gesture dismissed the viewer"),
                }
            };
            let left = center - dvec2(20.0, 0.0);
            let right = center + dvec2(60.0, 0.0);
            send(2.0, &[(0, Start, left)]);
            send(2.1, &[(0, Move, left), (7, Start, right)]);
            let a = left - dvec2(40.0, 0.0);
            let b = right + dvec2(40.0, 0.0);
            let zoom = send(2.2, &[(7, Move, b), (0, Move, a)]);
            assert_eq!(zoom, (2.0, dvec2(-20.0, 0.0)));
            assert_eq!(send(2.3, &[(0, Stop, a), (7, Move, b)]), zoom);
            let end = b + dvec2(30.0, 0.0);
            send(2.4, &[(7, Move, end)]);
            assert_eq!(send(2.5, &[(7, Stop, end)]), (2.0, dvec2(10.0, 0.0)));
            for time in [3.0, 3.2] {
                send(time, &[(0, Start, center)]);
                send(time + 0.05, &[(0, Stop, center)]);
            }
            assert_eq!(send(4.0, &[(0, Start, left)]).0, 1.0);
            send(4.05, &[(0, Stop, left)]);
            send(4.2, &[(0, Start, left)]);
            assert_eq!(send(4.25, &[(0, Stop, left)]), (2.0, dvec2(20.0, 0.0)));
            send(5.0, &[(0, Start, a)]);
            send(5.1, &[(0, Move, a), (7, Start, b)]);
            let fit = send(5.2, &[(0, Move, left), (7, Move, right)]);
            assert_eq!(fit, (1.0, DVec2::default()));
            send(5.3, &[(0, Move, left), (7, Stop, right)]);
            assert_eq!(send(5.4, &[(0, Stop, left)]), fit);
            assert_eq!(image_rect(&panel), Some(fitted));
            assert_eq!(list.scroll_position(), start);
            with_store(|store| store.release_view(&mut cx, panel.uid));
        });
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn grouped_eval_image_returns_to_the_scrolled_sheet_and_closes_with_its_row() {
        use makepad_widgets::event::TouchState;

        fn tap(cx: &mut Cx, panel: &mut ChatPanel, ui: &mut UiContext, target: &HitTarget) {
            let abs = panel
                .modal_canvas
                .hits
                .iter()
                .find(|(_, hit)| hit == target)
                .map(|(rect, _)| panel.modal_canvas.origin + rect.center())
                .expect("visible control");
            assert_eq!(panel.modal_tap_target(abs, true).as_ref(), Some(target));
            for (state, time) in [(TouchState::Start, 1.0), (TouchState::Stop, 1.1)] {
                touch(cx, panel, ui, time, &[(1, state, abs)]);
            }
        }

        with_native_panel(|mut cx, mut panel, mut ui| {
            let target = ChatTarget {
                host_id: "host".into(),
                agent_id: "eval-images".into(),
                ..Default::default()
            };
            ui.compact = true;
            ui.window_id = "eval-window".into();
            let key = target.key();
            panel.set_target(&mut cx, target);
            panel.set_visible(&mut cx, true);
            panel.ensure_session(&mut cx, &mut ui, true);
            panel.refresh_host(&mut cx, &ui);
            panel.host.preferences = json!({"toolCallDetailLevel":"overview"});
            with_store(|store| {
                let session = store.sessions.get_mut(&key).unwrap();
                session.epoch = Some("e".into());
                session.agent = Arc::new(json!({"provider":"omp","status":"running",
                    "activeTurn":{"turnId":"t"}}));
                session.timeline = Rc::new(
                    (1..=16)
                        .map(|seq| {
                            let content = if seq == 16 {
                                json!([{"type":"image","mimeType":"image/png","data":PNG}])
                            } else {
                                json!([{"type":"text","text":"earlier result"}])
                            };
                            Rc::new(json!({"seqStart":seq,"seqEnd":seq,"turnId":"t",
                        "item":{"type":"tool_call","name":"eval","status":"completed",
                            "callId":format!("call-{seq}"),
                            "detail":{"type":"unknown","output":{"content":content}}}}))
                        })
                        .collect(),
                );
                session.touch();
            });
            let mut paint = painter(&mut cx);
            let events = IMAGE_EVENTS.lock().unwrap();
            let version = images::version();
            paint(&mut cx, &mut panel, &mut ui);
            panel.modal = Some(Modal::Sheet {
                row: "stream:group:call-1".into(),
                kind: "group".into(),
            });
            panel.detail_motion = SheetMotion::opened();
            panel.sync_window_modal(&mut cx, &ui);
            let card = "tool:call-16:embedded";
            panel.modal_state.toggle(card);
            paint(&mut cx, &mut panel, &mut ui);
            let deadline = std::time::Instant::now() + Duration::from_secs(2);
            while images::version() == version {
                assert!(std::time::Instant::now() < deadline, "PNG did not decode");
                images::handle_event(&mut cx, &Event::Signal, &[]);
                std::thread::yield_now();
            }
            drop(events);
            paint(&mut cx, &mut panel, &mut ui);
            let viewport = panel
                .modal_canvas
                .hits
                .iter()
                .find_map(|(rect, hit)| {
                    matches!(hit, HitTarget::ScrollY(key) if key == "sheet:y").then_some(*rect)
                })
                .unwrap();
            let edge = panel.modal_canvas.origin + dvec2(viewport.pos.x + 2.0, viewport.center().y);
            assert!(panel.modal_scroll(&mut cx, edge, dvec2(0.0, -12.0)));
            paint(&mut cx, &mut panel, &mut ui);
            let offset = panel.modal_state.scroll_y["sheet:y"];
            assert!(offset > 0.0);
            let image = HitTarget::Image {
                key: format!("data:image/png;base64,{PNG}").into(),
            };
            tap(&mut cx, &mut panel, &mut ui, &image);
            paint(&mut cx, &mut panel, &mut ui);
            assert!(
                panel
                    .modal_canvas
                    .hits
                    .iter()
                    .any(|(_, hit)| matches!(hit, HitTarget::Chrome(id) if id == "lightbox:image"))
            );
            tap(
                &mut cx,
                &mut panel,
                &mut ui,
                &HitTarget::Chrome("lightbox:zoom-in".into()),
            );
            assert!(matches!(&panel.modal, Some(Modal::Lightbox { view, .. }) if view.scale > 1.0));
            let back = Event::BackPressed {
                handled: Cell::new(false),
            };
            panel.handle_event(&mut cx, &back, &mut Scope::with_data(&mut ui));
            paint(&mut cx, &mut panel, &mut ui);
            assert!(matches!(panel.modal, Some(Modal::Sheet { .. })));
            assert!(overlay::window_modal_open(&ui.window_id));
            assert!(panel.modal_state.expanded[card]);
            assert_eq!(panel.modal_state.scroll_y["sheet:y"], offset);
            tap(&mut cx, &mut panel, &mut ui, &image);
            assert!(
                matches!(&panel.modal, Some(Modal::Lightbox { view, .. }) if view.scale == 1.0)
            );
            with_store(|store| {
                let session = store.sessions.get_mut(&key).unwrap();
                session.timeline = Rc::default();
                session.touch();
            });
            paint(&mut cx, &mut panel, &mut ui);
            assert!(panel.modal.is_none());
            assert!(!overlay::window_modal_open(&ui.window_id));
            with_store(|store| store.release_view(&mut cx, panel.uid));
        });
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_second_prepend_must_not_fold_away_the_selected_match() {
        with_native_panel(|mut cx, mut panel, mut ui| {
            let target = ChatTarget {
                host_id: "host".into(),
                agent_id: "pages".into(),
                ..Default::default()
            };
            let key = target.key();
            panel.set_target(&mut cx, target);
            panel.set_visible(&mut cx, true);
            panel.ensure_session(&mut cx, &mut ui, true);
            let mut paint = painter(&mut cx);
            let row = |seq, kind: &str, text: &str| {
                Rc::new(json!({
                    "seqStart": seq, "seqEnd": seq, "item": {"type":kind,"text":text}
                }))
            };
            with_store(|store| {
                let session = store.sessions.get_mut(&key).unwrap();
                session.epoch = Some("e".into());
                session.timeline = Rc::new(vec![
                    row(22, "assistant_message", "needle"),
                    row(23, "assistant_message", "more"),
                    row(24, "assistant_message", "final"),
                    row(25, "user_message", "next"),
                ]);
                session.touch();
            });
            paint(&mut cx, &mut panel, &mut ui);
            panel.open_find(&mut cx, &mut ui);
            panel.find.set_query("needle");
            let find::Request::Debounce { token } = panel.find.requests.pop().unwrap() else {
                panic!("query should start a fresh search");
            };
            panel.find.search_due(token);
            panel.find.requests.clear();
            let matches =
                json!({"epoch":"e","locations":[{"role":"assistant","seq":22,"count":1}]});
            let rows = &panel.snap.as_ref().unwrap().timeline;
            panel.find.on_search(token, Ok(matches), Some("e"), rows);
            panel.pump_find(&mut cx, &mut ui);
            paint(&mut cx, &mut panel, &mut ui);
            with_store(|store| {
                let session = store.sessions.get_mut(&key).unwrap();
                Rc::make_mut(&mut session.timeline).insert(0, row(21, "user_message", "question"));
                session.touch();
            });
            paint(&mut cx, &mut panel, &mut ui);
            assert_eq!(panel.find.highlight(), Some(("needle".into(), 22, 0)));
            assert_eq!(panel.row_id_of_seq(22).as_deref(), Some("stream:seq:22"));
            panel.close_find(&mut cx, &mut ui);
            with_store(|store| store.release_view(&mut cx, panel.uid));
        });
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn timeline_handoff_first_draw_attaches_and_reentry_paints_available_rows() {
        let _events = IMAGE_EVENTS.lock().unwrap();
        with_native_panel(check_handoff);
    }

    #[cfg(target_os = "linux")]
    fn check_handoff(mut cx: Cx, mut panel: ChatPanel, mut ui: UiContext) {
        use psess_gui_core::{CoreEvent, CoreState};

        let host_state = |status| {
            Arc::new(CoreState::new(
                json!({"hosts": [{"serverId": "host", "status": status}]}),
            ))
        };
        ui.state = host_state("connecting");
        let target = ChatTarget {
            host_id: "host".into(),
            agent_id: "agent".into(),
            ..Default::default()
        };
        let key = target.key();
        panel.set_target(&mut cx, target);
        panel.set_visible(&mut cx, true);
        let mut paint = painter(&mut cx);

        // Host hello precedes the debounced State. The newly mounted root
        // has not received any widget event yet.
        ui.events.push(CoreEvent::Connected {
            host_id: "host".into(),
            server_info: json!({}),
        });
        super::super::store::handle_event(&mut cx, &Event::Signal, &mut ui);
        ui.events.clear();
        paint(&mut cx, &mut panel, &mut ui);
        assert!(with_store(|store| store.sessions[&key].connected));
        assert!(panel.snap.is_some());

        panel.set_visible(&mut cx, false);
        ui.state = host_state("connected");
        ui.host_facts_revision += 1;
        ui.events.push(CoreEvent::HostEvent {
            host_id: "host".into(),
            event: json!({"type": "agent_stream", "payload": {
                "agentId": "agent", "epoch": "epoch", "seq": 1,
                "event": {"type": "timeline", "provider": "codex",
                    "item": {"type": "assistant_message", "messageId": "past", "text": "History"}}
            }}),
        });
        super::super::store::handle_event(&mut cx, &Event::Signal, &mut ui);
        ui.events.clear();
        assert!(panel.snap.as_ref().unwrap().timeline.is_empty());

        // Reentry reads the existing replica in the first paint. Neither the
        // agent metadata nor an authoritative tail has arrived yet.
        panel.set_visible(&mut cx, true);
        paint(&mut cx, &mut panel, &mut ui);
        let snap = panel.snap.as_ref().unwrap();
        assert!(panel.host.connected);
        assert!(!snap.hydrated && !snap.authorized);
        assert!(panel.non_ready().is_none());
        assert!(panel.cover_area.is_empty());
        assert!(panel.items.iter().any(|item| item.id == "stream:seq:1"));

        // Hiding detaches native owners but preserves selection for the same
        // source. Moving to a different session must not await another paint.
        let row = Rc::downgrade(&panel.row_states["stream:seq:1"]);
        row.upgrade().unwrap().borrow_mut().selection = Some((0, 4));
        panel.set_visible(&mut cx, false);
        assert!(row.upgrade().unwrap().borrow().presentation_restoring);
        assert_eq!(row.upgrade().unwrap().borrow().selection, Some((0, 4)));
        panel.set_visible(&mut cx, true);
        paint(&mut cx, &mut panel, &mut ui);
        let transcript = Rc::downgrade(&panel.items[1].stream_row().unwrap().entry);
        panel.pending_jump = Some((1, 5.0, false));
        panel.find_scroll = Some(("stream:seq:1".into(), 1));
        panel.set_target(
            &mut cx,
            ChatTarget {
                host_id: "host".into(),
                agent_id: "empty".into(),
                ..Default::default()
            },
        );
        assert!(transcript.upgrade().is_none());
        assert!(row.upgrade().is_none());
        assert!(panel.pending_jump.is_none() && panel.find_scroll.is_none());
        assert!(with_store(|store| !store.sessions.contains_key(&key)));

        with_store(|store| store.release_view(&mut cx, panel.uid));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn approval_jump_reveals_an_earlier_call_and_leaves_its_actions_uncovered() {
        with_native_panel(|mut cx, mut panel, mut ui| {
            let target = ChatTarget {
                host_id: "host".into(),
                agent_id: "approvals".into(),
                ..Default::default()
            };
            let key = target.key();
            panel.set_target(&mut cx, target);
            panel.set_visible(&mut cx, true);
            panel.ensure_session(&mut cx, &mut ui, true);
            with_store(|store| {
                let session = store.sessions.get_mut(&key).unwrap();
                let mut entries = vec![Rc::new(json!({"seqStart":1,"turnId":"t","item":{
                    "type":"tool_call","name":"bash","callId":"shell","status":"running",
                    "detail":{"type":"shell","command":"ls"}}}))];
                entries.extend((2..42).map(|seq| Rc::new(json!({"seqStart":seq,"turnId":"t",
                    "item":{"type":"notification","level":"info","message":format!("Update {seq}")}}))));
                session.timeline = Rc::new(entries);
                session.permissions = Rc::new(vec![(
                    "dialog".into(),
                    json!({
                    "id":"dialog","kind":"tool","name":"bash","title":"Allow tool: bash",
                    "metadata":{"toolApproval":"omp_rpc_ui_tool_approval",
                        "toolCallId":"shell","turnId":"t"},
                    "detail":{"type":"shell","command":"ls"}}),
                )]);
                session.touch();
            });
            let mut paint = painter(&mut cx);
            paint(&mut cx, &mut panel, &mut ui);
            assert!(!panel.permission_visible(&cx));
            let HitTarget::Chrome(action) = panel.chrome_layers[JUMP].canvas.hits[0].1.clone()
            else {
                panic!("an off-screen approval needs a jump target");
            };
            panel.on_chrome_tap(&mut cx, &mut ui, &action);
            paint(&mut cx, &mut panel, &mut ui);
            paint(&mut cx, &mut panel, &mut ui);
            assert!(panel.permission_visible(&cx));
            assert!(panel.chrome_layers[JUMP].canvas.hits.is_empty());
            with_store(|store| store.release_view(&mut cx, panel.uid));
        });
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn scrolled_reader_survives_hidden_and_idle_history_replacement() {
        with_native_panel(|mut cx, mut panel, mut ui| {
            let mut paint = painter(&mut cx);
            let target = ChatTarget {
                host_id: "host".into(),
                agent_id: "reader".into(),
                ..Default::default()
            };
            let key = target.key();
            panel.set_target(&mut cx, target);
            panel.set_visible(&mut cx, true);
            panel.ensure_session(&mut cx, &mut ui, true);
            let replace = |epoch: &str, start: i64, count: i64| {
                with_store(|store| {
                    let session = store.sessions.get_mut(&key).unwrap();
                    session.epoch = Some(epoch.into());
                    session.timeline = Rc::new(
                        (start..start + count)
                            .map(|seq| {
                                Rc::new(json!({"seqStart":seq,"seqEnd":seq,
                                    "item":{"type":"user_message","text":format!("Message {seq}")}}))
                            })
                            .collect(),
                    );
                    session.version += 1;
                });
            };
            let check_top = |cx: &Cx, panel: &ChatPanel, seq: i64, offset: f64| {
                let portal = panel.list.as_portal_list();
                let (first, _) = portal.scroll_anchor(1).expect("visible reading anchor");
                assert_eq!(panel.items[first].seq(), Some(seq));
                let (_, widget) = portal.get_item(first).expect("mounted reader row");
                let rect = widget.as_chat_row().rect(cx);
                assert!((rect.pos.y - panel.stream_rect.pos.y - offset).abs() < 0.5);
                assert!(rect.pos.y + rect.size.y > panel.stream_rect.pos.y);
                assert!(!panel.sticky);
            };

            replace("a", 1, 120);
            paint(&mut cx, &mut panel, &mut ui);
            panel.scroll_to_row(&mut cx, "stream:seq:74", -9.0);
            panel.reader_scrolled = true;
            paint(&mut cx, &mut panel, &mut ui);
            check_top(&cx, &panel, 74, -9.0);

            // An overlapping refresh while away keeps the same line in place.
            panel.set_visible(&mut cx, false);
            replace("a", 21, 110);
            panel.set_visible(&mut cx, true);
            paint(&mut cx, &mut panel, &mut ui);
            check_top(&cx, &panel, 74, -9.0);

            // After a gap the old first index is beyond the entire new tail.
            panel.set_visible(&mut cx, false);
            replace("a", 200, 32);
            panel.set_visible(&mut cx, true);
            paint(&mut cx, &mut panel, &mut ui);
            check_top(&cx, &panel, 200, 0.0);

            // An idle reader can receive the same replacement without a tab switch.
            panel.scroll_to_row(&mut cx, "stream:seq:212", -11.0);
            paint(&mut cx, &mut panel, &mut ui);
            replace("a", 400, 28);
            paint(&mut cx, &mut panel, &mut ui);
            check_top(&cx, &panel, 400, 0.0);
            panel.scroll_to_row(&mut cx, "stream:seq:402", -13.0);
            paint(&mut cx, &mut panel, &mut ui);
            replace("b", 400, 28);
            paint(&mut cx, &mut panel, &mut ui);
            check_top(&cx, &panel, 402, 0.0);
            panel.jump_to_latest(&mut cx);
            paint(&mut cx, &mut panel, &mut ui);
            assert!(panel.list.as_portal_list().is_at_end());
            with_store(|store| store.release_view(&mut cx, panel.uid));
        });
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "large mixed OMP timeline and native session-switch timing benchmark"]
    fn perf_timeline_mixed_session_switch() {
        use super::super::markdown::worker::{MarkdownWorker, ParseOptions};
        use super::super::session::RETAINED_ENTRIES;
        use std::time::Instant;

        with_native_panel(|mut cx, mut panel, mut ui| {
            let mut paint = painter(&mut cx);
            let target = |id: usize| ChatTarget {
                host_id: "host".into(),
                agent_id: format!("session-{id}"),
                ..Default::default()
            };
            panel.set_visible(&mut cx, true);
            for count in [10_000, 100_000] {
                let key = target(count).key();
                panel.set_target(&mut cx, target(count));
                panel.ensure_session(&mut cx, &mut ui, true);
                panel.detach();
                let (ingest, fold) = with_store(|store| {
                    store.with_session(&mut cx, &mut ui.effects, &key, |session, io| {
                        // A reader holds the complete window while live data arrives.
                        session.synced = true;
                        let start = Instant::now();
                        for index in 0..count {
                            let turn = index / 5;
                            let item = match index % 5 {
                                0 => json!({"type":"user_message","text":format!("Check {turn}")}),
                                1 => json!({"type":"reasoning","text":"Checking the workspace."}),
                                2 => json!({"type":"tool_call","name":"read","callId":"read",
                                    "status":"completed","detail":{"type":"read","filePath":"src/lib.rs"}}),
                                3 => json!({"type":"compaction","status":"completed"}),
                                _ => json!({"type":"assistant_message","text":"**Done** `src/lib.rs`"}),
                            };
                            session.on_event(io, &json!({"type":"agent_stream","payload":{
                                "agentId":key.agent_id,"seq":index+1,"epoch":"current",
                                "timestamp":"2026-12-01T00:00:00Z",
                                "event":{"type":"timeline","provider":"omp",
                                    "turnId":format!("turn-{turn}"),"item":item}
                            }}));
                        }
                        let ingest = start.elapsed();
                        let start = Instant::now();
                        session.project();
                        assert_eq!(session.timeline.len(), count);
                        (ingest, start.elapsed())
                    }).unwrap()
                });
                let start = Instant::now();
                paint(&mut cx, &mut panel, &mut ui);
                let cold = start.elapsed();
                assert_eq!(
                    panel
                        .items
                        .iter()
                        .filter_map(RowItem::stream_row)
                        .map(|row| response_messages(std::slice::from_ref(row)).count())
                        .sum::<usize>(),
                    count / 5
                );
                let start = Instant::now();
                for step in 1..=24 {
                    let at = step * panel.items.len() / 25;
                    panel
                        .list
                        .as_portal_list()
                        .set_first_id_and_scroll(at, -4.0);
                    paint(&mut cx, &mut panel, &mut ui);
                    assert!(
                        panel.presentations.recent.len()
                            <= 128.max(panel.presentations.mounted.len())
                    );
                }
                let scroll = start.elapsed();
                let full = Rc::downgrade(&panel.items[1].stream_row().unwrap().entry);
                let start = Instant::now();
                panel.jump_to_latest(&mut cx);
                panel.sync_history_hold();
                paint(&mut cx, &mut panel, &mut ui);
                let trim = start.elapsed();
                assert!(full.upgrade().is_none());
                assert_eq!(
                    panel.snap.as_ref().unwrap().timeline.len(),
                    RETAINED_ENTRIES
                );

                let source = "한글 **‘버전’**을 `<b>` <i>ready</i> [label](<path>)\n\n```rust\nlet n = 1;\n```\n\n".repeat(count / 25);
                let bytes = source.len();
                let entry = Rc::new(json!({"item":{"type":"assistant_message","text":source}}));
                let mut worker = MarkdownWorker::default();
                let start = Instant::now();
                while worker.candidate().is_none() {
                    assert!(start.elapsed() < Duration::from_secs(30), "parser stalled");
                    worker.update(
                        ("row", "host", &key.agent_id),
                        entry.clone(),
                        false,
                        ParseOptions {
                            root: None,
                            linkify: true,
                            find: None,
                        },
                        0.0,
                        |_| false,
                    );
                    std::thread::sleep(Duration::from_millis(1));
                }
                let parse = start.elapsed();
                let candidate = worker.candidate().unwrap();
                assert_eq!(candidate.source_text(), source);
                assert_eq!(candidate.tail.codes.len(), count / 25);

                let start = Instant::now();
                for id in 0..24 {
                    let previous = Rc::downgrade(&panel.items[1].stream_row().unwrap().entry);
                    panel.set_target(&mut cx, target(id));
                    assert!(previous.upgrade().is_none());
                    panel.ensure_session(&mut cx, &mut ui, true);
                    with_store(|store| {
                        assert_eq!(store.sessions.len(), 1);
                        store.with_session(&mut cx, &mut ui.effects, &target(id).key(), |s, io| {
                            s.on_event(io, &json!({"type":"agent_stream","payload":{
                                "agentId":s.key.agent_id,"seq":1,"epoch":"current",
                                "event":{"type":"timeline","provider":"omp",
                                    "item":{"type":"assistant_message","text":format!("session {id}")}}
                            }}));
                            s.project();
                        }).unwrap();
                    });
                    paint(&mut cx, &mut panel, &mut ui);
                    assert_eq!(
                        panel.items[1].stream_row().unwrap().entry["item"]["text"],
                        format!("session {id}")
                    );
                    panel.set_visible(&mut cx, false);
                    panel.set_visible(&mut cx, true);
                    paint(&mut cx, &mut panel, &mut ui);
                }
                panel.set_target(&mut cx, target(24));
                assert!(with_store(|store| store.sessions.is_empty()));
                eprintln!(
                    "{count} rows: build+ingest {ingest:?}, fold {fold:?}, cold draw {cold:?}, \
                     24 seeks {scroll:?}, trim+draw {trim:?}, parse {bytes} B {parse:?}, \
                     24 cold+warm switches {:?}",
                    start.elapsed()
                );
            }
        });
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn omp_plan_approval_opens_only_the_pending_file_on_its_host() {
        with_native_panel(|mut cx, mut panel, mut ui| {
            let cwd = r"D:\project";
            let path = r"C:\OMP\계획 #L4 %20.md";
            panel.set_target(
                &mut cx,
                ChatTarget {
                    host_id: "remote".into(),
                    agent_id: "review".into(),
                    workspace_id: "project".into(),
                    cwd: Some(cwd.into()),
                    ..Default::default()
                },
            );
            panel.set_visible(&mut cx, true);
            panel.host.preferences = json!({"openInSidePane":{"chatFiles":true}});
            let mut snap = snapshot();
            snap.permissions = Rc::new(vec![(
                "review".into(),
                json!({"id":"review","kind":"question","metadata":{"ompExtensionUi":true,
                    "extensionUiMethod":"select","approval":true,"planFilePath":path}}),
            )]);
            panel.snap = Some(Rc::new(snap));
            let open = |panel: &mut ChatPanel, cx: &mut Cx, ui: &mut UiContext| {
                panel.on_row_event(
                    cx,
                    ui,
                    ChatRowEvent {
                        panel: panel.uid,
                        row: "perm:review".into(),
                        kind: RowEventKind::Tap {
                            target: HitTarget::OpenPlan {
                                key: "review".into(),
                                path: path.into(),
                            },
                            rect: Rect::default(),
                            intent: FileLinkIntent::Reveal,
                        },
                    },
                );
            };
            for (width, expected) in [(420.0, TabPlacement::Main), (900.0, TabPlacement::Beside)] {
                panel.content_rect.size.x = width;
                open(&mut panel, &mut cx, &mut ui);
                assert!(matches!(
                    ui.effects.as_slice(),
                    [UiEffect::OpenFileLink { target, placement, intent: FileLinkIntent::Internal }]
                    if *placement == expected && target.server_id == "remote"
                        && target.workspace_id == "project" && target.cwd == cwd
                        && target.title.as_deref() == Some("계획 #L4 %20.md")
                        && target.data == json!({"path":path})
                ));
                ui.effects.clear();
            }
            panel.snap = Some(Rc::new(snapshot()));
            open(&mut panel, &mut cx, &mut ui);
            assert!(ui.effects.is_empty());
        });
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn omp_approvals_follow_their_live_calls_without_losing_unmatched_cards() {
        with_native_panel(|mut cx, mut panel, _| {
            panel.set_target(
                &mut cx,
                ChatTarget {
                    host_id: "host".into(),
                    agent_id: "agent".into(),
                    ..Default::default()
                },
            );
            let mut snap = snapshot();
            snap.running = true;
            snap.agent = Arc::new(json!({"provider":"work","providerFamily":"omp",
                "activeTurn":{"turnId":"live"}}));
            let tool = |seq: i64, turn: &str, id: &str, name: &str| {
                Rc::new(json!({"seqStart":seq,"turnId":turn,"item":{
                    "type":"tool_call","callId":id,"name":name,"status":"running"}}))
            };
            snap.timeline = Rc::new(vec![
                tool(1, "old", "miss", "bash"),
                tool(2, "live", "outer", "eval"),
                tool(3, "live", "inner", "bash"),
                tool(4, "live", "other", "read"),
            ]);
            let card = |key: &str, call: &str, parent: Option<&str>| {
                (
                    key.to_owned(),
                    json!({"id":key,"kind":"tool","metadata":{
                    "toolApproval":"omp_rpc_ui_tool_approval","turnId":"live",
                    "toolCallId":call,"parentToolCallId":parent}}),
                )
            };
            snap.permissions = Rc::new(vec![
                card("direct", "inner", None),
                card("nested", "inner", Some("outer")),
                card("sibling", "also", Some("outer")),
                card("missing", "miss", None),
                ("legacy".into(), json!({"id":"legacy","kind":"tool"})),
            ]);
            let look = panel.look(1024.0);
            let order = |panel: &mut ChatPanel, snap: &Snap| {
                panel.snap = Some(Rc::new(snap.clone()));
                panel.rebuild_items(look, 0.0);
                panel
                    .items
                    .iter()
                    .filter_map(|item| match &item.kind {
                        RowKind::Permission { key, .. } => Some(key.clone()),
                        RowKind::Entry { row, .. } => {
                            Some(str_of(&row.sources()[0]["item"]["callId"]).to_owned())
                        }
                        _ => None,
                    })
                    .collect::<Vec<_>>()
            };
            panel.host.preferences = json!({"toolCallDetailLevel":"detailed"});
            assert_eq!(
                order(&mut panel, &snap),
                [
                    "miss", "outer", "nested", "sibling", "inner", "direct", "other", "missing",
                    "legacy"
                ]
            );
            assert_eq!(
                panel.items[panel.first_permission.unwrap()].id,
                "perm:nested"
            );
            panel.host.preferences = json!({"toolCallDetailLevel":"overview"});
            assert_eq!(
                order(&mut panel, &snap),
                [
                    "miss", "outer", "direct", "nested", "sibling", "missing", "legacy"
                ]
            );
            Rc::make_mut(&mut snap.permissions).remove(1);
            snap.version += 1;
            assert_eq!(
                order(&mut panel, &snap),
                ["miss", "outer", "direct", "sibling", "missing", "legacy"]
            );
        });
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn foreground_text_across_skipped_frames_preserves_approval_and_side_answer() {
        with_native_panel(|mut cx, mut panel, mut ui| {
            let target = ChatTarget {
                host_id: "host".into(),
                agent_id: "agent".into(),
                ..Default::default()
            };
            let key = target.key();
            panel.set_target(&mut cx, target);
            panel.set_visible(&mut cx, true);
            panel.ensure_session(&mut cx, &mut ui, true);
            panel.host.preferences =
                json!({"requestUsageDisplay":"each","toolCallDetailLevel":"detailed"});
            let look = panel.look(420.0);
            with_store(|store| {
                let session = store.sessions.get_mut(&key).unwrap();
                session.synced = true;
                session.agent = Arc::new(json!({"provider":"omp","activeTurn":{"turnId":"live"}}));
                session.permissions = Rc::new(vec![(
                    "approval".into(),
                    json!({"metadata":{
                        "toolApproval":"omp_rpc_ui_tool_approval","turnId":"live","toolCallId":"outer"
                    }}),
                )]);
            });
            let mut seq = 0;
            let mut emit = |item: Value| {
                seq += 1;
                with_store(|store| {
                    store
                        .with_session(&mut cx, &mut ui.effects, &key, |session, io| {
                            session.on_event(io, &json!({"type":"agent_stream","payload":{
                        "agentId":"agent","epoch":"live","seq":seq,
                        "event":{"type":"timeline","provider":"omp","turnId":"live","item":item}
                    }}));
                            session.project();
                            Rc::new(Snap::of(session, false))
                        })
                        .unwrap()
                })
            };
            let side = |status| {
                json!({"type":"tool_call","name":"BTW","callId":"aside","status":status,
                "metadata":{"source":"omp_btw","outOfBand":true}})
            };
            let chunk = |text| json!({"type":"assistant_message","text":text});
            emit(json!({"type":"tool_call","name":"eval","callId":"outer","status":"running"}));
            emit(chunk("A"));
            emit(json!({"type":"notification","message":"/btw why","metadata":{"outOfBand":true}}));
            panel.snap = Some(emit(side("running")));
            panel.rebuild_items(look, 0.0);
            assert_eq!(panel.items[2].id, "perm:approval");
            let approval = |panel: &ChatPanel| {
                let RowKind::Permission { request, .. } = &panel.items[2].kind else {
                    unreachable!()
                };
                request.clone()
            };
            let request = approval(&panel);
            let previous = panel.items[3].clone();
            emit(chunk("B"));
            panel.snap = Some(emit(chunk("C")));
            panel.rebuild_items(look, 0.0);
            assert_eq!(previous.stream_row().unwrap().entry["item"]["text"], "A");
            assert_eq!(
                panel.entry_of("stream:seq:2").unwrap()["item"]["text"],
                "ABC"
            );
            assert!(Rc::ptr_eq(&request, &approval(&panel)));

            // An update to the side call in a skipped batch must not be
            // mistaken for the subsequent foreground-only publication.
            emit(side("completed"));
            panel.snap = Some(emit(chunk("D")));
            panel.rebuild_items(look, 0.0);
            assert_eq!(
                panel.entry_of("stream:seq:4").unwrap()["item"]["status"],
                "completed"
            );
            panel.snap = Some(emit(
                json!({"type":"assistant_message","text":"","ompRequest":{"totalTokens":32}}),
            ));
            panel.rebuild_items(look, 0.0);
            let reply = panel.items[3].stream_row().unwrap();
            assert_eq!(reply.entry["item"]["text"], "ABCD");
            assert_eq!(reply.entry["seqEnd"], 9);
            assert_eq!(reply.usage_facts().unwrap().total, Some(32));
            with_store(|store| store.release_view(&mut cx, panel.uid));
        });
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn subagent_rows_order_mixed_children_by_creation_not_progress() {
        let _events = IMAGE_EVENTS.lock().unwrap();
        with_native_panel(|mut cx, mut panel, _ui| {
            panel.set_target(
                &mut cx,
                ChatTarget {
                    host_id: "host".into(),
                    agent_id: "ordered-parent".into(),
                    ..Default::default()
                },
            );
            panel.host.managed_children.push((
                "host".into(),
                Arc::new(json!({"id":"managed","title":"Managed","provider":"omp",
                    "createdAt":"2026-01-01T10:00:01Z"})),
            ));
            let mut snap = snapshot();
            snap.agent = Arc::new(json!({"provider":"omp"}));
            snap.subagents = Rc::new(vec![
                json!({"id":"old","createdAt":"2026-01-01T10:00:00Z","status":"running"}),
                json!({"id":"A","createdAt":"2026-01-01T10:00:02Z"}),
                json!({"id":"B","createdAt":"2026-01-01T10:00:02Z"}),
            ]);
            panel.snap = Some(Rc::new(snap.clone()));
            let rows = panel.subagent_rows();
            fn ids(rows: &[SubagentRow]) -> Vec<&str> {
                rows.iter().map(|row| row.id.as_str()).collect()
            }
            assert_eq!(ids(&rows), ["B", "A", "managed", "old"]);
            assert_eq!(rows[0].label().as_deref(), Some("agent://B"));
            assert_eq!(rows[2].label().as_deref(), Some("Managed"));
            let children = Rc::make_mut(&mut snap.subagents);
            children[0]["updatedAt"] = json!("2026-01-01T10:00:03Z");
            children[0]["status"] = json!("completed");
            children.reverse();
            panel.snap = Some(Rc::new(snap));
            assert_eq!(ids(&panel.subagent_rows()), ids(&rows));
        });
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn subagent_rows_show_omp_write_address_without_changing_child_identity() {
        let _events = IMAGE_EVENTS.lock().unwrap();
        with_native_panel(|mut cx, mut panel, _ui| {
            panel.set_target(
                &mut cx,
                ChatTarget {
                    host_id: "host".into(),
                    agent_id: "write-parent".into(),
                    subagent_id: Some("Scout".into()),
                    ..Default::default()
                },
            );
            panel.host.server_info = json!({"features":{"providerSubagentNesting":true}});
            let mut snap = snapshot();
            snap.agent = Arc::new(json!({"provider":"work"}));
            snap.subagents = Rc::new(vec![json!({
                "provider":"work","id":"Scout.Check-2","parentSubagentId":"Scout",
                "title":"reviewer · model (host)","description":"코드 검토"
            })]);
            panel.snap = Some(Rc::new(snap.clone()));
            assert_eq!(
                panel.subagent_rows()[0].label().as_deref(),
                Some("코드 검토")
            );
            Arc::make_mut(&mut snap.agent)["providerFamily"] = json!("omp");
            panel.snap = Some(Rc::new(snap));
            let rows = panel.subagent_rows();
            let child = &rows[0];
            assert_eq!(child.omp_address.as_deref(), Some("agent://Scout.Check-2"));
            assert_eq!(
                child.row_subtitle().as_deref(),
                Some("reviewer · model (host)")
            );
            let tab = panel.subagent_target(child);
            assert_eq!(
                tab.title.as_deref(),
                Some("agent://Scout.Check-2 · 코드 검토")
            );
            assert_eq!(tab.id.as_deref(), Some("Scout.Check-2"));
            assert_eq!(tab.data["parentAgentId"], "write-parent");
        });
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn subagent_rows_follow_descriptor_nesting_parent_provider_and_hidden_changes() {
        let _events = IMAGE_EVENTS.lock().unwrap();
        with_native_panel(|mut cx, mut panel, mut ui| {
            let target = ChatTarget {
                host_id: "host".into(),
                agent_id: "track-parent".into(),
                ..Default::default()
            };
            panel.set_target(&mut cx, target.clone());
            let mut snap = snapshot();
            snap.agent = Arc::new(json!({"provider":"omp"}));
            snap.subagents = Rc::new(vec![
                json!({"id":"a","status":"completed"}),
                json!({"id":"b","parentSubagentId":"a","status":"completed"}),
            ]);
            panel.snap = Some(Rc::new(snap.clone()));
            let original = panel.subagent_rows();
            assert_eq!(original.len(), 2);
            snap.version += 1;
            panel.snap = Some(Rc::new(snap.clone()));
            assert!(Rc::ptr_eq(&original, &panel.subagent_rows()));
            panel.host.server_info = json!({"features":{"providerSubagentNesting":true}});
            assert_eq!(panel.subagent_rows().len(), 1);
            Arc::make_mut(&mut snap.agent)["provider"] = json!("codex");
            panel.snap = Some(Rc::new(snap.clone()));
            assert_eq!(panel.subagent_rows()[0].provider, "codex");
            Rc::make_mut(&mut snap.subagents)[0]["title"] = json!("updated");
            panel.snap = Some(Rc::new(snap.clone()));
            assert_eq!(panel.subagent_rows()[0].title.as_deref(), Some("updated"));
            with_store(|store| store.hide_subagents("host", "track-parent", ["a", "b"]));
            assert!(panel.subagent_rows().is_empty());
            for id in ["a", "b"] {
                ui.events.push(psess_gui_core::CoreEvent::HostEvent {
                    host_id:"host".into(),
                    event:json!({"type":"agent.provider_subagents.update","payload":{"kind":"upsert",
                        "subagent":{"parentAgentId":"track-parent","id":id,"status":"running"}}})
                });
                super::super::store::handle_event(&mut cx, &Event::Signal, &mut ui);
                ui.events.clear();
                assert_eq!(panel.subagent_rows()[0].id, "a");
            }
            panel.set_target(
                &mut cx,
                ChatTarget {
                    subagent_id: Some("a".into()),
                    ..target
                },
            );
            panel.snap = Some(Rc::new(snap));
            assert!(panel.subagent_rows().is_empty());
            panel.host.server_info = json!({"features":{"providerSubagentNesting":true}});
            assert_eq!(panel.subagent_rows()[0].id, "b");
        });
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn streaming_usage_keeps_queued_text_and_reprojects_corrections_and_completion() {
        with_native_panel(|mut cx, mut panel, _ui| {
            panel.set_target(
                &mut cx,
                ChatTarget {
                    host_id: "host".into(),
                    agent_id: "agent".into(),
                    ..Default::default()
                },
            );
            let look = panel.look(1024.0);
            let mut snap = snapshot();
            snap.running = true;
            snap.agent = Arc::new(json!({"provider":"omp","activeTurn":{"turnId":"b"},
                "queuedMessages":[{"clientMessageId":"q","text":"later"}]}));
            snap.timeline = Rc::new(vec![
                Rc::new(
                    json!({"turnId":"a","seqStart":1,"item":{"type":"user_message","text":"first"}}),
                ),
                Rc::new(
                    json!({"turnId":"a","seqStart":2,"item":{"type":"assistant_message","text":"answer",
                    "ompRequest":{"totalTokens":10}}}),
                ),
                Rc::new(
                    json!({"turnId":"b","seqStart":3,"item":{"type":"user_message","text":"second"}}),
                ),
                Rc::new(
                    json!({"turnId":"b","seqStart":4,"item":{"type":"assistant_message","text":"partial"}}),
                ),
            ]);
            let publish = |panel: &mut ChatPanel, snap: &Snap| {
                panel.snap = Some(Rc::new(snap.clone()));
                panel.rebuild_items(look, 0.0);
            };
            let totals = |panel: &ChatPanel| {
                panel
                    .items
                    .iter()
                    .filter_map(|item| item.stream_row()?.usage_facts()?.total)
                    .collect::<Vec<_>>()
            };
            publish(&mut panel, &snap);
            let original = panel
                .items
                .iter()
                .find(|item| item.seq() == Some(4))
                .unwrap()
                .clone();
            for n in 1..=16 {
                snap.version += 1;
                let tail = Rc::make_mut(&mut Rc::make_mut(&mut snap.timeline)[3]);
                tail["item"]["text"] = json!(format!("answer {n}"));
                tail["seqEnd"] = json!(4 + n);
                publish(&mut panel, &snap);
                let texts = panel
                    .items
                    .iter()
                    .filter_map(|item| match &item.kind {
                        RowKind::Entry { row, .. } => row.entry["item"]["text"].as_str(),
                        _ => None,
                    })
                    .collect::<Vec<_>>();
                assert_eq!(texts[3], format!("answer {n}"));
                assert_eq!(texts[4], "later");
                assert_eq!(totals(&panel), [10]);
            }
            assert_eq!(
                original.stream_row().unwrap().entry["item"]["text"],
                "partial"
            );

            // A terminal chunk can carry the request facts without new text.
            panel.host.preferences = json!({"requestUsageDisplay":"each"});
            panel.rebuild_items(look, 0.0);
            snap.version += 1;
            Rc::make_mut(&mut Rc::make_mut(&mut snap.timeline)[3])["item"]["ompRequest"] =
                json!({"totalTokens":20});
            publish(&mut panel, &snap);
            assert_eq!(totals(&panel), [10, 20]);
            panel.host.preferences = json!({"requestUsageDisplay":"hidden"});
            panel.rebuild_items(look, 0.0);
            assert!(totals(&panel).is_empty());
            panel.host.preferences = json!({"requestUsageDisplay":"turn"});
            panel.rebuild_items(look, 0.0);
            assert_eq!(totals(&panel), [10]);

            // Replayed data has the same length and sequence numbers, but
            // earlier usage must change, not just the newest text.
            snap.version += 1;
            Rc::make_mut(&mut Rc::make_mut(&mut snap.timeline)[1])["item"]["ompRequest"] =
                json!({"totalTokens":12});
            publish(&mut panel, &snap);
            assert_eq!(totals(&panel), [12]);
            snap.version += 1;
            snap.running = false;
            snap.has_newer = true;
            snap.agent = Arc::new(json!({"provider":"omp","status":"idle"}));
            publish(&mut panel, &snap);
            assert_eq!(totals(&panel), [12]);
            snap.version += 1;
            snap.has_newer = false;
            publish(&mut panel, &snap);
            assert_eq!(totals(&panel), [12, 20]);
            assert!(panel.items.iter().any(|i| i.id == "footer:seq:4"));
        });
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn omp_btw_does_not_extend_the_main_turn_or_take_its_usage_and_footer() {
        with_native_panel(|mut cx, mut panel, _| {
            panel.set_target(
                &mut cx,
                ChatTarget {
                    host_id: "host".into(),
                    agent_id: "agent".into(),
                    ..Default::default()
                },
            );
            let mut snap = snapshot();
            snap.agent = Arc::new(json!({"provider":"omp"}));
            snap.timeline = Rc::new(vec![
                Rc::new(
                    json!({"turnId":"main","seqStart":1,"timestamp":"1970-01-01T00:00:01Z",
                    "item":{"type":"user_message","text":"ask"}}),
                ),
                Rc::new(
                    json!({"turnId":"main","seqStart":2,"timestamp":"1970-01-01T00:00:04Z",
                    "item":{"type":"assistant_message","text":"done","ompRequest":{"totalTokens":42}}}),
                ),
                Rc::new(json!({"seqStart":3,"timestamp":"1970-01-01T00:00:30Z",
                    "item":{"type":"notification","message":"/btw why","metadata":{"outOfBand":true}}})),
                Rc::new(json!({"seqStart":4,"timestamp":"1970-01-01T00:00:55Z",
                    "item":{"type":"tool_call","name":"BTW","callId":"q","status":"completed",
                        "metadata":{"source":"omp_btw","outOfBand":true}}})),
            ]);
            for next in [false, true] {
                if next {
                    Rc::make_mut(&mut snap.timeline)
                        .push(Rc::new(json!({"turnId":"next","seqStart":5,
                        "item":{"type":"user_message","text":"next"}})));
                    snap.version += 1;
                }
                panel.snap = Some(Rc::new(snap.clone()));
                panel.rebuild_items(panel.look(420.0), 0.0);
                let answer = panel
                    .items
                    .iter()
                    .position(|item| item.seq() == Some(2))
                    .unwrap();
                let reply = panel.items[answer].stream_row().unwrap();
                assert_eq!(reply.usage_facts().unwrap().total, Some(42));
                let footers = panel
                    .items
                    .iter()
                    .enumerate()
                    .filter_map(|(i, item)| match &item.kind {
                        RowKind::Footer {
                            response: Some(response),
                            timing: Some(t),
                        } => Some((
                            i,
                            response.sources().last().unwrap()["seqStart"]
                                .as_i64()
                                .unwrap(),
                            t.completed_at,
                        )),
                        _ => None,
                    })
                    .collect::<Vec<_>>();
                assert_eq!(footers, [(answer + 1, 2, 4000)]);
            }
        });
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn waiting_for_an_autonomous_turn_does_not_reopen_the_previous_reply() {
        with_native_panel(|mut cx, mut panel, _| {
            panel.set_target(
                &mut cx,
                ChatTarget {
                    host_id: "host".into(),
                    agent_id: "agent".into(),
                    ..Default::default()
                },
            );
            let mut snap = snapshot();
            snap.running = true;
            snap.agent = Arc::new(json!({"provider":"omp","activeTurn":{"turnId":"next"}}));
            snap.timeline = Rc::new(vec![Rc::new(json!({"seqStart":1,"turnId":"previous",
                "timestamp":"1970-01-01T00:00:05Z",
                "item":{"type":"assistant_message","text":"finished","ompRequest":{"totalTokens":42}}}))]);
            panel.snap = Some(Rc::new(snap));
            panel.rebuild_items(panel.look(420.0), 0.0);
            assert_eq!(
                panel.items[1]
                    .stream_row()
                    .unwrap()
                    .usage_facts()
                    .unwrap()
                    .total,
                Some(42)
            );
            assert!(panel.items.iter().any(|r| matches!(
                r.kind,
                RowKind::Entry {
                    streaming: false,
                    ..
                }
            )));
        });
    }

    fn snapshot() -> Snap {
        Snap::of(
            &ChatSession::new(
                SessionKey {
                    host_id: "host".into(),
                    agent_id: "agent".into(),
                    subagent_id: None,
                },
                true,
            ),
            false,
        )
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn pending_fork_keeps_original_settings_and_does_not_resurrect_removed_history() {
        use crate::features::composer::{
            ComposerKind, ComposerTarget, controller::Controller, service,
        };
        with_native_panel(|mut cx, mut panel, mut ui| {
            let host = uuid::Uuid::new_v4().to_string();
            panel.set_target(
                &mut cx,
                ChatTarget {
                    host_id: host.clone(),
                    workspace_id: "workspace".into(),
                    agent_id: "source".into(),
                    cwd: Some("/project".into()),
                    ..Default::default()
                },
            );
            panel.ensure_session(&mut cx, &mut ui, true);
            panel.host.server_info = json!({"features":{"agentForkContext":true}});
            let mut snap = snapshot();
            snap.agent = Arc::new(
                json!({"provider":"omp","model":"original","currentModeId":"plan",
                "thinkingOptionId":"high","features":[{"id":"fast","value":true}]}),
            );
            panel.snap = Some(Rc::new(snap));
            panel.fork(&mut cx, &mut ui, json!({}), None);
            panel.snap = Some(Rc::new(snapshot()));
            panel.fork(&mut cx, &mut ui, json!({}), None);
            let attachment = json!({"type":"text","contextKind":"chat_history","text":"earlier"});
            panel.on_completion(
                &mut cx,
                &mut ui,
                Completion {
                    kind: ActionKind::Fork,
                    result: Ok(json!({"attachment":attachment})),
                },
            );
            let UiEffect::OpenDraft { draft_id, data, .. } = ui.effects.last().unwrap() else {
                panic!("missing fork draft")
            };
            let target = ComposerTarget {
                host_id: host,
                workspace_id: "workspace".into(),
                kind: ComposerKind::Draft,
                id: draft_id.clone(),
                data: data.clone(),
                ..Default::default()
            };
            service::with(|svc| svc.drafts.load(&json!({})));
            let mut composer = Controller::new(1);
            composer.set_target(&mut ui, target.clone());
            let draft = composer.draft();
            assert_eq!(
                draft.fields["config"],
                json!({"provider":"omp","cwd":"/project","model":"original","modeId":"plan",
                "thinkingOptionId":"high","featureValues":{"fast":true}})
            );
            assert_eq!(draft.fields["attachments"], json!([attachment]));
            assert_eq!(draft.text(), "");
            composer.remove_attachment(0);
            let mut reopened = Controller::new(2);
            reopened.set_target(&mut ui, target);
            assert_eq!(reopened.draft().fields["attachments"], json!([]));
            with_store(|store| store.release_view(&mut cx, panel.uid));
        });
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn only_the_last_text_streams_until_the_model_waits_for_background_work() {
        with_native_panel(|mut cx, mut panel, _| {
            panel.set_target(
                &mut cx,
                ChatTarget {
                    host_id: "host".into(),
                    agent_id: "agent".into(),
                    ..Default::default()
                },
            );
            let mut snap = snapshot();
            snap.running = true;
            snap.agent = Arc::new(json!({"provider":"omp","activeTurn":{"turnId":"t"}}));
            snap.timeline = Rc::new(vec![
                Rc::new(json!({"seqStart":1,"turnId":"t",
                    "item":{"type":"assistant_message","text":"already received"}})),
                Rc::new(json!({"seqStart":2,"turnId":"t",
                    "item":{"type":"reasoning","text":"working"}})),
            ]);
            let look = panel.look(420.0);
            let mut pacing = |snap: &Snap| {
                panel.snap = Some(Rc::new(snap.clone()));
                panel.rebuild_items(look, 0.0);
                panel
                    .items
                    .iter()
                    .filter_map(|item| match item.kind {
                        RowKind::Entry { streaming, .. } => Some(streaming),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
            };
            assert_eq!(pacing(&snap), [false, true]);
            snap.version += 1;
            Rc::make_mut(&mut snap.timeline).push(Rc::new(json!({"seqStart":3,
                "item":{"type":"notification","message":"/queue","metadata":{"outOfBand":true}}})));
            assert_eq!(pacing(&snap), [false, true, false]);
            snap.version += 1;
            Arc::make_mut(&mut snap.agent)["activeTurn"]["waitingFor"] = json!("background_work");
            assert_eq!(pacing(&snap), [false, false, false]);
        });
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn child_text_does_not_inherit_the_parent_wait_marker_or_timer() {
        with_native_panel(|mut cx, mut panel, ui| {
            panel.set_target(
                &mut cx,
                ChatTarget {
                    host_id: "host".into(),
                    agent_id: "agent".into(),
                    subagent_id: Some("child".into()),
                    ..Default::default()
                },
            );
            panel.host.connected = true;
            let mut snap = snapshot();
            snap.running = true;
            snap.agent = Arc::new(json!({"provider":"omp","activeTurn":{"turnId":"parent",
                "startedAt":"1970-01-01T00:00:01Z","waitingFor":"background_work"}}));
            snap.timeline = Rc::new(vec![Rc::new(json!({"seqStart":1,"turnId":"child",
                "item":{"type":"reasoning","text":"working","ompRequest":{"totalTokens":42}}}))]);
            panel.snap = Some(Rc::new(snap));
            let look = panel.look(420.0);
            panel.rebuild_items(look, 0.0);
            let ctx = panel.row_context(look, &ui.core);
            assert!(ctx.footer.live && !ctx.footer.awaiting_work);
            assert!(ctx.footer.started_ms.is_none());
            assert!(panel.items.iter().any(|r| matches!(
                r.kind,
                RowKind::Entry {
                    streaming: true,
                    ..
                }
            )));
            assert!(panel.items[1].stream_row().unwrap().usage_facts().is_none());
        });
    }

    #[test]
    fn toast_and_sync_chrome_leave_timeline_retained() {
        let before = snapshot();
        let mut after = before.clone();
        after.version += 1;
        after.notice = Some("updated".into());
        after.error = Some("retry failed".into());
        after.sync = SyncStatus::Retrying;
        assert!(!before.rows_changed(&after));
    }

    #[test]
    fn transcript_and_permission_changes_invalidate_timeline() {
        let before = snapshot();
        let mut after = before.clone();
        after.timeline = Rc::new(vec![Rc::new(json!({"seqStart": 1}))]);
        assert!(before.rows_changed(&after));
        after = before.clone();
        Rc::make_mut(&mut after.permissions)
            .push(("permission".into(), json!({"id": "permission"})));
        assert!(before.rows_changed(&after));
    }

    fn cursor(epoch: &str, seq: i64) -> Cursor {
        Cursor {
            epoch: epoch.to_owned(),
            seq,
        }
    }

    fn rows(ids: &[(&str, f64)]) -> Vec<RowItem> {
        ids.iter()
            .map(|(id, height)| RowItem {
                id: (*id).to_owned(),
                kind: RowKind::Inset(*height),
            })
            .collect()
    }

    #[test]
    fn scrolling_back_keeps_visible_rows_warm_and_restores_evicted_selection() {
        let mut cache = RowPresentations::default();
        let rows: Vec<_> = (0..130)
            .map(|_| Rc::new(RefCell::new(RowState::default())))
            .collect();
        for row in &rows {
            row.borrow_mut().preparing_height(245.0, 320.0, false);
            cache.present(row);
        }
        rows[1].borrow_mut().selection = Some((1, 7));
        cache.finish_frame();
        assert!(rows.iter().all(|row| !row.borrow().presentation_restoring));

        // An upward measurement revisits the oldest row. The two coldest
        // remaining rows must give way, not the reader's anchor.
        cache.present(&rows[0]);
        cache.present(&rows[0]);
        cache.finish_frame();
        assert!(!rows[0].borrow().presentation_restoring);
        assert!(rows[1].borrow().presentation_restoring);
        assert!(rows[2].borrow().presentation_restoring);
        assert!(!rows[3].borrow().presentation_restoring);

        cache.present(&rows[1]);
        cache.finish_frame();
        let mut restored = rows[1].borrow_mut();
        assert_eq!(restored.preparing_height(0.0, 320.0, true), 245.0);
        assert_eq!(restored.selection, Some((1, 7)));
        assert!(rows[3].borrow().presentation_restoring);
        assert!(!rows[0].borrow().presentation_restoring);
    }

    #[test]
    fn repeated_prepends_preserve_current_reader_row_and_pixel_offset() {
        let original = rows(&[
            ("history-start", 48.0),
            ("a", 170.0),
            ("b", 35.0),
            ("c", 420.0),
        ]);
        let first_page = rows(&[
            ("history-start", 48.0),
            ("older-a", 310.0),
            ("older-b", 27.0),
            ("a", 170.0),
            ("b", 35.0),
            ("c", 420.0),
        ]);
        assert_eq!(
            remap_reading_anchor(&original, &first_page, (1, -37.5)),
            Some((3, -37.5))
        );

        // The reader moved into older-b while the second request was in flight.
        let second_page = rows(&[
            ("history-start", 48.0),
            ("oldest", 750.0),
            ("older-a", 310.0),
            ("older-b", 27.0),
            ("a", 170.0),
            ("b", 35.0),
            ("c", 420.0),
        ]);
        assert_eq!(
            remap_reading_anchor(&first_page, &second_page, (2, -12.0)),
            Some((3, -12.0))
        );
        assert_eq!(
            remap_reading_anchor(&second_page, &second_page, (6, -80.0)),
            Some((6, -80.0))
        );
    }

    #[test]
    fn prepend_absorbed_overview_group_preserves_its_anchor() {
        let entry =
            |seq| Rc::new(json!({"seqStart": seq, "seqEnd": seq, "item": {"type": "tool_call"}}));
        let group = |id: &str, entries: Vec<Rc<Value>>| {
            let stream = StreamRow {
                entry: entries.last().unwrap().clone(),
                group: Some(Rc::new(entries)),
                fold: None,
                usage: Default::default(),
            };
            RowItem {
                id: id.to_owned(),
                kind: RowKind::Entry {
                    row: stream,
                    previous_tasks: None,
                    footer_below: false,
                    streaming: false,
                    gap_below: 0.0,
                },
            }
        };
        let previous = vec![group("group:20", vec![entry(20), entry(21)])];
        let next = vec![group("group:10", vec![entry(10), entry(20), entry(21)])];
        assert_eq!(
            remap_reading_anchor(&previous, &next, (0, -18.0)),
            Some((0, -18.0))
        );
        let replacement = vec![group("group:30", vec![entry(30)])];
        assert_eq!(
            remap_reading_anchor(&previous, &replacement, (0, -18.0)),
            None
        );
    }

    #[test]
    fn older_pages_require_threshold_reentry_after_filling_viewport() {
        let mut paging = OlderPaging::default();
        assert!(paging.observe(true, false, true));
        paging.request = Some(cursor("epoch", 100));
        assert!(!paging.observe(true, false, true));
        paging.settled(Some(&cursor("epoch", 80)));
        assert!(!paging.observe(true, false, true));
        assert!(!paging.observe(true, false, true));
        assert!(!paging.observe(false, false, true));
        assert!(paging.observe(true, false, true));
    }

    #[test]
    fn compacted_pages_continue_only_while_short_and_making_progress() {
        let mut paging = OlderPaging::default();
        assert!(paging.observe(true, true, true));
        paging.request = Some(cursor("epoch", 100));
        paging.settled(Some(&cursor("epoch", 80)));
        assert!(paging.observe(true, true, true));
        paging.request = Some(cursor("epoch", 80));
        paging.settled(Some(&cursor("epoch", 60)));
        assert!(!paging.observe(true, false, true));

        assert!(!paging.observe(false, false, true));
        assert!(paging.observe(true, true, true));
        paging.request = Some(cursor("epoch", 60));
        paging.settled(Some(&cursor("epoch", 60)));
        assert!(!paging.observe(true, true, true));
    }

    #[test]
    fn older_reply_does_not_pull_reader_back_after_scrolling_away() {
        let mut paging = OlderPaging::default();
        assert!(paging.observe(true, false, true));
        paging.request = Some(cursor("epoch", 100));
        assert!(!paging.observe(false, false, false));
        paging.settled(Some(&cursor("epoch", 80)));
        assert!(!paging.observe(false, false, true));
        assert!(paging.observe(true, false, true));
    }

    #[test]
    fn epoch_replacement_is_not_progress_for_short_page_continuation() {
        let mut paging = OlderPaging::default();
        assert!(!paging.observe(true, true, false));
        assert!(paging.observe(true, true, true));
        paging.request = Some(cursor("old", 100));
        paging.settled(Some(&cursor("new", 20)));
        assert!(!paging.observe(true, true, true));
    }
}
