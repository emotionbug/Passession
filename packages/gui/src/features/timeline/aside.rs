//! Side questions (OMP `/btw`): asked beside the main turn and answered
//! without entering its transcript. Their rows stay in the timeline as the
//! durable record, but the conversation shows only a one-line marker. This
//! surface owns the thread: a docked column on a wide pane, a modal bottom
//! sheet elsewhere.

use super::canvas::*;
use super::composer_bridge::SideBadge;
use super::i18n::t;
use super::markdown::{self, MdOpts};
use super::paint::{Draw, RowState};
use super::tool_sheet::SheetMotion;
use crate::common::overlay::TapTarget;
use makepad_widgets::*;
use serde_json::Value;
use std::cell::Cell;
use std::rc::{Rc, Weak};

/// The pane keeps at least a non-compact conversation beside the column.
pub(super) const DOCK_MIN_PANE: f64 = 920.0;
/// The sheet rises from below the pane's edge, not from mid-height.
pub(super) const SHEET_TRAVEL: f64 = 0.85;
const MAX_TURNS: usize = 200;
const SCROLL: &str = "aside:y";
const DETACHED: &str = "aside:detached";
const EXCERPT_CHARS: usize = 1200;

pub(super) fn dock_width(pane: f64) -> f64 {
    (pane * 0.34).clamp(320.0, 440.0)
}

/// The sheet's settled card inside the pane.
pub(super) fn sheet_rect(bounds: Rect) -> Rect {
    let w = bounds.size.x.min(640.0);
    let h = (bounds.size.y * 0.82)
        .max(bounds.size.y.min(360.0))
        .min((bounds.size.y - 8.0).max(1.0));
    rect_xywh(
        bounds.pos.x + (bounds.size.x - w) * 0.5,
        bounds.pos.y + bounds.size.y - h,
        w,
        h,
    )
}

pub(super) fn is_turn(item: &Value) -> bool {
    item["type"] == "tool_call" && item["metadata"]["source"] == "omp_btw"
}

/// The panel owns these commands' receipts; `/btw-history` keeps its output.
pub(super) fn is_receipt(item: &Value) -> bool {
    item["type"] == "notification"
        && item["metadata"]["outOfBand"] == true
        && item["level"] != "error"
        && item["message"].as_str().is_some_and(|text| {
            let name = text
                .strip_prefix('/')
                .and_then(|rest| rest.split_whitespace().next())
                .unwrap_or_default();
            ["btw", "btw-reply", "btw-stop"]
                .iter()
                .any(|command| name.eq_ignore_ascii_case(command))
        })
}

fn seq_of(entry: &Value) -> i64 {
    entry["seqStart"].as_i64().unwrap_or(0)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Status {
    Running,
    Done,
    Canceled,
    Failed,
}

/// One question and its answer. The row itself stays shared with the session.
#[derive(Clone, Debug)]
pub(super) struct Turn {
    entry: Rc<Value>,
    pub topic: String,
    pub seq: i64,
    measurement: Cell<Option<Measurement>>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct MeasureKey {
    width: f64,
    theme: u64,
    compact: bool,
    revision: u64,
}

#[derive(Clone, Copy, Debug)]
struct Measurement {
    key: MeasureKey,
    height: f64,
}

impl Turn {
    fn item(&self) -> &Value {
        &self.entry["item"]
    }

    pub fn call(&self) -> &str {
        self.item()["callId"].as_str().unwrap_or_default()
    }

    pub fn question(&self) -> &str {
        self.item()["detail"]["label"].as_str().unwrap_or_default()
    }

    pub fn answer(&self) -> &str {
        self.item()["detail"]["text"].as_str().unwrap_or_default()
    }

    pub fn status(&self) -> Status {
        match self.item()["status"].as_str() {
            Some("running") => Status::Running,
            Some("completed") => Status::Done,
            Some("canceled") => Status::Canceled,
            _ => Status::Failed,
        }
    }

    pub fn error(&self) -> Option<&str> {
        let error = &self.item()["error"];
        error
            .as_str()
            .or_else(|| error["message"].as_str())
            .filter(|e| !e.is_empty())
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Absorbed {
    pub changed: bool,
    /// A question began after the conversation was loaded.
    pub started: bool,
    /// An answer settled after the conversation was loaded.
    pub finished: bool,
}

/// Every side turn this view has seen, oldest first. The session may trim
/// its retained history under a docked column; the thread must not shrink.
#[derive(Default)]
pub(super) struct Threads {
    turns: Vec<Turn>,
    primed: bool,
    tail: i64,
    /// A replacement page may change a settled answer without moving either cursor.
    head: Weak<Value>,
}

impl Threads {
    pub fn turns(&self) -> &[Turn] {
        &self.turns
    }

    pub fn running(&self) -> Option<&Turn> {
        self.turns
            .iter()
            .rev()
            .find(|turn| turn.status() == Status::Running)
    }

    pub fn find(&self, call: &str) -> Option<&Turn> {
        self.turns.iter().find(|turn| turn.call() == call)
    }

    pub fn tail(&self) -> i64 {
        self.tail
    }

    /// `hydrated`: the window is the conversation's own history, so later
    /// rows are news rather than a first page.
    pub fn absorb(&mut self, timeline: &[Rc<Value>], hydrated: bool) -> Absorbed {
        let mut out = Absorbed::default();
        let Some(head) = timeline.first() else {
            self.primed |= hydrated;
            return out;
        };
        let replaced = self.head.as_ptr() != Rc::as_ptr(head);
        let floor = if replaced || !self.primed {
            i64::MIN
        } else {
            self.turns
                .iter()
                .filter(|turn| turn.status() == Status::Running)
                .map(|turn| turn.seq)
                .min()
                .map_or(self.tail, |live| live.min(self.tail))
        };
        let fresh_after = self.tail;
        let primed = self.primed;
        for entry in timeline.iter().rev() {
            let seq = seq_of(entry);
            if seq < floor {
                break;
            }
            let item = &entry["item"];
            if !is_turn(item) {
                continue;
            }
            let Some(call) = item["callId"].as_str() else {
                continue;
            };
            if let Some(turn) = self.turns.iter_mut().find(|turn| turn.call() == call) {
                if Rc::ptr_eq(&turn.entry, entry) {
                    continue;
                }
                let was = turn.status();
                turn.entry = entry.clone();
                turn.measurement.set(None);
                out.changed = true;
                out.finished |= was == Status::Running && turn.status() != Status::Running;
                continue;
            }
            let turn = Turn {
                entry: entry.clone(),
                topic: item["metadata"]["recordId"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned(),
                seq,
                measurement: Cell::new(None),
            };
            if primed && seq > fresh_after {
                // The first snapshot of a fast answer can already be terminal.
                out.started = true;
                out.finished |= turn.status() != Status::Running;
            }
            let at = self.turns.partition_point(|known| known.seq <= seq);
            self.turns.insert(at, turn);
            out.changed = true;
        }
        if let Some(last) = timeline.last() {
            self.tail = self.tail.max(seq_of(last));
        }
        if replaced {
            self.head = Rc::downgrade(head);
        }
        self.primed |= hydrated;
        // Never evict answers that still have a marker in the loaded page.
        if self.turns.len() > MAX_TURNS {
            let evictable = self.turns.partition_point(|turn| turn.seq < seq_of(head));
            self.turns
                .drain(..evictable.min(self.turns.len() - MAX_TURNS));
        }
        out
    }
}

/// Commands from other windows and other out-of-band tools share this timeline.
fn failure_after(timeline: &[Rc<Value>], floor: i64, message_id: uuid::Uuid) -> Option<String> {
    timeline
        .iter()
        .rev()
        .take_while(|entry| seq_of(entry) > floor)
        .find_map(|entry| {
            let item = &entry["item"];
            (item["type"] == "notification"
                && item["level"] == "error"
                && item["metadata"]["outOfBand"] == true
                && item["metadata"]["clientMessageId"]
                    .as_str()
                    .and_then(|id| uuid::Uuid::try_parse(id).ok())
                    == Some(message_id))
            .then(|| item["message"].as_str())
            .flatten()
        })
        .map(|message| {
            message
                .split_once(": ")
                .filter(|(prefix, _)| prefix.ends_with("failed"))
                .map_or(message, |(_, detail)| detail)
                .to_owned()
        })
}

/// A long selection is context, not the question: keep its head.
pub(super) fn excerpt(text: &str) -> String {
    let text = text.trim();
    match text.char_indices().nth(EXCERPT_CHARS) {
        Some((end, _)) => format!("{}…", text[..end].trim_end()),
        None => text.to_owned(),
    }
}

/// The question as OMP receives it: the excerpt follows as a block quote.
pub(super) fn compose(question: &str, quote: Option<&str>) -> String {
    let question = question.trim();
    let Some(quote) = quote.map(str::trim).filter(|quote| !quote.is_empty()) else {
        return question.to_owned();
    };
    let mut text = String::with_capacity(question.len() + quote.len() + 16);
    text.push_str(question);
    text.push('\n');
    for line in quote.lines() {
        text.push_str("\n> ");
        text.push_str(line);
    }
    text
}

/// Undo [`compose`] for display; any other text is all question.
pub(super) fn split_quote(text: &str) -> (&str, Option<String>) {
    let Some((question, quote)) = text.split_once("\n\n> ") else {
        return (text, None);
    };
    let mut lines = Vec::new();
    for (index, line) in quote.lines().enumerate() {
        let line = if index == 0 {
            line
        } else {
            match line.strip_prefix("> ").or_else(|| line.strip_prefix('>')) {
                Some(line) => line,
                None => return (text, None),
            }
        };
        lines.push(line);
    }
    (question, Some(lines.join("\n")))
}

pub(super) fn command(topic: Option<&str>, text: &str) -> String {
    match topic {
        Some(topic) => format!("/btw-reply @{topic} {text}"),
        None => format!("/btw {text}"),
    }
}

/// What the operator hands to the main agent: quoted, so their own words stand apart.
pub(super) fn forward_text(question: &str, answer: &str) -> String {
    let (question, _) = split_quote(question);
    let mut text = String::with_capacity(question.len() + answer.len() + 32);
    for (index, line) in question.trim().lines().enumerate() {
        text.push_str(if index == 0 { "> **Q.** " } else { "> " });
        text.push_str(line);
        text.push('\n');
    }
    text.push_str(">\n");
    for line in answer.trim().lines() {
        text.push('>');
        if !line.is_empty() {
            text.push(' ');
            text.push_str(line);
        }
        text.push('\n');
    }
    text.push('\n');
    text
}

/// A question sent from this panel that the provider has not echoed yet.
pub(super) struct Pending {
    pub message_id: uuid::Uuid,
    pub text: String,
    pub topic: Option<String>,
    /// Newest known row when it was sent.
    pub floor: i64,
}

impl Pending {
    pub fn outcome(&self, timeline: &[Rc<Value>], threads: &Threads) -> Option<Result<(), String>> {
        if let Some(message) = failure_after(timeline, self.floor, self.message_id) {
            return Some(Err(message));
        }
        threads
            .turns()
            .iter()
            .rev()
            .take_while(|turn| turn.seq > self.floor)
            .any(|turn| {
                turn.question() == self.text
                    && self.topic.as_ref().is_none_or(|topic| *topic == turn.topic)
            })
            .then_some(Ok(()))
    }
}

#[derive(Default)]
pub(super) struct Aside {
    pub open: bool,
    /// The current presentation: a modal sheet, else the docked column.
    pub sheet: bool,
    pub threads: Threads,
    /// The session snapshot version last absorbed.
    pub absorbed: Option<u64>,
    pub unread: bool,
    /// The next question starts a topic instead of continuing the last one.
    pub new_topic: bool,
    pub quote: Option<String>,
    pub pending: Option<Pending>,
    pub error: Option<String>,
    pub has_text: bool,
    pub focused: bool,
    /// Give the field key focus after the next paint.
    pub focus: bool,
    /// Bring this call into view with the next paint.
    pub reveal: Option<String>,
    pub state: RowState,
    pub canvas: Canvas,
    pub pressed: TapTarget<HitTarget>,
    pub bar_drag: Option<super::scrollbar::BarDrag>,
    pub motion: SheetMotion,
    /// The hit area: the column, or the sheet's whole backdrop.
    pub area: Area,
    /// Inside the retained paint: what streaming text and spinners repaint.
    pub ink: Area,
    pub bounds: Rect,
    pub surface: Rect,
    pub field: Option<Rect>,
}

impl Aside {
    /// The sheet holds the pane's input while it is open.
    pub fn modal(&self) -> bool {
        self.open && self.sheet && self.motion.open
    }

    /// The topic a question continues.
    pub fn topic(&self) -> Option<&str> {
        if self.new_topic {
            return None;
        }
        self.threads
            .turns()
            .last()
            .map(|turn| turn.topic.as_str())
            .filter(|topic| !topic.is_empty())
    }

    pub fn busy(&self) -> bool {
        self.pending.is_some() || self.threads.running().is_some()
    }

    pub fn badge(&self) -> SideBadge {
        SideBadge {
            open: self.open && (!self.sheet || self.motion.open),
            running: self.busy(),
            unread: self.unread,
        }
    }

    fn content_pos(&self, abs: DVec2) -> DVec2 {
        let shift = if self.sheet {
            self.motion.offset
        } else {
            DVec2::default()
        };
        abs - self.canvas.origin - shift
    }

    pub fn hit(&self, abs: DVec2) -> Option<HitTarget> {
        self.canvas.hit_at(self.content_pos(abs)).cloned()
    }

    pub fn rel(&self, abs: DVec2) -> DVec2 {
        self.content_pos(abs)
    }

    /// Moves the thread; false at an edge.
    pub fn scroll(&mut self, abs: DVec2, delta: DVec2) -> bool {
        let rel = self.content_pos(abs);
        let vertical = delta.x.abs() <= delta.y.abs();
        let amount = if vertical { delta.y } else { delta.x };
        let Some(key) = self
            .canvas
            .scroll_regions_at(rel, vertical)
            .find(|key| {
                let (offsets, extents) = if vertical {
                    (&self.state.scroll_y, &self.state.extent_y)
                } else {
                    (&self.state.scroll_x, &self.state.extent_x)
                };
                let max = extents.get(*key).copied().unwrap_or(0.0);
                let current = offsets.get(*key).copied().unwrap_or(0.0).clamp(0.0, max);
                (current + amount).clamp(0.0, max) != current
            })
            .map(str::to_owned)
        else {
            return false;
        };
        let (offsets, extents) = if vertical {
            (&mut self.state.scroll_y, &self.state.extent_y)
        } else {
            (&mut self.state.scroll_x, &self.state.extent_x)
        };
        let max = extents.get(&key).copied().unwrap_or(0.0);
        let current = offsets.get(&key).copied().unwrap_or(0.0).clamp(0.0, max);
        let next = (current + amount).clamp(0.0, max);
        offsets.insert(key.clone(), next);
        if key == SCROLL {
            self.detach();
        }
        true
    }

    /// The reader chose a place: it holds until the next question.
    pub fn detach(&mut self) {
        self.state.expanded.insert(DETACHED.into(), true);
    }

    /// Shows the newest question again, with what follows it.
    pub fn follow(&mut self) {
        self.state.expanded.remove(DETACHED);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Mode {
    Dock,
    Sheet,
}

/// What Markdown needs to resolve links and highlight code.
pub(super) struct Env<'a> {
    pub core: Option<&'a psess_gui_core::CoreHandle>,
    pub host_id: &'a str,
    pub cwd: Option<&'a str>,
}

pub(super) struct View<'a> {
    pub mode: Mode,
    pub threads: &'a Threads,
    pub pending: bool,
    pub error: Option<&'a str>,
    pub quote: Option<&'a str>,
    pub new_topic: bool,
    pub can_send: bool,
    pub focused: bool,
    pub reveal: Option<&'a str>,
    pub env: Env<'a>,
}

pub(super) struct Painted {
    pub surface: Rect,
    pub field: Rect,
    pub revealed: bool,
}

fn tap(d: &Draw) -> f64 {
    if d.look.compact { 40.0 } else { 32.0 }
}

fn hovered(d: &Draw, id: &str) -> bool {
    d.state.hover_hit.as_deref() == Some(id)
}

fn icon_button(cx: &mut Cx2d, d: &mut Draw, r: Rect, icon: &str, id: &str, enabled: bool) {
    let p = d.look.palette;
    let hot = enabled && hovered(d, id);
    if hot {
        d.kit.rect(cx, r, p.interaction_highlight, 8.0);
    }
    let color = if hot { p.foreground } else { p.muted };
    d.kit.icon(
        cx,
        icon,
        r,
        18.0,
        with_alpha(color, if enabled { 1.0 } else { 0.4 }),
    );
    if enabled {
        d.canvas.add_hit(r, HitTarget::Chrome(id.to_owned()));
    }
}

/// The right-aligned question with its excerpt; returns the height.
fn bubble(cx: &mut Cx2d, d: &mut Draw, text: &str, x: f64, y: f64, w: f64) -> f64 {
    let p = d.look.palette;
    let (question, quote) = split_quote(text);
    let size = d.look.ui(14.0);
    let max = (w * 0.9 - 24.0).max(48.0);
    let laid = d
        .kit
        .layout(cx, Font::Regular, size, 1.45, question, Some(max), 0.0);
    let body = laidout_size(&laid);
    let quote = quote.filter(|q| !q.is_empty()).map(|quote| {
        d.kit.layout_clamped(
            cx,
            Font::Regular,
            d.look.ui(13.0),
            1.4,
            &quote,
            (max - 10.0).max(24.0),
            3,
        )
    });
    let quote_size = quote.as_deref().map(laidout_size).unwrap_or_default();
    let inner = body.x.max(if quote.is_some() {
        quote_size.x + 10.0
    } else {
        0.0
    });
    let width = inner + 24.0;
    let height = body.y
        + 20.0
        + if quote.is_some() {
            quote_size.y + 8.0
        } else {
            0.0
        };
    let r = rect_xywh(x + w - width, y, width, height);
    d.kit.rect_full(
        cx,
        r,
        p.surface3,
        vec4(14.0, 4.0, 14.0, 14.0),
        TRANSPARENT,
        0.0,
    );
    d.kit.draw_laidout(
        cx,
        Font::Regular,
        p.foreground,
        dvec2(r.pos.x + 12.0, r.pos.y + 10.0),
        &laid,
    );
    if let Some(quote) = &quote {
        let top = r.pos.y + 10.0 + body.y + 8.0;
        d.kit.rect(
            cx,
            rect_xywh(r.pos.x + 12.0, top, 2.0, quote_size.y),
            p.border_accent,
            1.0,
        );
        d.kit.draw_laidout(
            cx,
            Font::Regular,
            p.muted,
            dvec2(r.pos.x + 22.0, top),
            quote,
        );
    }
    height
}

#[allow(clippy::too_many_arguments)]
fn status_line(
    cx: &mut Cx2d,
    d: &mut Draw,
    spinner: bool,
    label: &str,
    color: Vec4,
    x: f64,
    y: f64,
    w: f64,
) -> f64 {
    let size = d.look.ui(13.0);
    let mut left = x;
    if spinner {
        d.spinner(cx, rect_xywh(x, y + 3.0, 14.0, 14.0), color);
        left += 22.0;
    }
    let text = d.kit.label(
        cx,
        Font::Regular,
        size,
        1.4,
        color,
        dvec2(left, y + (20.0 - size * 1.4) * 0.5),
        label,
        Some((w - (left - x)).max(1.0)),
    );
    text.y.max(20.0)
}

/// The answer, its state and its actions; returns the height.
fn answer(cx: &mut Cx2d, d: &mut Draw, env: &Env, turn: &Turn, x: f64, y: f64, w: f64) -> f64 {
    let p = d.look.palette;
    let text = turn.answer();
    let status = turn.status();
    let mut h = 0.0;
    if !text.trim().is_empty() {
        let key = format!("aside:{}", turn.call());
        let syntax = d.look.syntax;
        let mut opts = MdOpts {
            font_size: d.look.ui(14.0),
            key: &key,
            find: None,
            core: env.core,
            host_id: env.host_id,
            workspace_root: env.cwd,
            syntax_theme: syntax.as_str(),
            counter: 0,
        };
        h += markdown::draw(
            cx,
            d,
            &mut opts,
            text,
            x,
            y,
            w,
            true,
            status == Status::Running,
        );
        h += 8.0;
    }
    match status {
        Status::Running => {
            let label = if h == 0.0 {
                t("sideQuestions.answering")
            } else {
                String::new()
            };
            h += status_line(cx, d, true, &label, p.muted, x, y + h, w);
        }
        Status::Canceled => {
            h += status_line(
                cx,
                d,
                false,
                &t("sideQuestions.canceled"),
                p.muted,
                x,
                y + h,
                w,
            );
        }
        Status::Failed => {
            let label = turn
                .error()
                .map(str::to_owned)
                .unwrap_or_else(|| t("sideQuestions.failed"));
            h += status_line(cx, d, false, &label, p.danger, x, y + h, w);
        }
        Status::Done if h == 0.0 => {
            h += status_line(
                cx,
                d,
                false,
                &t("sideQuestions.noAnswer"),
                p.muted,
                x,
                y + h,
                w,
            );
        }
        Status::Done => {
            let size = tap(d) - 4.0;
            let top = y + h - 2.0;
            let copy_id = format!("aside:copy:{}", turn.call());
            let copy = rect_xywh(x - 6.0, top, size, size);
            if hovered(d, &copy_id) {
                d.kit.rect(cx, copy, p.interaction_highlight, 8.0);
            }
            d.copy_icon(cx, &copy_id, copy, 15.0, p.muted);
            d.canvas.add_hit(copy, HitTarget::Chrome(copy_id));
            let forward_id = format!("aside:forward:{}", turn.call());
            let label = t("sideQuestions.forward");
            let font = d.look.ui(13.0);
            let label_w = d.kit.measure(cx, Font::Medium, font, 1.3, &label, None).x;
            let forward = rect_xywh(
                copy.pos.x + size + 2.0,
                top,
                (label_w + 36.0).min(w - size),
                size,
            );
            let hot = hovered(d, &forward_id);
            if hot {
                d.kit.rect(cx, forward, p.interaction_highlight, 8.0);
            }
            let color = if hot { p.foreground } else { p.muted };
            d.kit.icon(
                cx,
                "corner-up-left",
                rect_xywh(forward.pos.x + 6.0, top, 18.0, size),
                15.0,
                color,
            );
            d.kit.label_line(
                cx,
                Font::Medium,
                font,
                1.3,
                color,
                dvec2(forward.pos.x + 28.0, top + (size - font * 1.3) * 0.5),
                &label,
                (forward.size.x - 34.0).max(1.0),
            );
            d.canvas.add_hit(forward, HitTarget::Chrome(forward_id));
            h += size - 2.0;
        }
    }
    h
}

fn turn(cx: &mut Cx2d, d: &mut Draw, env: &Env, turn: &Turn, x: f64, y: f64, w: f64) -> f64 {
    let question = bubble(cx, d, turn.question(), x, y, w);
    question + 12.0 + answer(cx, d, env, turn, x, y + question + 12.0, w)
}

/// Greedy lines no wider than `w`, each centered on `center`; returns the height.
#[allow(clippy::too_many_arguments)]
fn centered(
    cx: &mut Cx2d,
    d: &mut Draw,
    font: Font,
    size: f64,
    color: Vec4,
    text: &str,
    center: f64,
    y: f64,
    w: f64,
) -> f64 {
    let mut lines = Vec::new();
    let mut line = String::new();
    for word in text.split_whitespace() {
        let fits = line.is_empty() || {
            let candidate = format!("{line} {word}");
            d.kit.measure(cx, font, size, 1.5, &candidate, None).x <= w
        };
        if !fits {
            lines.push(std::mem::take(&mut line));
        } else if !line.is_empty() {
            line.push(' ');
        }
        line.push_str(word);
    }
    lines.push(line);
    let mut height = 0.0;
    for line in &lines {
        // A single word wider than the room still wraps inside it.
        let laid = d.kit.layout(cx, font, size, 1.5, line, Some(w), 0.0);
        let laid_size = laidout_size(&laid);
        d.kit.draw_laidout(
            cx,
            font,
            color,
            dvec2(center - laid_size.x * 0.5, y + height),
            &laid,
        );
        height += laid_size.y;
    }
    height
}

fn empty(cx: &mut Cx2d, d: &mut Draw, view: Rect) {
    let p = d.look.palette;
    let w = (view.size.x - 48.0).clamp(1.0, 340.0);
    let center = view.pos.x + view.size.x * 0.5;
    let (title, body) = (t("sideQuestions.emptyTitle"), t("sideQuestions.emptyBody"));
    let (title_size, body_size) = (d.look.ui(15.0), d.look.ui(13.0));
    let text = |cx: &mut Cx2d, d: &mut Draw, y: f64| {
        let title_h = centered(
            cx,
            d,
            Font::Medium,
            title_size,
            p.foreground,
            &title,
            center,
            y,
            w,
        );
        title_h
            + 6.0
            + centered(
                cx,
                d,
                Font::Regular,
                body_size,
                p.muted,
                &body,
                center,
                y + title_h + 6.0,
                w,
            )
    };
    let total = 48.0 + d.measure(|d| text(cx, d, 0.0));
    let y = view.pos.y + ((view.size.y - total) * 0.42).max(16.0);
    d.kit.icon(
        cx,
        "message-circle-question",
        rect_xywh(center - 18.0, y, 36.0, 36.0),
        28.0,
        p.extra_muted,
    );
    text(cx, d, y + 48.0);
}

fn divider(cx: &mut Cx2d, d: &mut Draw, label: Option<&str>, x: f64, y: f64, w: f64) {
    let p = d.look.palette;
    let Some(label) = label else {
        d.kit.rect(cx, rect_xywh(x, y, w, 1.0), p.border, 0.0);
        return;
    };
    let size = d.look.ui(12.0);
    let text = d.kit.measure(cx, Font::Medium, size, 1.3, label, None);
    let gap = 10.0;
    let side = ((w - text.x) * 0.5 - gap).max(0.0);
    d.kit.rect(cx, rect_xywh(x, y, side, 1.0), p.border, 0.0);
    d.kit
        .rect(cx, rect_xywh(x + w - side, y, side, 1.0), p.border, 0.0);
    d.kit.label(
        cx,
        Font::Medium,
        size,
        1.3,
        p.muted,
        dvec2(x + (w - text.x) * 0.5, y - text.y * 0.5),
        label,
        None,
    );
}

/// Paints the whole surface into `bounds` (the column, or the pane a sheet rises in).
pub(super) fn paint(cx: &mut Cx2d, d: &mut Draw, bounds: Rect, view: &mut View) -> Painted {
    let p = d.look.palette;
    let sheet = view.mode == Mode::Sheet;
    let surface = if sheet { sheet_rect(bounds) } else { bounds };
    if sheet {
        d.canvas
            .add_hit(bounds, HitTarget::Chrome("aside:scrim".into()));
        d.kit.rect_full(
            cx,
            surface,
            p.surface2,
            vec4(16.0, 16.0, 0.0, 0.0),
            TRANSPARENT,
            0.0,
        );
        d.kit.rect(
            cx,
            rect_xywh(surface.center().x - 16.0, surface.pos.y + 10.0, 32.0, 4.0),
            p.border_accent,
            2.0,
        );
    } else {
        d.kit.rect(cx, surface, p.sidebar, 0.0);
        d.kit.rect(
            cx,
            rect_xywh(surface.pos.x, surface.pos.y, 1.0, surface.size.y),
            p.border,
            0.0,
        );
    }
    d.canvas
        .add_hit(surface, HitTarget::Chrome("aside:surface".into()));

    // ── header ──────────────────────────────────────────────────────
    let size = tap(d);
    let header_top = surface.pos.y + if sheet { 20.0 } else { 0.0 };
    let header_h = if sheet {
        48.0
    } else {
        48.0_f64.max(size + 8.0)
    };
    let mid = header_top + header_h * 0.5;
    d.kit.icon(
        cx,
        "message-circle-question",
        rect_xywh(surface.pos.x + 16.0, mid - 10.0, 20.0, 20.0),
        18.0,
        p.foreground,
    );
    let close = rect_xywh(
        surface.pos.x + surface.size.x - 8.0 - size,
        mid - size * 0.5,
        size,
        size,
    );
    let has_turns = !view.threads.turns().is_empty();
    let label = t("sideQuestions.newTopic");
    let label_size = d.look.ui(13.0);
    let title_size = d.look.ui(15.0);
    let title = t("sideQuestions.title");
    let label_w = d
        .kit
        .measure(cx, Font::Medium, label_size, 1.3, &label, None)
        .x;
    let title_w = d
        .kit
        .measure(cx, Font::Semibold, title_size, 1.3, &title, None)
        .x;
    let show_label = close.pos.x - surface.pos.x > 64.0 + title_w + size + label_w;
    let fresh = rect_xywh(close.pos.x - size - 2.0, close.pos.y, size, size);
    d.kit.label_line(
        cx,
        Font::Semibold,
        title_size,
        1.3,
        p.foreground,
        dvec2(surface.pos.x + 44.0, mid - title_size * 0.65),
        &title,
        (fresh.pos.x - surface.pos.x - 52.0).max(1.0),
    );
    if has_turns {
        let extra = if show_label { label_w + 6.0 } else { 0.0 };
        let button = rect_xywh(fresh.pos.x - extra, fresh.pos.y, size + extra, size);
        let hot = hovered(d, "aside:new");
        if hot || view.new_topic {
            d.kit.rect(cx, button, p.interaction_highlight, 8.0);
        }
        let color = if view.new_topic {
            p.accent
        } else if hot {
            p.foreground
        } else {
            p.muted
        };
        d.kit.icon(
            cx,
            if view.new_topic {
                "x"
            } else {
                "message-square-plus"
            },
            rect_xywh(button.pos.x, button.pos.y, size, size),
            18.0,
            color,
        );
        if show_label {
            d.kit.label(
                cx,
                Font::Medium,
                label_size,
                1.3,
                color,
                dvec2(button.pos.x + size - 2.0, mid - label_size * 0.65),
                &label,
                None,
            );
        }
        d.canvas
            .add_hit(button, HitTarget::Chrome("aside:new".into()));
    }
    icon_button(cx, d, close, "x", "aside:close", true);
    let rule = header_top + header_h;
    d.kit.rect(
        cx,
        rect_xywh(surface.pos.x, rule, surface.size.x, 1.0),
        p.border,
        0.0,
    );

    // ── footer geometry (measured first: the thread ends above it) ──
    let inset = 12.0;
    let inner_w = surface.size.x - 2.0 * inset;
    let box_h = 44.0;
    let error_size = d.look.ui(13.0);
    let error_laid = view.error.map(|error| {
        d.kit.layout_clamped(
            cx,
            Font::Regular,
            error_size,
            1.4,
            error,
            (inner_w - size - 8.0).max(1.0),
            3,
        )
    });
    let error_h = error_laid
        .as_deref()
        .map_or(0.0, |laid| laidout_size(laid).y.max(size) + 8.0);
    let quote_laid = view.quote.map(|quote| {
        d.kit.layout_clamped(
            cx,
            Font::Regular,
            d.look.ui(13.0),
            1.4,
            quote,
            (inner_w - 34.0 - size).max(24.0),
            2,
        )
    });
    let quote_h = quote_laid.as_deref().map_or(0.0, |laid| {
        laidout_size(laid).y.max(size - 16.0) + 16.0 + 8.0
    });
    let footer_h = 10.0 + error_h + quote_h + box_h + inset;
    let footer_top = surface.pos.y + surface.size.y - footer_h;

    // ── thread ──────────────────────────────────────────────────────
    let body = rect_xywh(
        surface.pos.x,
        rule + 1.0,
        surface.size.x,
        (footer_top - rule - 1.0).max(1.0),
    );
    let x = body.pos.x + 16.0;
    let w = (body.size.x - 32.0).max(1.0);
    let turns = view.threads.turns();
    let mut revealed = false;
    if turns.is_empty() && !view.pending {
        d.state.extent_y.insert(SCROLL.into(), 0.0);
        d.state.scroll_y.insert(SCROLL.into(), 0.0);
        cx.begin_turtle(Walk::abs_rect(body), Layout::default());
        empty(cx, d, body);
        cx.end_turtle();
    } else {
        const GAP: f64 = 22.0;
        const TOPIC_GAP: f64 = 22.0;
        let key = MeasureKey {
            width: w,
            theme: crate::theme::epoch(),
            compact: d.look.compact,
            revision: d.state.revision,
        };
        let mut rows = Vec::with_capacity(turns.len());
        let mut total = 16.0;
        for (index, item) in turns.iter().enumerate() {
            let new_topic = index > 0 && turns[index - 1].topic != item.topic;
            if new_topic {
                total += TOPIC_GAP;
            }
            let height = match item.measurement.get() {
                Some(known) if known.key == key => known.height,
                _ => {
                    let height = d.measure(|d| turn(cx, d, &view.env, item, x, 0.0, w));
                    item.measurement.set(Some(Measurement { key, height }));
                    height
                }
            };
            rows.push((total, height, new_topic));
            total += height + GAP;
        }
        let marker_top = total;
        if view.pending || (view.new_topic && has_turns) {
            total += 20.0 + GAP;
        }
        let content = total - GAP + 16.0;
        let max_y = (content - body.size.y).max(0.0);
        d.state.extent_y.insert(SCROLL.into(), max_y);
        let detached = d.state.expanded.get(DETACHED).copied() == Some(true);
        let mut sy = if detached {
            d.state
                .scroll_y
                .get(SCROLL)
                .copied()
                .unwrap_or(0.0)
                .clamp(0.0, max_y)
        } else {
            // An answer longer than the view is read from its question down:
            // the newest question stays at the top instead of scrolling away.
            let newest = if view.pending || view.new_topic {
                f64::INFINITY
            } else {
                rows.last().map_or(0.0, |row| row.0)
            };
            max_y.min((newest - 16.0).max(0.0))
        };
        if let Some(call) = view.reveal
            && let Some(at) = turns.iter().position(|turn| turn.call() == call)
        {
            sy = (rows[at].0 - 16.0).clamp(0.0, max_y);
            d.state.expanded.insert(DETACHED.into(), true);
            revealed = true;
        }
        d.state.scroll_y.insert(SCROLL.into(), sy);
        if max_y > 0.0 {
            d.canvas.add_hit(body, HitTarget::ScrollY(SCROLL.into()));
        }
        cx.begin_turtle(
            Walk {
                abs_pos: Some(body.pos),
                margin: Margin::default(),
                width: Size::Fixed(body.size.x),
                height: Size::Fixed(body.size.y),
            },
            Layout::default(),
        );
        d.canvas.push_clip(body);
        let origin = body.pos.y - sy;
        let visible = |top: f64, height: f64| {
            origin + top + height >= body.pos.y - 32.0
                && origin + top <= body.pos.y + body.size.y + 32.0
        };
        for (item, (top, height, new_topic)) in turns.iter().zip(&rows) {
            if *new_topic && visible(top - TOPIC_GAP, TOPIC_GAP) {
                divider(cx, d, None, x, origin + top - TOPIC_GAP * 0.5 - 6.0, w);
            }
            if visible(*top, *height) {
                turn(cx, d, &view.env, item, x, origin + top, w);
            }
        }
        if view.pending {
            status_line(
                cx,
                d,
                true,
                &t("sideQuestions.sending"),
                p.muted,
                x,
                origin + marker_top,
                w,
            );
        } else if view.new_topic && has_turns {
            divider(
                cx,
                d,
                Some(&t("sideQuestions.newTopic")),
                x,
                origin + marker_top + 10.0,
                w,
            );
        }
        d.canvas.pop_clip();
        cx.end_turtle();
        super::scrollbar::draw(
            cx,
            d,
            body,
            None,
            None,
            Some(super::scrollbar::Axis {
                key: SCROLL,
                offset: sy,
                max: max_y,
            }),
        );
    }

    // ── footer ──────────────────────────────────────────────────────
    let left = surface.pos.x + inset;
    let mut y = footer_top + 10.0;
    if let Some(laid) = &error_laid {
        let height = error_h - 8.0;
        d.kit.draw_laidout(
            cx,
            Font::Regular,
            p.danger,
            dvec2(left + 4.0, y + (height - laidout_size(laid).y) * 0.5),
            laid,
        );
        icon_button(
            cx,
            d,
            rect_xywh(left + inner_w - size, y + (height - size) * 0.5, size, size),
            "x",
            "aside:error-clear",
            true,
        );
        y += error_h;
    }
    if let Some(laid) = &quote_laid {
        let height = quote_h - 8.0;
        let chip = rect_xywh(left, y, inner_w, height);
        d.kit.bordered(cx, chip, p.surface1, 10.0, p.border, 1.0);
        d.kit.icon(
            cx,
            "text-quote",
            rect_xywh(chip.pos.x + 8.0, chip.pos.y, 18.0, height),
            15.0,
            p.muted,
        );
        d.kit.draw_laidout(
            cx,
            Font::Regular,
            p.muted,
            dvec2(
                chip.pos.x + 32.0,
                chip.pos.y + (height - laidout_size(laid).y) * 0.5,
            ),
            laid,
        );
        icon_button(
            cx,
            d,
            rect_xywh(
                chip.pos.x + chip.size.x - size - 2.0,
                chip.pos.y + (height - size) * 0.5,
                size,
                size,
            ),
            "x",
            "aside:quote-clear",
            true,
        );
        y += quote_h;
    }
    let input = rect_xywh(left, y, inner_w, box_h);
    d.kit.bordered(
        cx,
        input,
        p.surface0,
        12.0,
        if view.focused { p.muted } else { p.border },
        1.0,
    );
    let action = rect_xywh(
        input.pos.x + input.size.x - 38.0,
        input.pos.y + 6.0,
        32.0,
        32.0,
    );
    let target = rect_xywh(input.pos.x + inner_w - box_h, y, box_h, box_h);
    if let Some(running) = view.threads.running() {
        let stop = format!("aside:stop:{}", running.call());
        let hot = hovered(d, &stop);
        d.kit
            .rect(cx, action, if hot { p.surface4 } else { p.surface3 }, 16.0);
        d.kit.rect(
            cx,
            rect_xywh(action.center().x - 5.0, action.center().y - 5.0, 10.0, 10.0),
            p.foreground,
            2.0,
        );
        d.canvas.add_hit(target, HitTarget::Chrome(stop));
    } else if view.pending {
        d.spinner(
            cx,
            rect_xywh(action.center().x - 8.0, action.center().y - 8.0, 16.0, 16.0),
            p.muted,
        );
    } else {
        let enabled = view.can_send;
        d.kit.rect(
            cx,
            action,
            if enabled { p.accent } else { p.surface3 },
            16.0,
        );
        d.kit.icon(
            cx,
            "arrow-up",
            action,
            18.0,
            if enabled { p.on_tertiary } else { p.muted },
        );
        if enabled {
            d.canvas
                .add_hit(target, HitTarget::Chrome("aside:send".into()));
        }
    }
    Painted {
        surface,
        field: rect_xywh(
            input.pos.x + 14.0,
            input.pos.y,
            (action.pos.x - input.pos.x - 20.0).max(1.0),
            box_h,
        ),
        revealed,
    }
}

/// The conversation's stand-in for `count` side turns asked back to back: one
/// line, showing the latest (`item`), that opens the thread.
pub(super) fn marker(
    cx: &mut Cx2d,
    d: &mut Draw,
    item: &Value,
    count: usize,
    x: f64,
    y: f64,
    w: f64,
) -> f64 {
    let p = d.look.palette;
    let height = if d.look.compact { 40.0 } else { 28.0 };
    let target = HitTarget::OpenSheet(format!(
        "aside:{}",
        item["callId"].as_str().unwrap_or_default()
    ));
    let size = d.look.ui(13.0);
    let label = if count > 1 {
        format!("{} · {count}", t("sideQuestions.title"))
    } else {
        t("sideQuestions.marker")
    };
    let label_w = d.kit.measure(cx, Font::Medium, size, 1.3, &label, None).x;
    let (status, color) = match item["status"].as_str() {
        Some("running" | "completed") => (None, p.muted),
        Some("canceled") => (Some(t("sideQuestions.canceled")), p.muted),
        _ => (Some(t("sideQuestions.failedShort")), p.danger),
    };
    let status_w = status.as_deref().map_or(0.0, |status| {
        d.kit.measure(cx, Font::Regular, size, 1.3, status, None).x + 8.0
    });
    let (question, _) = split_quote(item["detail"]["label"].as_str().unwrap_or_default());
    let lead = 22.0 + label_w + 8.0;
    let tail = status_w + 20.0;
    let room = w - lead - tail;
    let laid = (room > 24.0).then(|| {
        d.kit
            .layout_clamped(cx, Font::Regular, size, 1.3, question, room, 1)
    });
    let question_w = laid.as_deref().map_or(0.0, |laid| laidout_size(laid).x);
    // Only the words are the target: the rest of the row stays selectable space.
    let r = rect_xywh(
        x - 6.0,
        y,
        (lead + question_w + tail + 12.0).min(w + 12.0),
        height,
    );
    if d.state.hover_hit.as_deref() == Some(super::chat_row::hover_key(&target).as_str()) {
        d.kit.rect(cx, r, p.interaction_highlight, 6.0);
    }
    let line = y + (height - size * 1.3) * 0.5;
    d.kit.icon(
        cx,
        "message-circle-question",
        rect_xywh(x, y, 16.0, height),
        15.0,
        p.muted,
    );
    d.kit.label(
        cx,
        Font::Medium,
        size,
        1.3,
        p.muted,
        dvec2(x + 22.0, line),
        &label,
        None,
    );
    let mut at = x + lead;
    if let Some(laid) = &laid {
        d.kit
            .draw_laidout(cx, Font::Regular, p.foreground, dvec2(at, line), laid);
        at += question_w;
    }
    if let Some(status) = &status {
        d.kit.label(
            cx,
            Font::Regular,
            size,
            1.3,
            color,
            dvec2(at + 8.0, line),
            status,
            None,
        );
        at += status_w;
    }
    if item["status"] == "running" {
        d.spinner(
            cx,
            rect_xywh(at + 6.0, y + (height - 12.0) * 0.5, 12.0, 12.0),
            p.muted,
        );
    } else {
        d.kit.icon(
            cx,
            "chevron-right",
            rect_xywh(at + 4.0, y, 14.0, height),
            14.0,
            p.extra_muted,
        );
    }
    d.canvas.add_hit(r, target);
    height
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn row(seq: i64, topic: &str, index: usize, status: &str, answer: &str) -> Rc<Value> {
        Rc::new(json!({"seqStart":seq,"seqEnd":seq,"item":{
            "type":"tool_call","callId":format!("omp-btw:{topic}:{index}"),"name":"BTW","status":status,
            "metadata":{"source":"omp_btw","recordId":topic,"outOfBand":true},
            "detail":{"type":"plain_text","label":format!("q{seq}"),"text":answer}
        }}))
    }

    fn other(seq: i64) -> Rc<Value> {
        Rc::new(
            json!({"seqStart":seq,"seqEnd":seq,"item":{"type":"assistant_message","text":"main"}}),
        )
    }

    #[test]
    fn history_is_not_news_but_later_turns_and_answers_are() {
        let mut threads = Threads::default();
        // The first page can arrive before the conversation is known to be complete.
        let page = vec![other(10), row(11, "a", 0, "completed", "old")];
        assert_eq!(
            threads.absorb(&page, false),
            Absorbed {
                changed: true,
                ..Default::default()
            }
        );
        let older = vec![
            row(3, "z", 0, "completed", "older"),
            other(10),
            page[1].clone(),
        ];
        let seen = threads.absorb(&older, true);
        assert!(seen.changed && !seen.started && !seen.finished);
        assert_eq!(
            threads
                .turns()
                .iter()
                .map(|turn| turn.seq)
                .collect::<Vec<_>>(),
            [3, 11]
        );

        let mut live = older.clone();
        live.push(row(12, "a", 1, "running", ""));
        let started = threads.absorb(&live, true);
        assert!(started.started && !started.finished);
        assert_eq!(threads.running().unwrap().call(), "omp-btw:a:1");

        live[3] = row(12, "a", 1, "running", "partial");
        live.push(other(13));
        let streamed = threads.absorb(&live, true);
        assert!(streamed.changed && !streamed.started && !streamed.finished);
        live[3] = row(12, "a", 1, "completed", "partial answer");
        assert!(threads.absorb(&live, true).finished);
        assert!(threads.running().is_none());
        assert_eq!(threads.turns()[2].answer(), "partial answer");
        assert_eq!(threads.absorb(&live, true), Absorbed::default());
    }

    #[test]
    fn a_trimmed_window_keeps_the_thread_and_still_follows_the_live_turn() {
        let mut threads = Threads::default();
        let mut rows = vec![row(1, "a", 0, "completed", "first")];
        rows.extend((2..40).map(other));
        rows.push(row(40, "b", 0, "running", ""));
        threads.absorb(&rows, true);
        // The session cut its retained history to the newest rows.
        let mut tail = rows[30..].to_vec();
        *tail.last_mut().unwrap() = row(40, "b", 0, "canceled", "half");
        tail.push(other(41));
        let cut = threads.absorb(&tail, true);
        assert!(cut.finished);
        assert_eq!(
            threads
                .turns()
                .iter()
                .map(|turn| (turn.topic.as_str(), turn.status()))
                .collect::<Vec<_>>(),
            [("a", Status::Done), ("b", Status::Canceled)]
        );
    }

    #[test]
    fn quotes_round_trip_and_foreign_text_stays_whole() {
        let sent = compose(" why? ", Some("line one\n\nline three"));
        assert_eq!(sent, "why?\n\n> line one\n> \n> line three");
        assert_eq!(
            split_quote(&sent),
            ("why?", Some("line one\n\nline three".into()))
        );
        assert_eq!(compose("why?", Some("  ")), "why?");
        let foreign = "first\n\n> quoted\nnot quoted";
        assert_eq!(split_quote(foreign), (foreign, None));
        assert_eq!(command(None, "why?"), "/btw why?");
        assert_eq!(command(Some("t1"), "more"), "/btw-reply @t1 more");
        assert_eq!(
            forward_text(&sent, "It locks.\n\nTwice."),
            "> **Q.** why?\n>\n> It locks.\n>\n> Twice.\n\n"
        );
        let long = "가".repeat(EXCERPT_CHARS + 5);
        let cut = excerpt(&long);
        assert_eq!(cut.chars().count(), EXCERPT_CHARS + 1);
        assert!(cut.ends_with('…'));
    }

    #[test]
    fn only_side_question_receipts_are_hidden_and_failures_reach_the_thread() {
        let note = |message: &str, level: &str| json!({"type":"notification","level":level,"message":message,"metadata":{"outOfBand":true}});
        assert!(is_receipt(&note("/btw why now?", "info")));
        assert!(is_receipt(&note("/BTW-reply @a more", "info")));
        assert!(is_receipt(&note("/btw-stop", "info")));
        assert!(!is_receipt(&note("/btw-history", "info")));
        assert!(!is_receipt(&note("/btwx", "info")));
        assert!(!is_receipt(&note("/btw why", "error")));
        assert!(!is_receipt(
            &json!({"type":"notification","level":"info","message":"/btw typed as text"})
        ));
        let pending = Pending {
            message_id: uuid::Uuid::from_u128(1),
            floor: 4,
            topic: Some("mine".into()),
            text: "q6".into(),
        };
        let failure = |seq, id: uuid::Uuid| {
            let mut error = note("Out-of-band command failed: already running", "error");
            error["metadata"]["clientMessageId"] = json!(id.to_string());
            Rc::new(json!({"seqStart":seq,"item":error}))
        };
        let mut rows = vec![
            failure(4, pending.message_id),
            failure(5, uuid::Uuid::from_u128(2)),
            row(6, "other", 0, "running", ""),
        ];
        let mut threads = Threads::default();
        threads.absorb(&rows, true);
        assert_eq!(pending.outcome(&rows, &threads), None);
        rows.push(failure(7, pending.message_id));
        assert_eq!(
            pending.outcome(&rows, &threads),
            Some(Err("already running".into()))
        );
        rows.truncate(2);
        rows.push(row(6, "mine", 1, "completed", "instant"));
        threads.absorb(&rows, true);
        assert_eq!(pending.outcome(&rows, &threads), Some(Ok(())));
    }

    #[test]
    fn replaced_pages_refresh_older_answers_and_loaded_markers_stay_reachable() {
        let mut threads = Threads::default();
        let mut rows: Vec<_> = (1..=MAX_TURNS + 1)
            .map(|i| row(i as i64, "a", i, "completed", "first"))
            .collect();
        threads.absorb(&rows, true);
        rows[0] = row(1, "a", 1, "completed", "newer");
        let change = threads.absorb(&rows, true);
        assert!(change.changed && !change.started && !change.finished);
        assert_eq!(threads.find("omp-btw:a:1").unwrap().answer(), "newer");
        threads.absorb(&rows[1..], true);
        assert!(threads.find("omp-btw:a:1").is_none());
    }

    #[test]
    fn the_next_question_continues_the_last_topic_until_a_new_one_is_asked_for() {
        let mut aside = Aside::default();
        assert_eq!(aside.topic(), None);
        aside.threads.absorb(
            &[
                row(1, "a", 0, "completed", "x"),
                row(2, "b", 0, "running", ""),
            ],
            true,
        );
        assert_eq!(aside.topic(), Some("b"));
        assert!(aside.busy());
        aside.new_topic = true;
        assert_eq!(aside.topic(), None);
    }
}
