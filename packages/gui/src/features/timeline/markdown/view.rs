//! Native Markdown painter (chat_markdown.dart PsessMarkdown + _BlockShaper +
//! MarkdownCodeBlock, components/markdown/styles.ts): paragraphs at 1.4 line
//! height, bold headings scaled 1.6/1.4/1.25/1.1/1/0.9 at 1.3, muted list
//! markers with 20px nesting, surface1 quotes with a 3px surface2 rule,
//! GitHub alerts, accentBright links (underlined while hovered), surface2
//! inline-code chips, fenced code with syntax colors and a copy glyph,
//! bordered tables with a surface2 header, rules and images. Every text run is
//! selectable and copied with its exact source spelling.

mod layouts;
mod projection;
mod series;

use series::{MIN_ROWS, Nested, Series};

use super::super::canvas::*;
use super::super::highlight;
use super::super::images;
use super::super::links::FileLinkSourceType;
use super::super::paint::{Draw, Look};
use super::directives::Diff;
use super::model::{AlertKind, Block, Definition, Inline, ListItem, Section, Style, TableCell};
use super::worker::{
    INTERACTIVE_SOURCE_BYTES, InlinePreparation, ParagraphKey, ParsedChunk, ParsedSnapshot,
    SemanticParagraph, SemanticSpan,
};
use crate::common::rich_copy::{Element, ImageLength, ImageSize};
use crate::features::files::images::metrics::Metrics;
use makepad_widgets::makepad_draw::text::AsyncLayout;
use makepad_widgets::makepad_draw::text::layouter::{LaidoutText, Span as FontSpan};
use makepad_widgets::makepad_draw::text::selection::Cursor;
use makepad_widgets::makepad_draw::text::substr::Substr;
use makepad_widgets::*;
use psess_gui_core::CoreHandle;
use pulldown_cmark::Alignment;
use regex::Regex;
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Find highlight: the `occurrence`-th match across the message's text blocks.
pub struct FindMark {
    pub pattern: Regex,
    pub occurrence: usize,
    pub seen: usize,
}

pub struct MdOpts<'a> {
    /// Paragraph font size (content size, or ui 14 for compact surfaces).
    pub font_size: f64,
    /// Prefix for copy/scroll/image keys (unique per rendered message).
    pub key: &'a str,
    pub find: Option<&'a mut FindMark>,
    pub core: Option<&'a CoreHandle>,
    pub host_id: &'a str,
    pub workspace_root: Option<&'a str>,
    pub syntax_theme: &'a str,
    /// Sequential block counter: stable keys for code/table scroll and copy state.
    pub counter: usize,
}

impl MdOpts<'_> {
    fn next_key(&mut self, kind: &str) -> String {
        self.counter += 1;
        format!("{}:{kind}:{}", self.key, self.counter)
    }
}

pub fn block_gap(compact: bool) -> f64 {
    if compact { 12.0 } else { 16.0 }
}

struct PreparedRich {
    rich: Arc<SemanticParagraph>,
    inset: f64,
    laidout: Rc<LaidoutText>,
    found: Option<(usize, usize)>,
}

#[derive(Clone, Copy, PartialEq)]
struct ParagraphStyle {
    look: Look,
    theme_epoch: u64,
    size: f64,
    color: Vec4,
    bold: bool,
    width: f64,
    height: f64,
    align: Alignment,
}

struct PendingParagraph {
    rich: Arc<SemanticParagraph>,
    spans: Vec<FontSpan>,
    ready_spans: Option<Arc<Vec<FontSpan>>>,
    cursor: usize,
    byte: usize,
    remaining: usize,
    colors: Option<highlight::Colored>,
    color_cursor: usize,
    layout: Option<AsyncLayout>,
}

// Worker documents already own the full style and find identity. Only
// synchronous callers vary those inputs inside a single paragraph cache.
struct LegacyInputs {
    len: usize,
    style: ParagraphStyle,
    pattern: Option<String>,
}

enum ParagraphLayout {
    Preparing(Box<PendingParagraph>),
    Ready(Rc<PreparedRich>),
}

struct CachedParagraph {
    owner: Weak<Vec<Block>>,
    legacy: Option<Box<LegacyInputs>>,
    layout: ParagraphLayout,
}

impl CachedParagraph {
    fn prepared(&self) -> Option<&Rc<PreparedRich>> {
        match &self.layout {
            ParagraphLayout::Ready(prepared) => Some(prepared),
            ParagraphLayout::Preparing(_) => None,
        }
    }
}

/// Soft allowance of one document preparation pass, checked between paragraphs.
const PREPARATION_PASS: Duration = Duration::from_millis(4);

/// The short-history fast path is shared across the draw, not multiplied by
/// the number of cold/recycled rows encountered by the virtual list.
#[derive(Default)]
struct HistoryInlineBudget {
    redraw: u64,
    deadline: Option<Instant>,
    parse_remaining: usize,
    layout_remaining: usize,
}

impl HistoryInlineBudget {
    fn for_draw(cx: &mut Cx) -> &mut Self {
        let redraw = cx.redraw_id();
        let budget = cx.global::<Self>();
        budget.begin(redraw, Instant::now());
        budget
    }

    fn begin(&mut self, redraw: u64, now: Instant) {
        if self.redraw != redraw || self.deadline.is_none() {
            *self = Self {
                redraw,
                deadline: Some(now + PREPARATION_PASS),
                parse_remaining: INTERACTIVE_SOURCE_BYTES,
                layout_remaining: INTERACTIVE_SOURCE_BYTES,
            };
        }
    }

    fn before_deadline(&self, now: Instant) -> bool {
        self.deadline.is_some_and(|deadline| now < deadline)
    }

    fn admit_parse(&mut self, bytes: usize, now: Instant) -> bool {
        if bytes > self.parse_remaining || !self.before_deadline(now) {
            return false;
        }
        self.parse_remaining -= bytes;
        true
    }

    fn can_layout(&self, bytes: usize, now: Instant) -> bool {
        bytes <= self.layout_remaining && self.before_deadline(now)
    }

    fn take_layout(&mut self, bytes: usize) {
        self.layout_remaining -= bytes;
    }
}

pub fn admit_history_inline(cx: &mut Cx, bytes: usize) -> bool {
    HistoryInlineBudget::for_draw(cx).admit_parse(bytes, Instant::now())
}

/// Worker snapshots can need several geometries for the same run. Synchronous
/// callers validate the full style on lookup and replace it on reflow.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum LayoutCacheKey {
    Document(usize, u64, u64, bool, u8),
    Legacy(usize),
}

type ParagraphEntries = Rc<RefCell<HashMap<LayoutCacheKey, CachedParagraph>>>;

#[derive(Default)]
pub struct ParagraphCache {
    owner: Option<Rc<Vec<Block>>>,
    snapshot: Option<Rc<ParsedChunk>>,
    entries: ParagraphEntries,
    dynamic_height: bool,
    images: images::InlineImages,
    has_images: bool,
    diagram: bool,
    nested: Option<Box<Nested>>,
    tables: Option<Box<TablePreparation>>,
    pending: bool,
    advance_available: bool,
    advance_deadline: Option<Instant>,
    frozen: bool,
    inline_policy: InlinePreparation,
    inline_remaining: usize,
    inline_deadline: Option<Instant>,
}

impl ParagraphCache {
    fn can_layout_inline(&self, cx: &mut Cx, bytes: usize) -> bool {
        bytes <= self.inline_remaining
            && self
                .inline_deadline
                .is_some_and(|deadline| Instant::now() < deadline)
            && (self.inline_policy != InlinePreparation::History
                || HistoryInlineBudget::for_draw(cx).can_layout(bytes, Instant::now()))
    }

    fn take_inline_layout(&mut self, cx: &mut Cx, bytes: usize) {
        self.inline_remaining -= bytes;
        if self.inline_policy == InlinePreparation::History {
            cx.get_global::<HistoryInlineBudget>().take_layout(bytes);
        }
    }

    /// Admits one paragraph's background advance (span mapping, layout
    /// admission, hydration). A pass admits its first paragraph even when
    /// late, then every further one until its deadline: publication time
    /// follows the work, not two frames for each paragraph of the document.
    fn take_advance(&mut self, now: Instant) -> bool {
        let admitted = self.advance_available;
        if admitted {
            self.advance_available = self.advance_deadline.is_some_and(|deadline| now < deadline);
        }
        admitted
    }

    pub(super) fn set_owner(&mut self, owner: Option<Rc<Vec<Block>>>) -> Option<Rc<Vec<Block>>> {
        self.images.prune();
        self.entries
            .borrow_mut()
            .retain(|_, entry| entry.owner.strong_count() > 0);
        std::mem::replace(&mut self.owner, owner)
    }
}

/// First unresolved top-level block. Only source counters are stable across
/// passes; a decoded image above the cursor can change the final height.
struct PreparationCursor {
    chunk: usize,
    block: usize,
    counter: usize,
    seen: usize,
}

/// Only a complete dry traversal of static blocks can seed a later measurement.
/// A successor may reuse that same prefix of a final-position projection.
#[derive(Clone, Copy)]
struct PrefixMeasurement {
    chunks: usize,
    height: f64,
    gap: f64,
    counter: usize,
    seen: usize,
}

#[derive(Clone)]
struct PrefixLayout {
    chunks: Rc<Vec<Rc<ParsedChunk>>>,
    entries: ParagraphEntries,
    measured: Option<PrefixMeasurement>,
}

impl PrefixLayout {
    fn for_snapshot(snapshot: &ParsedSnapshot, previous: Option<&DocumentLayout>) -> Option<Self> {
        let tip = snapshot.prefix.as_ref()?;
        if let Some(old) = previous
            && let Some(layout) = &old.prefix
            && let Some(old_tip) = &old.snapshot.prefix
        {
            if Rc::ptr_eq(tip, old_tip) {
                return Some(layout.clone());
            }
            if tip
                .previous
                .as_ref()
                .is_some_and(|p| Rc::ptr_eq(p, old_tip))
            {
                let mut chunks = Vec::with_capacity(layout.chunks.len() + 1);
                chunks.extend_from_slice(&layout.chunks);
                chunks.push(tip.chunk.clone());
                return Some(Self {
                    chunks: Rc::new(chunks),
                    entries: layout.entries.clone(),
                    measured: layout.measured,
                });
            }
        }
        let mut chunks = snapshot.chunks();
        chunks.pop();
        Some(Self {
            chunks: Rc::new(chunks),
            entries: ParagraphEntries::default(),
            measured: None,
        })
    }
}

struct DocumentLayout {
    snapshot: Rc<ParsedSnapshot>,
    prefix: Option<PrefixLayout>,
    look: Look,
    theme_epoch: u64,
    width: f64,
    font_size: f64,
    occurrence: Option<usize>,
    resume: Option<PreparationCursor>,
    cache: ParagraphCache,
    projection: Option<Box<projection::Projection>>,
}

#[derive(Default)]
pub struct MarkdownPresentation {
    epoch: u64,
    published: Option<DocumentLayout>,
    preparing: Option<DocumentLayout>,
    reprepare_published: bool,
}

impl MarkdownPresentation {
    /// Expansion can expose source text absent from the frozen paragraph cache.
    /// Retain the published snapshot and prepare only its newly visible content.
    pub fn invalidate_interaction(&mut self) {
        self.reprepare_published = true;
        for doc in self.published.iter_mut().chain(&mut self.preparing) {
            doc.resume = None;
            doc.cache.tables = None;
            doc.projection = None;
            if let Some(prefix) = &mut doc.prefix {
                prefix.measured = None;
            }
        }
    }

    /// Drops an unfinished preparation for another source, width, font or theme,
    /// and reports whether `candidate` needs a new one. Finishing an obsolete
    /// preparation would publish it over a current document: a row last laid out
    /// in a narrow window kept its narrow wrap after the window was widened.
    fn retarget(
        &mut self,
        candidate: &Rc<ParsedSnapshot>,
        look: Look,
        width: f64,
        opts: &MdOpts,
        theme_epoch: u64,
    ) -> bool {
        let current = self
            .published
            .as_ref()
            .is_some_and(|doc| doc.matches(candidate, look, width, opts, theme_epoch));
        let pending = self
            .preparing
            .as_ref()
            .is_some_and(|doc| doc.matches(candidate, look, width, opts, theme_epoch));
        if !pending {
            self.preparing = None;
        }
        !current && !pending
    }
}

impl DocumentLayout {
    fn matches(
        &self,
        snapshot: &Rc<ParsedSnapshot>,
        look: Look,
        width: f64,
        opts: &MdOpts,
        theme_epoch: u64,
    ) -> bool {
        Rc::ptr_eq(&self.snapshot, snapshot)
            && self.look == look
            && self.width == width
            && self.font_size == opts.font_size
            && self.occurrence == opts.find.as_ref().map(|find| find.occurrence)
            && self.theme_epoch == theme_epoch
    }
}

/// Publish coherent source/layout revisions. Small live and historical revisions can finish
/// in this frame; larger or over-budget work retains the previous snapshot.
#[allow(clippy::too_many_arguments)]
pub fn draw_worker(cx: &mut Cx2d, d: &mut Draw, opts: &mut MdOpts, x: f64, y: f64, w: f64) -> f64 {
    let mut presentation = std::mem::take(&mut d.state.markdown_presentation);
    let epoch = d.state.markdown_worker.epoch();
    let theme_epoch = crate::theme::epoch();
    if presentation.epoch != epoch {
        presentation = MarkdownPresentation {
            epoch,
            ..Default::default()
        };
    }
    let mut measured_layout = None;
    if !d.state.managed_preparation || d.state.preparing {
        let candidate = d.state.markdown_worker.candidate().or_else(|| {
            presentation
                .published
                .as_ref()
                .map(|doc| doc.snapshot.clone())
        });
        if let Some(candidate) = candidate
            && presentation.retarget(&candidate, d.look, w, opts, theme_epoch)
        {
            let previous = presentation.published.as_ref().filter(|doc| {
                doc.look == d.look
                    && doc.theme_epoch == theme_epoch
                    && doc.width == w
                    && doc.font_size == opts.font_size
                    && doc.occurrence == opts.find.as_ref().map(|find| find.occurrence)
            });
            // Only the immutable prefix survives an append. Retiring the old
            // tail drops its layouts without scanning the prefix's entire map.
            let prefix = PrefixLayout::for_snapshot(&candidate, previous);
            presentation.preparing = Some(DocumentLayout {
                snapshot: candidate,
                prefix,
                look: d.look,
                theme_epoch,
                width: w,
                font_size: opts.font_size,
                occurrence: opts.find.as_ref().map(|find| find.occurrence),
                resume: None,
                projection: None,
                cache: ParagraphCache::default(),
            });
        }
        if let Some(mut preparing) = presentation.preparing.take() {
            measured_layout = prepare_document(cx, d, opts, &mut preparing, x, y);
            if !preparing.cache.pending {
                d.state.markdown_worker.publish(preparing.snapshot.revision);
                if let Some(previous) = &mut presentation.published {
                    preparing.inherit_projection(previous);
                }
                presentation.published = Some(preparing);
                presentation.reprepare_published = false;
            } else {
                presentation.preparing = Some(preparing);
            }
        }
        if presentation.reprepare_published && presentation.preparing.is_none() {
            presentation.reprepare_published = false;
            if let Some(published) = presentation.published.as_mut() {
                measured_layout = prepare_document(cx, d, opts, published, x, y);
                presentation.reprepare_published = published.cache.pending;
            }
        }
    }
    d.animating |= presentation.reprepare_published
        || presentation.preparing.is_some()
        || d.state.markdown_worker.is_pending();
    let height = if let Some(published) = presentation.published.as_mut() {
        published.cache.frozen = true;
        published.cache.advance_available = false;
        // A successful preparation already measured this exact revision.
        // Pending candidates must still measure the previous published one.
        if let Some((height, counter, seen)) = measured_layout {
            opts.counter = counter;
            if let Some(find) = opts.find.as_deref_mut() {
                find.seen = seen;
            }
            height
        } else {
            draw_document(cx, d, opts, published, x, y)
        }
    } else {
        0.0
    };
    d.state.markdown_presentation = presentation;
    height
}

fn prepare_document(
    cx: &mut Cx2d,
    d: &mut Draw,
    opts: &mut MdOpts,
    doc: &mut DocumentLayout,
    x: f64,
    y: f64,
) -> Option<(f64, usize, usize)> {
    let resumed = doc.resume.is_some();
    let deadline = Instant::now() + PREPARATION_PASS;
    doc.cache.pending = false;
    doc.cache.advance_available = true;
    doc.cache.advance_deadline = Some(deadline);
    doc.cache.frozen = false;
    doc.cache.inline_policy = doc.snapshot.inline;
    let inline = doc.snapshot.inline != InlinePreparation::Background;
    doc.cache.inline_remaining = if inline { INTERACTIVE_SOURCE_BYTES } else { 0 };
    doc.cache.inline_deadline = inline.then_some(deadline);
    let layout = measured(cx, d, opts, |cx, d, opts| {
        let height = draw_document(cx, d, opts, doc, x, y);
        (
            height,
            opts.counter,
            opts.find.as_ref().map_or(0, |f| f.seen),
        )
    });
    if !doc.cache.pending {
        doc.cache.tables = None;
    }
    // A suffix's height is never a document height. On publication the
    // frozen pass below measures the complete, current geometry once.
    (d.dry() && !doc.cache.pending && !resumed).then_some(layout)
}

fn draw_document(
    cx: &mut Cx2d,
    d: &mut Draw,
    opts: &mut MdOpts,
    doc: &mut DocumentLayout,
    x: f64,
    y: f64,
) -> f64 {
    let look = std::mem::replace(&mut d.look, doc.look);
    let font_size = std::mem::replace(&mut opts.font_size, doc.font_size);
    let previous_find_y = d.state.find_y;
    let current_find = doc.occurrence == opts.find.as_ref().map(|find| find.occurrence)
        && doc.snapshot.find_pattern.as_deref()
            == opts.find.as_ref().map(|find| find.pattern.as_str());
    if current_find && let Some(height) = doc.projected(cx, d, opts, dvec2(x, y)) {
        opts.font_size = font_size;
        d.look = look;
        return height;
    }
    let preparing = !doc.cache.frozen;
    let mut start = (0, 0);
    let mut height = 0.0;
    let mut gap = 0.0;
    let prefix = doc.prefix.as_ref();
    let chunks = prefix.map_or(&[][..], |prefix| prefix.chunks.as_slice());
    let measure_prefix = d.dry()
        && current_find
        && doc.resume.is_none()
        && opts.counter == 0
        && opts.find.as_ref().is_none_or(|find| find.seen == 0);
    if preparing && let Some(resume) = doc.resume.take() {
        start = (resume.chunk, resume.block);
        opts.counter = resume.counter;
        if let Some(find) = opts.find.as_deref_mut() {
            find.seen = resume.seen;
        }
    } else if measure_prefix && let Some(measured) = prefix.and_then(|p| p.measured) {
        start.0 = measured.chunks;
        height = measured.height;
        gap = measured.gap;
        opts.counter = measured.counter;
        if let Some(find) = opts.find.as_deref_mut() {
            find.seen = measured.seen;
        }
    }
    doc.cache.dynamic_height = false;
    std::mem::swap(&mut d.state.markdown_paragraphs, &mut doc.cache);
    let cache = &mut d.state.markdown_paragraphs;
    let mut tail_entries = prefix
        .filter(|_| start.0 < chunks.len())
        .map(|prefix| std::mem::replace(&mut cache.entries, prefix.entries.clone()));
    let mut measured = None;
    let remaining = chunks[start.0..]
        .iter()
        .chain(std::iter::once(&doc.snapshot.tail));
    'chunks: for (index, chunk) in remaining.enumerate() {
        let ci = start.0 + index;
        if ci == chunks.len()
            && let Some(tail) = tail_entries.take()
        {
            let cache = &mut d.state.markdown_paragraphs;
            cache.entries = tail;
            if measure_prefix && !cache.pending && !cache.dynamic_height {
                measured = Some(PrefixMeasurement {
                    chunks: ci,
                    height,
                    gap,
                    counter: opts.counter,
                    seen: opts.find.as_ref().map_or(0, |find| find.seen),
                });
            }
        }
        if chunk.blocks.is_empty() {
            continue;
        }
        d.state.markdown_paragraphs.owner = Some(chunk.blocks.clone());
        d.state.markdown_paragraphs.snapshot = Some(chunk.clone());
        let first = if ci == start.0 { start.1 } else { 0 };
        for (bi, block) in chunk.blocks.iter().enumerate().skip(first) {
            if preparing {
                let cache = &mut d.state.markdown_paragraphs;
                // Keep advancing later blocks while budget remains, but
                // never skip a pending layout, table or syntax result.
                if !cache.pending {
                    doc.resume = Some(PreparationCursor {
                        chunk: ci,
                        block: bi,
                        counter: opts.counter,
                        seen: opts.find.as_ref().map_or(0, |find| find.seen),
                    });
                }
                if !cache.advance_available {
                    cache.pending = true;
                    break 'chunks;
                }
            }
            height += gap;
            gap = after_block(block, d.look.compact);
            height += draw_block(
                cx,
                d,
                opts,
                block,
                x,
                y + height,
                doc.width,
                doc.look.palette.foreground,
                0,
                None,
            );
        }
    }
    // A suspended pass may still have the prefix map installed.
    if let Some(tail) = tail_entries {
        d.state.markdown_paragraphs.entries = tail;
    }
    if let Some(measured) = measured {
        doc.prefix.as_mut().expect("measured prefix").measured = Some(measured);
    }
    if preparing && !d.state.markdown_paragraphs.pending {
        doc.resume = None;
    }
    if !current_find {
        d.state.find_y = previous_find_y;
    }
    std::mem::swap(&mut d.state.markdown_paragraphs, &mut doc.cache);
    opts.font_size = font_size;
    d.look = look;
    height
}

fn find_in_matches(opts: &mut MdOpts, matches: &[(usize, usize)]) -> Option<(usize, usize)> {
    let find = opts.find.as_deref_mut()?;
    let found = find
        .occurrence
        .checked_sub(find.seen)
        .and_then(|index| matches.get(index))
        .copied();
    find.seen += matches.len();
    found
}

#[allow(clippy::too_many_arguments)]
fn prepare_paragraph(
    cx: &mut Cx2d,
    d: &mut Draw,
    opts: &mut MdOpts,
    inlines: &[Inline],
    w: f64,
    para: &Para,
    height: f64,
    align: Alignment,
) -> Option<Rc<PreparedRich>> {
    let address = inlines.as_ptr() as usize;
    let key = if d.state.markdown_paragraphs.snapshot.is_some() {
        LayoutCacheKey::Document(
            address,
            w.to_bits(),
            height.to_bits(),
            para.bold,
            align as u8,
        )
    } else {
        LayoutCacheKey::Legacy(address)
    };
    if d.state.markdown_paragraphs.frozen {
        let entries = d.state.markdown_paragraphs.entries.borrow();
        let prepared = entries.get(&key)?.prepared()?.clone();
        find_in_matches(opts, &prepared.rich.find_matches);
        return Some(prepared);
    }
    let semantic = d
        .state
        .markdown_paragraphs
        .snapshot
        .as_ref()
        .and_then(|snapshot| snapshot.paragraphs.get(&ParagraphKey::of(inlines)))
        .cloned();
    if let Some(semantic) = semantic {
        if semantic.empty {
            return None;
        }
        return prepare_semantic(cx, d, opts, key, semantic, w, para, height, align, None);
    }
    let style = ParagraphStyle {
        look: d.look,
        theme_epoch: crate::theme::epoch(),
        size: para.size,
        color: para.color,
        bold: para.bold,
        width: w,
        height,
        align,
    };
    let pattern = opts.find.as_ref().map(|find| find.pattern.as_str());
    if let Some(cached) = d.state.markdown_paragraphs.entries.borrow().get(&key)
        && let Some(legacy) = &cached.legacy
        && legacy.len == inlines.len()
        && legacy.style == style
        && legacy.pattern.as_deref() == pattern
        && cached
            .owner
            .upgrade()
            .zip(d.state.markdown_paragraphs.owner.as_ref())
            .is_some_and(|(old, owner)| Rc::ptr_eq(&old, owner))
        && let Some(prepared) = cached.prepared()
    {
        if find_in_matches(opts, &prepared.rich.find_matches) == prepared.found {
            return Some(prepared.clone());
        }
        if let Some(find) = opts.find.as_deref_mut() {
            find.seen -= prepared.rich.find_matches.len();
        }
    }
    let rich = super::worker::flatten(inlines);
    if rich.empty {
        return None;
    }
    let prepared = prepare_legacy(cx, d, opts, rich, para, w, height, align);
    if let Some(owner) = &d.state.markdown_paragraphs.owner {
        d.state.markdown_paragraphs.entries.borrow_mut().insert(
            key,
            CachedParagraph {
                owner: Rc::downgrade(owner),
                legacy: Some(Box::new(LegacyInputs {
                    len: inlines.len(),
                    style,
                    pattern: opts
                        .find
                        .as_ref()
                        .map(|find| find.pattern.as_str().to_owned()),
                })),
                layout: ParagraphLayout::Ready(prepared.clone()),
            },
        );
    }
    Some(prepared)
}

#[allow(clippy::too_many_arguments)]
fn prepare_semantic(
    cx: &mut Cx2d,
    d: &mut Draw,
    opts: &mut MdOpts,
    key: LayoutCacheKey,
    rich: Arc<SemanticParagraph>,
    w: f64,
    para: &Para,
    height: f64,
    align: Alignment,
    colors: Option<highlight::Colored>,
) -> Option<Rc<PreparedRich>> {
    let cache = &d.state.markdown_paragraphs;
    if cache.frozen {
        let prepared = cache.entries.borrow().get(&key)?.prepared()?.clone();
        find_in_matches(opts, &prepared.rich.find_matches);
        return Some(prepared);
    }
    let found = find_in_matches(opts, &rich.find_matches);
    // The stable prefix is revisited on every reveal. Leave its entries in
    // place; only the mutable tail needs span mapping and layout admission.
    let entries = cache.entries.clone();
    let mut entries = entries.borrow_mut();
    let entry = entries.entry(key).or_insert_with(|| CachedParagraph {
        owner: cache.owner.as_ref().map(Rc::downgrade).unwrap_or_default(),
        legacy: None,
        layout: ParagraphLayout::Preparing(Box::new(PendingParagraph {
            remaining: rich.spans.first().map_or(0, |span| span.len),
            rich,
            spans: Vec::new(),
            ready_spans: None,
            cursor: 0,
            byte: 0,
            colors,
            color_cursor: 0,
            layout: None,
        })),
    });
    let pending = match &mut entry.layout {
        ParagraphLayout::Ready(prepared) => return Some(prepared.clone()),
        ParagraphLayout::Preparing(pending) => pending.as_mut(),
    };
    let inline = pending.layout.is_none() && cache.can_layout_inline(cx, pending.rich.text.len());
    // Evaluated first: an inline paragraph must not end the pass for the
    // background paragraphs after it.
    if d.state.markdown_paragraphs.take_advance(Instant::now()) || inline {
        for _ in 0..256 {
            let Some(span) = pending.rich.spans.get(pending.cursor) else {
                break;
            };
            let mut mapped = para.span(span, &d.look);
            let a = pending.byte;
            let mut b = a + pending.remaining;
            if let Some(colors) = &pending.colors {
                while colors
                    .get(pending.color_cursor)
                    .is_some_and(|(range, _)| range.end <= a)
                {
                    pending.color_cursor += 1;
                }
                if let Some((range, syntax_color)) = colors.get(pending.color_cursor) {
                    if range.start > a {
                        b = b.min(range.start);
                    } else {
                        b = b.min(range.end);
                        mapped.color = syntax_color.unwrap_or(mapped.color);
                    }
                }
            }
            mapped.len = b - a;
            push_mapped(
                d.kit,
                &mut pending.spans,
                mapped,
                span.style,
                a,
                found,
                d.look.palette.surface0,
            );
            pending.byte = b;
            pending.remaining -= b - a;
            if pending.remaining == 0 {
                pending.cursor += 1;
                pending.remaining = pending
                    .rich
                    .spans
                    .get(pending.cursor)
                    .map_or(0, |span| span.len);
            }
        }
        if pending.cursor == pending.rich.spans.len() {
            if pending.spans.is_empty() && pending.ready_spans.is_none() {
                pending.spans.push(d.kit.rich_span(RichSpan {
                    len: 0,
                    font: Font::Mono,
                    size_px: d.look.code(),
                    color: para.color,
                }));
            }
            let base = pending
                .rich
                .spans
                .first()
                .map(|span| para.font(span))
                .unwrap_or(Font::Regular);
            let laidout = if inline
                && d.state
                    .markdown_paragraphs
                    .can_layout_inline(cx, pending.rich.text.len())
            {
                d.state
                    .markdown_paragraphs
                    .take_inline_layout(cx, pending.rich.text.len());
                Some(d.kit.layout_mapped_rich(
                    cx,
                    &pending.rich.text,
                    &pending.spans,
                    base,
                    w.is_finite().then_some(w),
                    height,
                    offset(align, 1.0) as f32,
                ))
            } else {
                let spans = pending
                    .ready_spans
                    .get_or_insert_with(|| Arc::new(std::mem::take(&mut pending.spans)));
                let layout = pending.layout.get_or_insert_with(AsyncLayout::default);
                d.kit.advance_rich_layout(
                    cx,
                    layout,
                    1,
                    pending.rich.text.clone(),
                    spans.clone(),
                    base,
                    w.is_finite().then_some(w),
                    height,
                    offset(align, 1.0) as f32,
                );
                (!layout.is_pending())
                    .then(|| layout.completed().cloned())
                    .flatten()
            };
            if let Some(laidout) = laidout {
                let prepared = Rc::new(PreparedRich {
                    rich: pending.rich.clone(),
                    inset: offset(align, w - laidout_size(&laidout).x),
                    laidout,
                    found,
                });
                entry.layout = ParagraphLayout::Ready(prepared.clone());
                return Some(prepared);
            }
        }
    }
    d.state.markdown_paragraphs.pending = true;
    None
}

/// Recolors bytes `start..end` (find highlight text).
fn recolor_spans(spans: &mut Vec<RichSpan>, start: usize, end: usize, color: Vec4) {
    let mut offset = 0;
    let mut i = 0;
    while i < spans.len() && offset < end {
        let span = spans[i];
        let next = offset + span.len;
        let (s, e) = (start.max(offset), end.min(next));
        if s < e {
            if s > offset {
                spans.insert(
                    i,
                    RichSpan {
                        len: s - offset,
                        ..span
                    },
                );
                i += 1;
            }
            spans[i] = RichSpan {
                len: e - s,
                color,
                ..span
            };
            if e < next {
                spans.insert(
                    i + 1,
                    RichSpan {
                        len: next - e,
                        ..span
                    },
                );
            }
        }
        offset = next;
        i += 1;
    }
}

fn style_font(style: Style) -> Font {
    match (style.bold, style.italic) {
        (true, true) => Font::BoldItalic,
        (true, false) => Font::Bold,
        (false, true) => Font::Italic,
        (false, false) => Font::Regular,
    }
}

struct Para {
    size: f64,
    color: Vec4,
    bold: bool,
}

impl Para {
    fn font(&self, span: &SemanticSpan) -> Font {
        if span.code || span.style.kbd {
            Font::Mono
        } else {
            let mut style = span.style;
            style.bold |= self.bold;
            style_font(style)
        }
    }

    fn span(&self, span: &SemanticSpan, look: &Look) -> RichSpan {
        let style = span.style;
        let size = if span.code || style.kbd {
            look.code()
        } else {
            self.size
        };
        let scale = if style.subscript || style.superscript {
            0.75
        } else if style.small {
            0.85
        } else {
            1.0
        };
        RichSpan {
            len: span.len,
            font: self.font(span),
            size_px: size * scale,
            color: if span.link || style.footnote {
                look.palette.accent_bright
            } else {
                self.color
            },
        }
    }
}

fn push_mapped(
    kit: &mut ChatKit,
    spans: &mut Vec<FontSpan>,
    span: RichSpan,
    style: Style,
    start: usize,
    found: Option<(usize, usize)>,
    found_color: Vec4,
) {
    let end = start + span.len;
    let mut cuts = [start, end, end, end];
    if let Some((s, e)) = found {
        cuts = [start, s.clamp(start, end), e.clamp(start, end), end];
    }
    for bounds in cuts.windows(2) {
        if bounds[0] == bounds[1] {
            continue;
        }
        let mut mapped = kit.rich_span(RichSpan {
            len: bounds[1] - bounds[0],
            color: if found.is_some_and(|(s, e)| bounds[0] >= s && bounds[1] <= e) {
                found_color
            } else {
                span.color
            },
            ..span
        });
        mapped.style.baseline_shift_in_ems = match (style.superscript, style.subscript) {
            (true, false) => 0.4,
            (false, true) => -0.22,
            _ => 0.0,
        };
        if let Some(last) = spans.last_mut().filter(|last| last.style == mapped.style) {
            last.len += mapped.len;
        } else {
            spans.push(mapped);
        }
    }
}

// Legacy layouts are synchronous, but use exactly the same run-local semantic
// offsets as prepared worker chunks, including padding and link destinations.
#[allow(clippy::too_many_arguments)]
fn prepare_legacy(
    cx: &mut Cx2d,
    d: &mut Draw,
    opts: &mut MdOpts,
    mut rich: SemanticParagraph,
    para: &Para,
    w: f64,
    height: f64,
    align: Alignment,
) -> Rc<PreparedRich> {
    let matches: Arc<[(usize, usize)]> = opts
        .find
        .as_ref()
        .map(|find| rich.matches(&find.pattern))
        .unwrap_or_default();
    let found = find_in_matches(opts, &matches);
    let mut spans = Vec::with_capacity(rich.spans.len());
    let mut start = 0;
    for span in rich.spans.iter() {
        push_mapped(
            d.kit,
            &mut spans,
            para.span(span, &d.look),
            span.style,
            start,
            found,
            d.look.palette.surface0,
        );
        start += span.len;
    }
    let base = rich
        .spans
        .first()
        .map_or(Font::Regular, |span| para.font(span));
    let laidout = d.kit.layout_mapped_rich(
        cx,
        &rich.text,
        &spans,
        base,
        w.is_finite().then_some(w),
        height,
        offset(align, 1.0) as f32,
    );
    rich.find_matches = matches;
    Rc::new(PreparedRich {
        rich: Arc::new(rich),
        inset: offset(align, w - laidout_size(&laidout).x),
        laidout,
        found,
    })
}

/// Positions relative to the paragraph origin, using the run's actual glyph
/// size and baseline rather than the tallest glyph on the same wrapped row.
fn decoration_lines(laidout: &LaidoutText, top: f64, start: usize) -> (f64, f64) {
    let row = &laidout.rows[laidout
        .rows
        .partition_point(|row| row.origin_in_lpxs.y - row.ascender_in_lpxs < top as f32)];
    let local = start.saturating_sub(row.text.start_in_parent());
    let index = row
        .glyphs
        .partition_point(|glyph| glyph.cluster <= local)
        .saturating_sub(1);
    let glyph = &row.glyphs[index];
    let baseline = row.origin_in_lpxs.y + glyph.origin_in_lpxs.y;
    let em = glyph.font_size_in_lpxs;
    ((baseline - em * 0.3) as f64, (baseline + em * 0.1) as f64)
}

#[allow(clippy::too_many_arguments)]
fn draw_prepared(
    cx: &mut Cx2d,
    d: &mut Draw,
    _opts: &mut MdOpts,
    prepared: &PreparedRich,
    x: f64,
    y: f64,
    _w: f64,
    _height: f64,
) -> f64 {
    let rich = &prepared.rich;
    let p = d.look.palette;
    let found = prepared.found;
    let laidout = prepared.laidout.clone();
    let size = laidout_size(&laidout);
    let pos = dvec2(x, y);
    if d.dry() {
        if d.canvas.recording && !d.canvas.dry {
            paint_find(cx, d, &laidout, pos, found);
            d.canvas.add_paragraph(laidout, pos, rich, prepared.inset);
        }
        return size.y;
    }
    let visible = d
        .kit
        .viewport
        .map(|viewport| {
            laidout.visible_row_range(
                (viewport.pos.y - y) as f32,
                (viewport.pos.y + viewport.size.y - y) as f32,
            )
        })
        .unwrap_or(0..laidout.rows.len());
    if visible.is_empty() && found.is_none() {
        // A cross-block selection still includes offscreen paragraphs. A
        // find target also needs its absolute position before scrolling.
        d.canvas.add_paragraph(laidout, pos, rich, prepared.inset);
        return size.y;
    }
    let visible_start = laidout
        .rows
        .get(visible.start)
        .map(|row| row.text.start_in_parent())
        .unwrap_or(laidout.text.len());
    let visible_end = visible
        .end
        .checked_sub(1)
        .and_then(|index| laidout.rows.get(index))
        .map(|row| row.text.end_in_parent())
        .unwrap_or(0);
    for range in rich
        .decorations
        .iter()
        .skip(
            rich.decorations
                .partition_point(|range| range.end <= visible_start),
        )
        .take_while(|range| range.start < visible_end)
    {
        let style = range.style;
        for r in range_rects_visible(&laidout, range.start, range.end, pos, d.kit.viewport) {
            // A selection crossing a blank row includes a zero-width rect,
            // with neither glyphs nor a decoration to paint.
            if r.size.x == 0.0 {
                continue;
            }
            let top = r.pos.y;
            let r = r.translate(pos);
            if range.code || style.kbd {
                let chip = Rect {
                    pos: r.pos - dvec2(3.0, 0.0),
                    size: r.size + dvec2(6.0, 0.0),
                };
                if style.kbd {
                    d.kit.bordered(cx, chip, p.surface2, 4.0, p.border, 1.0);
                } else {
                    d.kit.rect(cx, chip, p.surface2, 4.0);
                }
            }
            if style.highlight {
                d.kit.rect(cx, r, with_alpha(p.warning, 0.32), 1.5);
            }
            if style.strike || style.underline {
                let (strike, underline) = decoration_lines(&laidout, top, range.start);
                for (active, line) in [(style.strike, strike), (style.underline, underline)] {
                    if active {
                        d.kit.rect(
                            cx,
                            rect_xywh(r.pos.x, y + line, r.size.x, 1.0),
                            p.foreground,
                            0.0,
                        );
                    }
                }
            }
        }
    }
    paint_find(cx, d, &laidout, pos, found);
    d.kit.draw_rich(cx, pos, &laidout);
    let first_link = rich
        .link_max_ends
        .partition_point(|&end| end <= visible_start);
    for (s, e, href, kind, text) in rich
        .links
        .iter()
        .skip(first_link)
        .take_while(|link| link.0 < visible_end)
    {
        let hovered = d.state.hover_link.as_deref() == Some(href.as_ref()) && !d.look.mobile;
        for r in range_rects_visible(&laidout, *s, *e, pos, d.kit.viewport) {
            let r = r.translate(pos);
            if hovered {
                d.kit.rect(
                    cx,
                    rect_xywh(r.pos.x, r.pos.y + r.size.y - 2.0, r.size.x, 1.0),
                    p.accent_bright,
                    0.0,
                );
            }
            d.canvas.add_hit(
                r,
                HitTarget::Link {
                    href: href.clone(),
                    kind: *kind,
                    text: text.clone(),
                },
            );
        }
    }
    d.canvas.add_paragraph(laidout, pos, rich, prepared.inset);
    size.y
}

fn contains_images(d: &Draw, inlines: &[Inline]) -> bool {
    d.state
        .markdown_paragraphs
        .snapshot
        .as_ref()
        .and_then(|snapshot| snapshot.paragraphs.get(&ParagraphKey::of(inlines)))
        .map_or_else(
            || {
                inlines
                    .iter()
                    .any(|inline| matches!(inline, Inline::Image { .. }))
            },
            |paragraph| paragraph.contains_images,
        )
}

#[allow(clippy::too_many_arguments)]
fn paragraph(
    cx: &mut Cx2d,
    d: &mut Draw,
    opts: &mut MdOpts,
    inlines: &[Inline],
    x: f64,
    y: f64,
    w: f64,
    para: &Para,
    height: f64,
) -> f64 {
    aligned_paragraph(cx, d, opts, inlines, x, y, w, para, height, Alignment::None)
}

fn offset(align: Alignment, free: f64) -> f64 {
    match align {
        Alignment::Center => free.max(0.0) * 0.5,
        Alignment::Right => free.max(0.0),
        _ => 0.0,
    }
}

#[allow(clippy::too_many_arguments)]
fn aligned_paragraph(
    cx: &mut Cx2d,
    d: &mut Draw,
    opts: &mut MdOpts,
    inlines: &[Inline],
    x: f64,
    y: f64,
    w: f64,
    para: &Para,
    height: f64,
    align: Alignment,
) -> f64 {
    if d.state
        .markdown_paragraphs
        .snapshot
        .as_ref()
        .and_then(|snapshot| snapshot.paragraphs.get(&ParagraphKey::of(inlines)))
        .is_some_and(|paragraph| !paragraph.contains_images)
    {
        return prepare_paragraph(cx, d, opts, inlines, w, para, height, align)
            .map(|prepared| draw_prepared(cx, d, opts, &prepared, x, y, w, height))
            .unwrap_or(0.0);
    }
    // Images break the paragraph into text / image / text segments.
    let mut cursor = y;
    let mut start = 0;
    let mut first = true;
    let flush = |cx: &mut Cx2d,
                 d: &mut Draw,
                 opts: &mut MdOpts,
                 segment: &[Inline],
                 cursor: &mut f64,
                 first: &mut bool| {
        if segment.is_empty() {
            return;
        }
        let Some(prepared) = prepare_paragraph(cx, d, opts, segment, w, para, height, align) else {
            return;
        };
        if !*first {
            *cursor += 8.0;
        }
        *cursor += draw_prepared(cx, d, opts, &prepared, x, *cursor, w, height);
        *first = false;
    };
    for (index, inline) in inlines.iter().enumerate() {
        if let Inline::Image {
            url,
            alt,
            link,
            size,
        } = inline
        {
            flush(cx, d, opts, &inlines[start..index], &mut cursor, &mut first);
            start = index + 1;
            if !first {
                cursor += 8.0;
            }
            cursor += image(
                cx,
                d,
                opts,
                url,
                alt,
                x,
                cursor,
                w,
                para,
                link.as_ref(),
                *size,
                align,
            );
            first = false;
        }
    }
    flush(cx, d, opts, &inlines[start..], &mut cursor, &mut first);
    cursor - y
}

/// Reserve a placeholder while loading, then size both layout and paint to the
/// intrinsic aspect ratio. Files previews retain the original height when possible.
#[allow(clippy::too_many_arguments)]
fn image(
    cx: &mut Cx2d,
    d: &mut Draw,
    opts: &mut MdOpts,
    url: &images::ImageUri,
    alt: &str,
    x: f64,
    y: f64,
    w: f64,
    para: &Para,
    link: Option<&(String, FileLinkSourceType)>,
    size: ImageSize,
    align: Alignment,
) -> f64 {
    let max_height = match size.height {
        Some(ImageLength::Pixels(px)) => px.min(320) as f64,
        _ => 320.0,
    };
    let preview = d.state.preview_images.is_some();
    let bounds = |width, height| image_bounds(width, height, x, y, w, size, align, preview);
    // Dry table passes can use (0, 0) for every cell. Only the final paint
    // knows which image boxes intersect the viewport and nested clips.
    let paint = !d.dry() && !d.canvas.recording;
    let owner = paint.then(|| d.result_owner(cx)).flatten();
    let viewport = d.kit.viewport.or(d.canvas.viewport);
    let clip = d
        .canvas
        .clip_stack
        .last()
        .map(|r| r.translate(d.canvas.origin));
    let presentation = &mut **d.state;
    let cache = &mut presentation.markdown_paragraphs;
    cache.dynamic_height = true;
    cache.has_images = true;
    let (state, texture) = cache.images.measure(
        cx,
        opts.core,
        opts.host_id,
        opts.workspace_root,
        url,
        opts.key,
        owner,
        match size.width {
            Some(ImageLength::Pixels(px)) => w.min(px as f64),
            _ => w,
        },
        presentation.preview_images.as_deref_mut(),
        |metrics| {
            if !paint {
                return false;
            }
            let bounds = match *metrics {
                Metrics::Loading => rect_xywh(x, y, w, max_height),
                Metrics::Ready(width, height) => bounds(width, height),
                Metrics::Alt | Metrics::Error(_) => return false,
            };
            let mut visible = bounds;
            for rect in [viewport, clip, cx.turtle_paint_clip()]
                .into_iter()
                .flatten()
            {
                visible = visible.clip((rect.pos, rect.pos + rect.size));
            }
            visible.size.x > 0.0 && visible.size.y > 0.0
        },
    );
    if matches!(state, Metrics::Loading | Metrics::Ready(..)) {
        d.canvas
            .add_image(url, alt, link.map(|(href, _)| href.as_str()), size);
    }
    match state {
        Metrics::Loading => {
            if paint && link.is_some() {
                d.canvas
                    .add_hit(rect_xywh(x, y, w, max_height), image_hit(url, alt, link));
            }
            max_height
        }
        Metrics::Alt | Metrics::Error(_) => {
            let text = if let Metrics::Error(error) = state {
                crate::common::tr_args("tailnet.imageFailed", &[("error", &error)])
            } else if alt.is_empty() {
                crate::common::tr("message.attachments.imageLoadFailed")
            } else {
                alt.to_owned()
            };
            let mut fallback = Inline::Text {
                text,
                style: Style::default(),
            };
            if let Some((href, kind)) = link {
                fallback = Inline::Link {
                    href: href.clone(),
                    kind: *kind,
                    children: vec![fallback],
                };
            }
            let rich = super::worker::flatten(&[fallback]);
            let prepared = prepare_legacy(cx, d, opts, rich, para, w, 1.4, align);
            draw_prepared(cx, d, opts, &prepared, x, y, w, 1.4)
        }
        Metrics::Ready(width, height) => {
            let r = bounds(width, height);
            if let Some(texture) = &texture {
                d.kit.texture(cx, r, texture, 8.0);
            }
            if paint && (texture.is_some() || link.is_some()) {
                d.canvas.add_hit(r, image_hit(url, alt, link));
            }
            r.size.y
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn image_bounds(
    width: usize,
    height: usize,
    x: f64,
    y: f64,
    available: f64,
    size: ImageSize,
    align: Alignment,
    preview: bool,
) -> Rect {
    let aspect = width as f64 / height.max(1) as f64;
    let limit = if preview { height as f64 } else { 320.0 };
    let max_width = size
        .width
        .map_or(available, |limit| available.min(limit.resolve(width)));
    let max_height = size
        .height
        .map_or(limit, |requested| limit.min(requested.resolve(height)));
    let height = max_height.min(max_width / aspect);
    let width = height * aspect;
    let align = if align == Alignment::None {
        Alignment::Center
    } else {
        align
    };
    rect_xywh(x + offset(align, available - width), y, width, height)
}

fn image_hit(
    url: &images::ImageUri,
    alt: &str,
    link: Option<&(String, FileLinkSourceType)>,
) -> HitTarget {
    match link {
        Some((href, kind)) => HitTarget::Link {
            href: Arc::from(href.as_str()),
            kind: *kind,
            text: Arc::from(alt),
        },
        None => HitTarget::Image { key: url.clone() },
    }
}

fn heading_scale(level: u8) -> f64 {
    match level {
        1 => 1.6,
        2 => 1.4,
        3 => 1.25,
        4 => 1.1,
        5 => 1.0,
        _ => 0.9,
    }
}

/// Draws `blocks`; returns the total height.
#[allow(clippy::too_many_arguments)]
pub fn draw_blocks(
    cx: &mut Cx2d,
    d: &mut Draw,
    opts: &mut MdOpts,
    blocks: &[Block],
    x: f64,
    y: f64,
    w: f64,
    color: Vec4,
    tight: bool,
) -> f64 {
    let key = blocks.as_ptr() as usize;
    let cache = &d.state.markdown_paragraphs;
    let saved = cache
        .nested
        .as_ref()
        .and_then(|n| n.bodies.get(&key))
        .cloned();
    let mut recording = (blocks.len() >= MIN_ROWS && d.canvas.recording && !d.canvas.dry)
        .then(|| Series::new(blocks.len()));
    let rows = saved
        .as_ref()
        .map_or(0..blocks.len(), |s| s.visible(d, opts, y));
    let mut cursor = y + saved.as_ref().map_or(0.0, |s| s.top(rows.start));
    let mut gap = 0.0;
    for block in &blocks[rows] {
        cursor += gap;
        if let Some(series) = &mut recording {
            series.record(cursor - y, y, d, opts);
        }
        cursor += draw_block(cx, d, opts, block, x, cursor, w, color, 0, None);
        gap = if tight {
            4.0
        } else {
            after_block(block, d.look.compact)
        };
    }
    if let Some(mut series) = recording {
        series.record(cursor - y, y, d, opts);
        d.state
            .markdown_paragraphs
            .nested
            .get_or_insert_with(Box::default)
            .bodies
            .insert(key, Rc::new(series));
    }
    saved.map_or(cursor - y, |s| s.finish(d, opts))
}

fn after_block(block: &Block, compact: bool) -> f64 {
    match block {
        Block::Section {
            kind: Section::Branch { .. } | Section::Step { .. },
            ..
        } => 4.0,
        _ => block_gap(compact),
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Marker {
    Bullet,
    Ordered,
    Task(bool),
}

/// enriched-markdown `BaseListSpan`, relative to the list's `x` (the enclosing
/// item's text edge): the marker's right edge and the item text's left edge.
/// Nesting level d reserves its marker column d × marginLeft (20) from the root
/// list, and the text starts gapWidth (7) after the item's own column,
/// truncated like the span's Int leading margin. A root list's text starts
/// marginLeft from the paragraph edge, or later when its marker column is wider.
/// The app's pinned nightly indented nested text a fixed 20 from its parent's
/// text instead, which drew a marker wider than the parent's (a number under a
/// bullet) over the text.
/// `parent` is the enclosing item's column width and `marker` this item's,
/// both without `extra`: the whole pixels an ordered list adds to fit numbers
/// wider than "99.".
fn list_columns(parent: Option<f64>, marker: f64, extra: f64) -> (f64, f64) {
    let text = (marker + 7.0).floor();
    let origin = match parent {
        Some(parent) => 20.0 - (parent + 7.0).floor(),
        None => (20.0 - text).max(0.0),
    };
    (origin + marker + extra, origin + text + extra)
}

#[allow(clippy::too_many_arguments)]
fn draw_block(
    cx: &mut Cx2d,
    d: &mut Draw,
    opts: &mut MdOpts,
    block: &Block,
    x: f64,
    y: f64,
    w: f64,
    color: Vec4,
    depth: usize,
    parent: Option<f64>,
) -> f64 {
    let p = d.look.palette;
    let fs = opts.font_size;
    if d.canvas.capturing() {
        let element = match block {
            Block::Paragraph(_) => Element::Paragraph,
            Block::Aligned(align, _) => Element::Aligned(*align),
            Block::Definitions(_) => Element::Definitions,
            Block::Footnotes(_) => Element::Footnotes,
            Block::DisplayMath(math) => math.element(),
            Block::Heading { level, .. } => Element::Heading(*level),
            Block::Quote(_) => Element::Quote,
            Block::List { start, .. } => Element::List(*start),
            Block::Table { .. } => Element::Table,
            Block::Code { lang, .. } => d.canvas.pre(lang),
            Block::Section { .. } | Block::Panels { .. } | Block::Rule => Element::Div,
        };
        d.canvas.enter(element);
    }
    let height = match block {
        Block::Paragraph(inlines) => paragraph(
            cx,
            d,
            opts,
            inlines,
            x,
            y,
            w,
            &Para {
                size: fs,
                color,
                bold: false,
            },
            (fs * 1.4).round() / fs,
        ),
        Block::Aligned(align, inlines) => aligned_paragraph(
            cx,
            d,
            opts,
            inlines,
            x,
            y,
            w,
            &Para {
                size: fs,
                color,
                bold: false,
            },
            (fs * 1.4).round() / fs,
            *align,
        ),
        Block::Definitions(items) => {
            layouts::definitions(cx, d, opts, items, rect_xywh(x, y, w, 0.0), color)
        }
        Block::Footnotes(items) => {
            d.kit.rect(cx, rect_xywh(x, y, w, 1.0), p.border, 0.0);
            opts.font_size = fs * 0.9;
            let h = list(
                cx,
                d,
                opts,
                Some(1),
                items,
                x,
                y + 10.0,
                w,
                color,
                depth,
                parent,
                true,
            );
            opts.font_size = fs;
            h + 10.0
        }
        Block::DisplayMath(math) => code_source(
            cx,
            d,
            opts,
            "math",
            math.body(),
            None,
            Some(&math.source),
            x,
            y,
            w,
        ),
        Block::Heading { level, inlines } => {
            let size = (fs * heading_scale(*level)).round();
            let color = if *level == 6 { p.muted } else { color };
            paragraph(
                cx,
                d,
                opts,
                inlines,
                x,
                y,
                w,
                &Para {
                    size,
                    color,
                    bold: true,
                },
                (fs * heading_scale(*level) * 1.3).round() / size,
            )
        }
        Block::Rule => {
            d.kit.rect(cx, rect_xywh(x, y + 8.0, w, 1.0), p.border, 0.0);
            d.canvas.add_rule();
            17.0
        }
        Block::Code { lang, text, diff } => {
            code_block(cx, d, opts, lang, text, diff.as_deref(), x, y, w)
        }
        Block::Quote(blocks) => {
            let inner_x = x + 23.0;
            let inner_w = (w - 35.0).max(1.0);
            let quote_color = with_alpha(p.foreground, p.foreground.w * 0.8);
            let body = |cx: &mut Cx2d, d: &mut Draw, opts: &mut MdOpts| {
                draw_blocks(
                    cx,
                    d,
                    opts,
                    blocks,
                    inner_x,
                    y + 12.0,
                    inner_w,
                    quote_color,
                    false,
                )
            };
            // Only paint needs a preliminary pass for the background. A
            // second dry pass at every nesting level grows exponentially.
            if d.dry() {
                body(cx, d, opts) + 24.0
            } else {
                let h = measured(cx, d, opts, body) + 24.0;
                d.kit.rect(cx, rect_xywh(x, y, w, h), p.surface1, 0.0);
                d.kit.rect(cx, rect_xywh(x, y, 3.0, h), p.surface2, 0.0);
                body(cx, d, opts);
                h
            }
        }
        Block::Section {
            kind,
            title,
            blocks,
        } => {
            // Localized headings and disclosure state are not source geometry.
            d.state.markdown_paragraphs.dynamic_height = true;
            layouts::section(cx, d, opts, *kind, title, blocks, x, y, w, color)
        }
        Block::Panels { kind, panels } => {
            d.state.markdown_paragraphs.dynamic_height = true;
            layouts::panels(cx, d, opts, *kind, panels, x, y, w, color)
        }
        Block::List { start, items } => list(
            cx, d, opts, *start, items, x, y, w, color, depth, parent, false,
        ),
        Block::Table {
            caption,
            columns,
            head_rows,
            rows,
        } => {
            let mut top = 0.0;
            if !caption.is_empty() {
                d.canvas.enter(Element::Caption);
                top = aligned_paragraph(
                    cx,
                    d,
                    opts,
                    caption,
                    x,
                    y,
                    w,
                    &Para {
                        size: fs,
                        color,
                        bold: false,
                    },
                    1.4,
                    Alignment::Center,
                ) + 6.0;
                d.canvas.leave();
            }
            top + table(
                cx,
                d,
                opts,
                *columns,
                *head_rows,
                rows,
                x,
                y + top,
                w,
                color,
            )
        }
    };
    d.canvas.leave();
    height
}

/// A measuring pass that leaves the find and key counters untouched.
pub fn measured<R>(
    cx: &mut Cx2d,
    d: &mut Draw,
    opts: &mut MdOpts,
    f: impl FnOnce(&mut Cx2d, &mut Draw, &mut MdOpts) -> R,
) -> R {
    let seen = opts.find.as_deref().map(|f| f.seen);
    let counter = opts.counter;
    let result = d.measure(|d| f(cx, d, opts));
    if let (Some(seen), Some(find)) = (seen, opts.find.as_deref_mut()) {
        find.seen = seen;
    }
    opts.counter = counter;
    result
}

struct Ordered {
    column: f64,
    extra: f64,
    labels: Vec<(String, f64)>,
}

#[allow(clippy::too_many_arguments)]
fn list(
    cx: &mut Cx2d,
    d: &mut Draw,
    opts: &mut MdOpts,
    start: Option<u64>,
    items: &[ListItem],
    x: f64,
    y: f64,
    w: f64,
    color: Vec4,
    depth: usize,
    parent: Option<f64>,
    footnotes: bool,
) -> f64 {
    let p = d.look.palette;
    let fs = opts.font_size;
    let line = (fs * 1.4).round();
    // OrderedListSpan: every ordered list reserves the "99." column, widened by
    // whole pixels when one of its numbers is wider.
    let key = items.as_ptr() as usize;
    let cache = &d.state.markdown_paragraphs;
    let saved = cache
        .nested
        .as_ref()
        .and_then(|n| n.lists.get(&key))
        .cloned();
    let mut recording = (items.len() >= MIN_ROWS && d.canvas.recording && !d.canvas.dry)
        .then(|| Series::new(items.len()));
    let measured = start.filter(|_| saved.is_none()).map(|first| {
        let column = d.kit.measure(cx, Font::Medium, fs, 1.4, "99.", None).x;
        let labels: Vec<(String, f64)> = (0..items.len() as u64)
            .map(|index| {
                let label = format!("{}.", first + index);
                let width = d.kit.measure(cx, Font::Medium, fs, 1.4, &label, None).x;
                (label, width)
            })
            .collect();
        let widest = labels
            .iter()
            .fold(column, |widest, (_, width)| widest.max(*width));
        Ordered {
            column,
            extra: (widest - column).ceil(),
            labels,
        }
    });
    let ordered = saved.as_ref().map_or(&measured, |s| &s.1);
    let rows = saved
        .as_ref()
        .map_or(0..items.len(), |s| s.0.visible(d, opts, y));
    let mut cursor = y + saved.as_ref().map_or(0.0, |s| s.0.top(rows.start));
    let first = rows.start;
    for index in rows {
        let item = &items[index];
        if index > first {
            cursor += 4.0;
        }
        if let Some(series) = &mut recording {
            series.record(cursor - y, y, d, opts);
        }
        let (kind, marker, extra) = match (item.task, ordered) {
            (Some(checked), _) => (Marker::Task(checked), 14.0, 0.0),
            (None, Some(list)) => (Marker::Ordered, list.column, list.extra),
            (None, None) => (Marker::Bullet, 3.0, 0.0),
        };
        let (anchor, column) = list_columns(parent, marker, extra);
        let center = cursor + line * 0.5;
        match kind {
            Marker::Ordered => {
                if let Some((label, width)) =
                    ordered.as_ref().and_then(|list| list.labels.get(index))
                {
                    d.kit.label(
                        cx,
                        Font::Medium,
                        fs,
                        1.4,
                        p.muted,
                        dvec2(x + anchor - width, cursor),
                        label,
                        None,
                    );
                }
            }
            Marker::Bullet => {
                // Centred 13px before the item text, like a disc marker hanging in its margin.
                let r = rect_xywh(x + column - 16.0, center - 3.0, 6.0, 6.0);
                match depth {
                    0 => d.kit.rect(cx, r, p.muted, 3.0),
                    1 => d.kit.bordered(cx, r, TRANSPARENT, 3.0, p.muted, 0.9),
                    _ => d.kit.rect(cx, r, p.muted, 0.0),
                }
            }
            Marker::Task(checked) => {
                let r = rect_xywh(x + anchor - 14.0, center - 7.0, 14.0, 14.0);
                if checked {
                    d.kit.rect(cx, r, p.accent, 3.0);
                    d.kit.icon(cx, "check", r, 11.0, p.on_tertiary);
                } else {
                    d.kit.bordered(cx, r, TRANSPARENT, 3.0, p.muted, 1.3);
                }
            }
        }
        // taskList.checkedTextColor: muted text for a checked item.
        let item_color = if kind == Marker::Task(true) {
            p.muted
        } else {
            color
        };
        d.canvas.enter(if footnotes {
            Element::Footnote(index + 1)
        } else {
            Element::Item(item.task, start.map(|n| n + index as u64))
        });
        let mut item_y = cursor;
        for (b, block) in item.blocks.iter().enumerate() {
            if b > 0 {
                item_y += 4.0;
            }
            item_y += draw_block(
                cx,
                d,
                opts,
                block,
                x + column,
                item_y,
                (w - column).max(1.0),
                item_color,
                depth + 1,
                Some(marker),
            );
        }
        d.canvas.leave();
        cursor = item_y.max(cursor + line);
    }
    if let Some(mut series) = recording {
        series.record(cursor - y, y, d, opts);
        d.state
            .markdown_paragraphs
            .nested
            .get_or_insert_with(Box::default)
            .lists
            .insert(key, Rc::new((series, measured)));
    }
    saved.map_or(cursor - y, |s| s.0.finish(d, opts))
}

/// Preparation can revisit a nested group containing several tables. Only
/// the first unfinished table admits work; earlier siblings need just their
/// dry height and source counter until the final frozen pass.
#[derive(Default)]
struct TablePreparation {
    completed: HashMap<usize, (f64, usize)>,
    progress: Option<TableProgress>,
}

#[derive(Default)]
struct TableProgress {
    wrapped: bool,
    row: usize,
    cell: usize,
    seen: usize,
    // Only layouts still waiting on the text worker need a second visit.
    waiting: std::collections::VecDeque<(usize, usize, usize)>,
    edges: Vec<f64>,
    row_heights: Vec<f64>,
    spans: Vec<(usize, usize, f64)>,
}

struct TableLayout {
    edges: Vec<f64>,
    scroll: Option<Rc<std::cell::Cell<f64>>>,
    row_heights: Vec<f64>,
    table_h: f64,
    total: f64,
    max_scroll: f64,
    seen: usize,
}

/// TableContainerView: bold header on surface2, 1px border with a 6px radius,
/// 12x8 cell padding, columns sized to content between 60 and 300 (plus
/// padding); body rows alternate surface0/surface1; wide tables scroll sideways.
#[allow(clippy::too_many_arguments)]
fn table_layout(
    cx: &mut Cx2d,
    d: &mut Draw,
    opts: &mut MdOpts,
    columns: usize,
    rows: &[Vec<TableCell>],
    w: f64,
    color: Vec4,
) -> Option<TableLayout> {
    let fs = opts.font_size;
    let height = (fs * 1.4).round() / fs;
    let cache = &mut d.state.markdown_paragraphs;
    let preparing = cache.snapshot.is_some() && !cache.frozen;
    let before = opts.find.as_ref().map_or(0, |find| find.seen);
    let mut progress = if preparing {
        cache
            .tables
            .as_mut()
            .and_then(|tables| tables.progress.take())
    } else {
        None
    }
    .unwrap_or_else(|| {
        let mut edges = vec![84.0; columns + 1];
        edges[0] = 0.0;
        TableProgress {
            edges,
            seen: before,
            ..Default::default()
        }
    });
    let complete = measured(cx, d, opts, |cx, d, opts| {
        let p = &mut progress;
        let mut retries = p.waiting.len();
        let mut advanced = false;
        loop {
            // Admit at least one cell on a late frame, but don't walk even
            // cached or empty cells past the deadline.
            if preparing && advanced {
                let cache = &mut d.state.markdown_paragraphs;
                if !cache.advance_available
                    || cache
                        .advance_deadline
                        .is_some_and(|end| Instant::now() >= end)
                {
                    return false;
                }
            }
            let retry = retries > 0;
            let (row, col, seen) = if retry {
                retries -= 1;
                p.waiting.pop_front().unwrap()
            } else if p.row == rows.len() {
                if !p.waiting.is_empty() {
                    return false;
                }
                if p.wrapped {
                    return true;
                }
                // Natural widths become fixed column edges for the wrapped pass.
                let natural: f64 = p.edges.iter().sum();
                let scale = if !d.look.mobile && natural > 0.0 && natural < w {
                    w / natural
                } else {
                    1.0
                };
                for i in 1..=columns {
                    p.edges[i] = p.edges[i - 1] + p.edges[i] * scale;
                }
                p.wrapped = true;
                p.row = 0;
                p.seen = before;
                p.row_heights.resize(rows.len(), (fs * 1.4).round() + 16.0);
                continue;
            } else if p.cell == rows[p.row].len() {
                p.row += 1;
                p.cell = 0;
                continue;
            } else {
                p.cell += 1;
                (p.row, p.cell - 1, p.seen)
            };
            advanced = true;
            if let Some(find) = opts.find.as_deref_mut() {
                find.seen = seen;
            }
            let cell = &rows[row][col];
            let para = Para {
                size: fs,
                color,
                bold: cell.header,
            };
            let start = cell.column;
            let end = start + cell.colspan;
            let width = if p.wrapped {
                p.edges[end] - p.edges[start] - 24.0
            } else {
                f64::INFINITY
            };
            let value = if contains_images(d, &cell.inlines) {
                if p.wrapped {
                    Some(
                        aligned_paragraph(
                            cx,
                            d,
                            opts,
                            &cell.inlines,
                            0.0,
                            0.0,
                            width,
                            &para,
                            height,
                            cell.align,
                        ) + 16.0,
                    )
                } else {
                    Some(324.0)
                }
            } else {
                let align = if p.wrapped {
                    cell.align
                } else {
                    Alignment::None
                };
                prepare_paragraph(cx, d, opts, &cell.inlines, width, &para, height, align).map(
                    |prepared| {
                        let size = laidout_size(&prepared.laidout);
                        if p.wrapped {
                            size.y + 16.0
                        } else {
                            size.x + 24.0
                        }
                    },
                )
            };
            if !retry {
                p.seen = opts.find.as_ref().map_or(0, |find| find.seen);
            }
            if preparing && std::mem::take(&mut d.state.markdown_paragraphs.pending) {
                p.waiting.push_back((row, col, seen));
                continue;
            }
            let Some(value) = value else { continue };
            if !p.wrapped {
                // A spanning title constrains the sum, not each individual column.
                if cell.colspan < columns || columns == 1 {
                    let share = (value / cell.colspan as f64).min(324.0);
                    for width in &mut p.edges[start + 1..=end] {
                        *width = width.max(share);
                    }
                }
            } else if cell.rowspan > 1 {
                p.spans.push((row, col, value));
            } else {
                p.row_heights[row] = p.row_heights[row].max(value);
            }
        }
    });
    if !complete {
        let cache = &mut d.state.markdown_paragraphs;
        cache.tables.get_or_insert_with(Box::default).progress = Some(progress);
        cache.pending = true;
        cache.advance_available = false;
        return None;
    }
    // Async completion order must not change the distribution of spanning rows.
    progress
        .spans
        .sort_unstable_by_key(|&(row, col, _)| (row, col));
    for (row, col, required) in progress.spans {
        let tracks = &mut progress.row_heights[row..row + rows[row][col].rowspan];
        let extra = required - tracks.iter().sum::<f64>();
        if extra > 0.0 {
            let share = extra / tracks.len() as f64;
            for track in tracks {
                *track += share;
            }
        }
    }
    let total = progress.edges[columns];
    let overflow = total - w;
    let max_scroll = if overflow < 0.5 { 0.0 } else { overflow };
    let scroll =
        (max_scroll > 0.0 && rows.len() >= MIN_ROWS && d.canvas.recording && !d.canvas.dry)
            .then(Rc::default);
    Some(TableLayout {
        edges: progress.edges,
        scroll,
        table_h: progress.row_heights.iter().sum(),
        row_heights: progress.row_heights,
        total,
        max_scroll,
        seen: progress.seen,
    })
}

#[allow(clippy::too_many_arguments)]
fn table(
    cx: &mut Cx2d,
    d: &mut Draw,
    opts: &mut MdOpts,
    columns: usize,
    head_rows: usize,
    rows: &[Vec<TableCell>],
    x: f64,
    y: f64,
    w: f64,
    color: Vec4,
) -> f64 {
    if columns == 0 {
        return 0.0;
    }
    let p = d.look.palette;
    let fs = opts.font_size;
    let height = (fs * 1.4).round() / fs;
    let key = opts.next_key("table");
    let id = rows.as_ptr() as usize;
    let cache = &mut d.state.markdown_paragraphs;
    let preparing = cache.snapshot.is_some() && !cache.frozen;
    if preparing {
        if cache.pending {
            cache.advance_available = false;
            return 0.0;
        }
        if let Some(&(height, seen)) = cache
            .tables
            .as_ref()
            .and_then(|tables| tables.completed.get(&id))
        {
            if let Some(find) = opts.find.as_deref_mut() {
                find.seen = seen;
            }
            return height;
        }
    }
    let saved = cache
        .nested
        .as_ref()
        .and_then(|n| n.tables.get(&id))
        .cloned();
    let measured = if saved.is_none() {
        table_layout(cx, d, opts, columns, rows, w, color)
    } else {
        None
    };
    let Some(layout) = measured.as_ref().or_else(|| saved.as_ref().map(|s| &s.1)) else {
        return 0.0;
    };
    let edges = &layout.edges;
    let row_heights = &layout.row_heights;
    let TableLayout {
        table_h,
        total,
        max_scroll,
        seen,
        ..
    } = *layout;
    d.state.extent_x.insert(key.clone(), max_scroll);
    let paint = !d.dry() || (d.canvas.recording && !d.canvas.dry);
    // A table wider than the column reserves the scroll bar's strip below it.
    let bar_h = if max_scroll > 0.0 {
        super::super::scrollbar::BAR
    } else {
        0.0
    };
    // The wrapped pass already visited every cell in paint order, including
    // image fallback text. Dry layout needs no third traversal or clip stack.
    if !paint {
        if let Some(find) = opts.find.as_deref_mut() {
            find.seen = seen;
        }
        if preparing {
            d.state
                .markdown_paragraphs
                .tables
                .get_or_insert_with(Box::default)
                .completed
                .insert(id, (table_h + bar_h, seen));
        }
        return table_h + bar_h;
    }
    let scroll = d
        .state
        .scroll_x
        .get(&key)
        .copied()
        .unwrap_or(0.0)
        .clamp(0.0, max_scroll);
    if let Some(offset) = &layout.scroll {
        offset.set(scroll);
        d.canvas.table_scroll = Some(offset.clone());
    }
    let clip = rect_xywh(x, y, w, table_h + bar_h);
    if !d.dry() {
        cx.begin_turtle(
            Walk {
                abs_pos: Some(clip.pos),
                margin: Margin::default(),
                width: Size::Fixed(w),
                height: Size::Fixed(clip.size.y),
            },
            Layout::default(),
        );
    }
    d.canvas.push_clip(clip);
    let tx = x - scroll;
    d.kit
        .rect(cx, rect_xywh(tx, y, total, table_h), p.surface0, 6.0);
    let mut recording = (rows.len() >= MIN_ROWS && d.canvas.recording && !d.canvas.dry)
        .then(|| Series::new(rows.len()));
    let visible = saved
        .as_ref()
        .map_or(0..rows.len(), |s| s.0.visible(d, opts, y));
    let mut cy = y + saved.as_ref().map_or(0.0, |s| s.0.top(visible.start));
    for r in visible {
        if let Some(series) = &mut recording {
            series.record(cy - y, y, d, opts);
        }
        if r == head_rows {
            d.canvas.enter(Element::Body);
        } else if r == 0 {
            d.canvas.enter(Element::Head);
        }
        d.canvas.enter(Element::Row);
        let rh = row_heights[r];
        let cells = &rows[r];
        if cells.is_empty() {
            // A row completely covered by rowspans still occupies a TSV line and a tr.
            d.canvas.add_empty_cell(dvec2(tx + 12.0, cy + 8.0));
        }
        let fill = if r < head_rows || cells.iter().any(|cell| cell.header) {
            p.surface2
        } else if (r - head_rows) % 2 == 1 {
            p.surface1
        } else {
            p.surface0
        };
        // Common Markdown rows use one fill. In a sparse row the gaps are
        // already painted by merged cells in previous rows.
        let full = cells.len() == columns;
        if full {
            let top = if r == 0 { 6.0 } else { 0.0 };
            let bottom = if r + 1 == rows.len() { 6.0 } else { 0.0 };
            d.kit.rect_full(
                cx,
                rect_xywh(tx, cy, total, rh),
                fill,
                vec4(top, top, bottom, bottom),
                TRANSPARENT,
                0.0,
            );
            if r > 0 {
                d.kit.rect(cx, rect_xywh(tx, cy, total, 1.0), p.border, 0.0);
            }
        }
        for cell in cells {
            let start = cell.column;
            let end = start + cell.colspan;
            let cell_x = tx + edges[start];
            let cell_w = edges[end] - edges[start];
            let cell_h = if cell.rowspan == 1 {
                rh
            } else {
                row_heights[r..r + cell.rowspan].iter().sum()
            };
            if !full || cell.rowspan > 1 {
                if let Some(series) = &mut recording {
                    series.extend_below(cell_h - rh);
                }
                let top = r == 0;
                let bottom = r + cell.rowspan == rows.len();
                let radius = |corner| if corner { 6.0 } else { 0.0 };
                d.kit.rect_full(
                    cx,
                    rect_xywh(cell_x, cy, cell_w, cell_h),
                    fill,
                    vec4(
                        radius(top && start == 0),
                        radius(top && end == columns),
                        radius(bottom && end == columns),
                        radius(bottom && start == 0),
                    ),
                    TRANSPARENT,
                    0.0,
                );
                if r > 0 {
                    d.kit
                        .rect(cx, rect_xywh(cell_x, cy, cell_w, 1.0), p.border, 0.0);
                }
                if end < columns {
                    d.kit.rect(
                        cx,
                        rect_xywh(cell_x + cell_w, cy, 1.0, cell_h),
                        p.border,
                        0.0,
                    );
                }
            }
            if start > 0 {
                d.kit
                    .rect(cx, rect_xywh(cell_x, cy, 1.0, cell_h), p.border, 0.0);
            }
            d.canvas.enter(cell.element());
            let first = d.canvas.run_index();
            aligned_paragraph(
                cx,
                d,
                opts,
                &cell.inlines,
                cell_x + 12.0,
                cy + 8.0,
                cell_w - 24.0,
                &Para {
                    size: fs,
                    color,
                    bold: cell.header,
                },
                height,
                cell.align,
            );
            if first == d.canvas.run_index() {
                d.canvas.add_empty_cell(dvec2(cell_x + 12.0, cy + 8.0));
            }
            d.canvas.leave();
        }
        d.canvas.leave();
        if r + 1 == head_rows || r + 1 == rows.len() {
            d.canvas.leave();
        }
        cy += rh;
    }
    d.canvas.table_scroll = None;
    if let Some(saved) = &saved {
        saved.0.finish(d, opts);
    } else if let (Some(mut series), Some(measured)) = (recording, measured) {
        series.record(table_h, y, d, opts);
        d.state
            .markdown_paragraphs
            .nested
            .get_or_insert_with(Box::default)
            .tables
            .insert(id, Rc::new((series, measured)));
    }
    d.kit.bordered(
        cx,
        rect_xywh(tx, y, total, table_h),
        TRANSPARENT,
        6.0,
        p.border,
        1.0,
    );
    d.canvas.pop_clip();
    if d.dry() {
        return table_h + bar_h;
    }
    cx.end_turtle();
    if max_scroll > 0.0 {
        d.canvas.add_hit(clip, HitTarget::ScrollX(key.clone()));
    }
    super::super::scrollbar::draw(
        cx,
        d,
        clip,
        Some(p.surface0),
        Some(super::super::scrollbar::Axis {
            key: &key,
            offset: scroll,
            max: max_scroll,
        }),
        None,
    );
    table_h + bar_h
}

/// Syntax spans over the original code bytes.
pub fn code_spans(
    code: &str,
    colors: Option<&highlight::Colored>,
    fg: Vec4,
    size: f64,
) -> Vec<RichSpan> {
    let mut spans = Vec::new();
    match colors {
        Some(colors) => {
            let mut offset = 0;
            for (range, color) in colors.iter() {
                if range.start > offset {
                    spans.push(RichSpan {
                        len: range.start - offset,
                        font: Font::Mono,
                        size_px: size,
                        color: fg,
                    });
                }
                if range.end > range.start {
                    spans.push(RichSpan {
                        len: range.end - range.start,
                        font: Font::Mono,
                        size_px: size,
                        color: color.unwrap_or(fg),
                    });
                }
                offset = range.end;
            }
            if offset < code.len() {
                spans.push(RichSpan {
                    len: code.len() - offset,
                    font: Font::Mono,
                    size_px: size,
                    color: fg,
                });
            }
        }
        None => spans.push(RichSpan {
            len: code.len(),
            font: Font::Mono,
            size_px: size,
            color: fg,
        }),
    }
    spans
}

#[allow(clippy::too_many_arguments)]
fn code_block(
    cx: &mut Cx2d,
    d: &mut Draw,
    opts: &mut MdOpts,
    lang: &str,
    text: &str,
    diff: Option<&Diff>,
    x: f64,
    y: f64,
    w: f64,
) -> f64 {
    if lang.trim().eq_ignore_ascii_case("mermaid") {
        d.state.markdown_paragraphs.dynamic_height = true;
        d.state.markdown_paragraphs.diagram = true;
        let diagram = super::super::mermaid::draw(cx, d, opts, text, x, y, w);
        if diagram.show_source {
            return diagram.height
                + code_source(
                    cx,
                    d,
                    opts,
                    lang,
                    text,
                    None,
                    None,
                    x,
                    y + diagram.height,
                    w,
                );
        }
        // Toggling source must not change keys of later code blocks or tables.
        opts.counter += 1;
        return diagram.height;
    }
    code_source(cx, d, opts, lang, text, diff, None, x, y, w)
}

#[allow(clippy::too_many_arguments)]
fn code_source(
    cx: &mut Cx2d,
    d: &mut Draw,
    opts: &mut MdOpts,
    lang: &str,
    text: &str,
    diff: Option<&Diff>,
    delimited: Option<&Arc<str>>,
    x: f64,
    y: f64,
    w: f64,
) -> f64 {
    let p = d.look.palette;
    let code_size = d.look.code();
    let key = opts.next_key("code");
    let mobile = d.look.mobile;
    let line_height = if mobile {
        (d.look.content() * 1.4).round() / code_size
    } else {
        (code_size * 1.45).round() / code_size
    };
    let layout_width = if mobile {
        f64::INFINITY
    } else if diff.is_some() {
        (w - 26.0).max(1.0)
    } else {
        (w - 24.0).max(1.0)
    };
    let semantic = d
        .state
        .markdown_paragraphs
        .snapshot
        .as_ref()
        .and_then(|snapshot| snapshot.codes.get(&(text.as_ptr() as usize)))
        .cloned();
    let (laid, found, copy_text) = if let Some(semantic) = semantic {
        let cache_key = LayoutCacheKey::Document(
            text.as_ptr() as usize,
            layout_width.to_bits(),
            line_height.to_bits(),
            false,
            Alignment::None as u8,
        );
        // Admission waits for syntax colors. Once admitted, the pending
        // paragraph owns them through every mapping and hydration pass.
        let cache = &d.state.markdown_paragraphs;
        let admitted = cache.frozen || cache.entries.borrow().contains_key(&cache_key);
        let colors = if admitted || lang == "math" {
            None
        } else {
            let owner = d.result_owner(cx);
            let request = d.state.fence_highlights.entry(key.clone()).or_default();
            let colors =
                highlight::fence(request, owner, text, lang, opts.syntax_theme, d.look.dark());
            if request.is_pending() {
                find_in_matches(opts, &semantic.find_matches);
                d.state.markdown_paragraphs.pending = true;
                return 0.0;
            }
            colors
        };
        let Some(prepared) = prepare_semantic(
            cx,
            d,
            opts,
            cache_key,
            semantic,
            layout_width,
            &Para {
                size: code_size,
                color: p.foreground,
                bold: false,
            },
            line_height,
            Alignment::None,
            colors,
        ) else {
            return 0.0;
        };
        let copy = Substr::from(prepared.rich.text.clone()).substr(..prepared.rich.copy_end);
        (prepared.laidout.clone(), prepared.found, copy)
    } else {
        let colors = if lang == "math" {
            None
        } else {
            let owner = d.result_owner(cx);
            let request = d.state.fence_highlights.entry(key.clone()).or_default();
            highlight::fence(request, owner, text, lang, opts.syntax_theme, d.look.dark())
        };
        let mut spans = code_spans(text, colors.as_ref(), p.foreground, code_size);
        let matches: Vec<_> = opts
            .find
            .as_ref()
            .map(|find| {
                find.pattern
                    .find_iter(text)
                    .map(|m| (m.start(), m.end()))
                    .collect()
            })
            .unwrap_or_default();
        let found = find_in_matches(opts, &matches);
        if let Some((s, e)) = found {
            recolor_spans(&mut spans, s, e, p.surface0);
        }
        let laid = d.kit.layout_rich(
            cx,
            text,
            &spans,
            layout_width.is_finite().then_some(layout_width),
            line_height,
        );
        let copy = laid.text.clone();
        (laid, found, copy)
    };
    if mobile || diff.is_some() || lang == "math" {
        // CodeBlockContainerView: bordered header (language, copy), divider,
        // horizontally scrolling non-wrapping pane at the paragraph line height.
        let inset = 13.0;
        let label = code_size * 0.85;
        let header = inset + (label * 1.171875).ceil();
        let divider = header + inset / 2.0 - 1.5;
        let size = laidout_size(&laid);
        let pane_w = (w - 2.0).max(1.0);
        let max_scroll = (size.x + 2.0 * (inset - 1.0) - pane_w).max(0.0);
        // A pane that scrolls sideways keeps the scroll bar's strip below its last line.
        let bar_h = if max_scroll > 0.0 {
            super::super::scrollbar::BAR
        } else {
            0.0
        };
        let pane_top = y + divider + 1.0 + (header + inset - 1.0 - divider - 1.0);
        let h = (pane_top - y) + size.y + inset.max(bar_h);
        if d.dry() && (!d.canvas.recording || d.canvas.dry) {
            return h;
        }
        let pane = rect_xywh(x + 1.0, y + divider + 1.0, pane_w, h - divider - 2.0);
        let scroll = d
            .state
            .scroll_x
            .get(&key)
            .copied()
            .unwrap_or(0.0)
            .clamp(0.0, max_scroll);
        let origin = dvec2(x + inset - 1.0 - scroll, pane_top);
        if d.dry() {
            d.canvas.push_clip(pane);
            paint_find(cx, d, &laid, origin, found);
            d.canvas.add_run(laid, origin, Some('\n'));
            d.canvas.pop_clip();
            return h;
        }
        d.kit
            .bordered(cx, rect_xywh(x, y, w, h), p.surface2, 8.0, p.border, 1.0);
        let secondary = with_alpha(p.foreground, 0x99 as f32 / 255.0);
        let path = diff.and_then(|diff| diff.files[0].as_deref());
        let language = if lang == "math" {
            std::borrow::Cow::Borrowed(lang)
        } else {
            std::borrow::Cow::Owned(highlight::display_language_name(lang))
        };
        let width = (w - 2.0 * inset - header).max(1.0);
        d.kit.label_line(
            cx,
            Font::Medium,
            label,
            1.171875,
            if path.is_some() {
                p.accent_bright
            } else {
                secondary
            },
            dvec2(x + inset - 1.0, y + (divider - label * 1.17) * 0.5),
            path.unwrap_or(&language),
            width,
        );
        if let Some(path) = path {
            layouts::file_hit(d, rect_xywh(x + inset - 1.0, y, width, divider), path);
        }
        let copy = rect_xywh(x + w - inset + 1.0 - header, y, header, divider);
        d.copy_icon(cx, &key, copy, (code_size * 1.08).ceil(), secondary);
        d.canvas.add_hit(
            copy,
            HitTarget::Copy {
                key: key.clone(),
                text: delimited.map_or(copy_text, |source| Substr::from(source.clone())),
            },
        );
        d.kit.rect(
            cx,
            rect_xywh(x + 1.0, y + divider, w - 2.0, 1.0),
            with_alpha(p.foreground, 0x33 as f32 / 255.0),
            0.0,
        );
        d.state.extent_x.insert(key.clone(), max_scroll);
        cx.begin_turtle(
            Walk {
                abs_pos: Some(pane.pos),
                margin: Margin::default(),
                width: Size::Fixed(pane.size.x),
                height: Size::Fixed(pane.size.y),
            },
            Layout::default(),
        );
        d.canvas.push_clip(pane);
        if let Some(diff) = diff {
            layouts::diff_rows(cx, d, diff, &laid, origin, pane);
        }
        paint_find(cx, d, &laid, origin, found);
        d.kit.draw_rich(cx, origin, &laid);
        d.canvas.add_run(laid, origin, Some('\n'));
        d.canvas.pop_clip();
        cx.end_turtle();
        if max_scroll > 0.0 {
            d.canvas.add_hit(pane, HitTarget::ScrollX(key.clone()));
        }
        super::super::scrollbar::draw(
            cx,
            d,
            pane,
            Some(p.surface2),
            Some(super::super::scrollbar::Axis {
                key: &key,
                offset: scroll,
                max: max_scroll,
            }),
            None,
        );
        return h;
    }
    // components/highlighted-code-block.tsx: surface2, 8px radius, 12 padding,
    // wrapped at 1.45 line height, copy glyph 8px from the top-right corner.
    let size = laidout_size(&laid);
    let h = size.y.max((code_size * 1.45).round()) + 24.0;
    let origin = dvec2(x + 12.0, y + 12.0);
    if d.dry() {
        if d.canvas.recording && !d.canvas.dry {
            paint_find(cx, d, &laid, origin, found);
            d.canvas.add_run(laid, origin, Some('\n'));
        }
        return h;
    }
    d.kit.rect(cx, rect_xywh(x, y, w, h), p.surface2, 8.0);
    paint_find(cx, d, &laid, origin, found);
    d.kit.draw_rich(cx, origin, &laid);
    d.canvas.add_run(laid, origin, Some('\n'));
    // Touch layouts cannot hover to reveal it.
    let visible = d.look.compact || d.look.mobile || d.state.hovered;
    let copy = rect_xywh(x + w - 30.0, y + 8.0, 22.0, 22.0);
    if visible {
        let hovered = d.state.hover_hit.as_deref() == Some(key.as_str());
        d.copy_icon(
            cx,
            &key,
            copy,
            14.0,
            if hovered { p.foreground } else { p.muted },
        );
        d.canvas.add_hit(
            copy,
            HitTarget::Copy {
                key,
                text: copy_text,
            },
        );
    }
    h
}

fn paint_find(
    cx: &mut Cx2d,
    d: &mut Draw,
    laid: &LaidoutText,
    origin: DVec2,
    found: Option<(usize, usize)>,
) {
    let Some((s, e)) = found else { return };
    let location = laid.cursor_to_position(Cursor {
        index: s,
        prefer_next_row: true,
    });
    if let Some(row) = laid.rows.get(location.row_index) {
        d.state
            .find_y
            .get_or_insert(origin.y + (row.origin_in_lpxs.y - row.ascender_in_lpxs) as f64);
    }
    if d.dry() {
        return;
    }
    for r in range_rects_visible(laid, s, e, origin, d.kit.viewport) {
        d.kit
            .rect(cx, r.translate(origin), d.look.palette.warning, 2.0);
    }
}

#[cfg(test)]
mod list_column_tests {
    use super::list_columns;

    // Marker column widths: bullet radius, task box, and a "99." number column.
    const KINDS: [f64; 3] = [3.0, 14.0, 16.7];

    #[test]
    fn every_nesting_keeps_the_marker_left_of_the_item_text() {
        for marker in KINDS {
            let (anchor, text) = list_columns(None, marker, 0.0);
            // A root item's text is indented like a nested one, and its marker stays
            // inside the paragraph.
            assert_eq!(text, 20.0f64.max((marker + 7.0).floor()));
            assert_eq!(text - anchor, (marker + 7.0).floor() - marker);
            assert!(anchor - marker >= 0.0);
            for parent in KINDS {
                let (anchor, text) = list_columns(Some(parent), marker, 0.0);
                // A bullet is centred on its column edge, so its 3px radius hangs into the gap.
                assert!(
                    anchor + 3.0 < text,
                    "{marker} under {parent}: marker {anchor}, text {text}"
                );
                assert!(
                    text - anchor <= 7.0,
                    "{marker} under {parent}: gap {}",
                    text - anchor
                );
            }
        }
    }

    #[test]
    fn same_kind_nesting_indents_by_twenty() {
        for marker in KINDS {
            let (root_anchor, root_text) = list_columns(None, marker, 0.0);
            let (anchor, text) = list_columns(Some(marker), marker, 0.0);
            assert_eq!(text, 20.0);
            assert!(((text - anchor) - (root_text - root_anchor)).abs() < 1e-9);
        }
    }

    #[test]
    fn numbers_wider_than_the_default_column_stay_inside_it() {
        let (column, widest) = (16.7_f64, 24.3_f64);
        let extra = (widest - column).ceil();
        for parent in [None, Some(3.0), Some(column)] {
            let (anchor, text) = list_columns(parent, column, extra);
            let (plain_anchor, plain_text) = list_columns(parent, column, 0.0);
            assert!(
                anchor - widest >= plain_anchor - column,
                "the number starts inside its column"
            );
            assert!(((text - anchor) - (plain_text - plain_anchor)).abs() < 1e-9);
        }
    }
}

#[cfg(test)]
mod preparation_pass_tests {
    use super::{HistoryInlineBudget, INTERACTIVE_SOURCE_BYTES, PREPARATION_PASS, ParagraphCache};
    use std::time::{Duration, Instant};

    fn pass(start: Instant) -> ParagraphCache {
        ParagraphCache {
            advance_available: true,
            advance_deadline: Some(start + PREPARATION_PASS),
            ..Default::default()
        }
    }

    #[test]
    fn history_inline_allowance_is_shared_by_rows_until_the_next_draw() {
        let start = Instant::now();
        let mut budget = HistoryInlineBudget::default();
        budget.begin(7, start);
        let row = INTERACTIVE_SOURCE_BYTES / 2;
        assert!(budget.admit_parse(row, start));
        assert!(budget.can_layout(row, start));
        budget.take_layout(row);

        budget.begin(7, start);
        assert!(budget.admit_parse(row, start));
        assert!(budget.can_layout(row, start));
        budget.take_layout(row);
        assert!(!budget.admit_parse(1, start));
        assert!(!budget.can_layout(1, start));

        let next = start + PREPARATION_PASS;
        budget.begin(8, next);
        assert!(budget.admit_parse(row, next));
        assert!(budget.can_layout(row, next));
        budget.begin(8, next + PREPARATION_PASS);
        assert!(!budget.admit_parse(row, next + PREPARATION_PASS));
        assert!(!budget.can_layout(row, next + PREPARATION_PASS));
    }

    #[test]
    fn one_pass_admits_every_paragraph_inside_its_allowance() {
        let start = Instant::now();
        let mut cache = pass(start);
        // A complete long message: every paragraph is requested by this pass,
        // not one paragraph for each frame.
        assert!((0..500).all(|_| cache.take_advance(start + Duration::from_millis(1))));
        // The paragraph that crosses the deadline is the last one of the pass.
        assert!(cache.take_advance(start + PREPARATION_PASS));
        assert!(!cache.take_advance(start + PREPARATION_PASS));
    }

    #[test]
    fn a_late_pass_still_advances_one_paragraph() {
        let start = Instant::now();
        let mut cache = pass(start);
        let late = start + Duration::from_secs(1);
        assert!(cache.take_advance(late));
        assert!(!cache.take_advance(late));
    }

    #[test]
    fn the_published_snapshot_admits_no_advance() {
        let mut cache = ParagraphCache::default();
        assert!(!cache.take_advance(Instant::now()));
    }
}

#[cfg(test)]
pub(in crate::features::timeline) mod font_epoch_tests {
    use super::*;

    #[cfg(target_os = "linux")]
    pub(in crate::features::timeline) fn with_native_draw(
        f: impl FnOnce(&mut Cx2d, &mut Draw, &mut MdOpts),
    ) {
        use crate::features::timeline::paint::RowState;

        let mut cx = Cx::new(Box::new(|_, _| {}));
        ChatKit::register_main_module(&mut cx);
        crate::app::live_design(&mut cx);
        cx.live_expand();
        cx.live_scan_dependencies();
        cx.native_load_dependencies();
        let mut kit = ChatKit::new_local(&mut cx);
        let pass = Pass::new(&mut cx);
        pass.set_size(&mut cx, dvec2(720.0, 400.0));
        let mut root = DrawList2d::new(&mut cx);
        let event = DrawEvent::default();
        let mut draw = CxDraw::new(&mut cx, &event);
        draw.begin_pass(&pass, Some(1.0));
        root.begin_always(&mut draw);
        let mut draw = Cx2d::new(&mut draw);
        draw.begin_pass_sized_turtle(Layout::default());
        let mut state = RowState::default();
        let mut canvas = Canvas::default();
        let mut d = Draw {
            kit: &mut kit,
            canvas: &mut canvas,
            state: &mut state,
            look: Look {
                palette: crate::theme::current_palette(),
                typo: crate::theme::current_typography(),
                compact: false,
                mobile: false,
                list_inset: 16.0,
                syntax: psess_highlight::SyntaxThemeId::One,
            },
            now: 0.0,
            area: Area::Empty,
            owner: None,
            animating: false,
            indicators: None,
        };
        let mut opts = MdOpts {
            font_size: 14.0,
            key: "resize",
            find: None,
            core: None,
            host_id: "test",
            workspace_root: None,
            syntax_theme: "one",
            counter: 0,
        };
        f(&mut draw, &mut d, &mut opts);
        draw.end_pass_sized_turtle();
        root.end(&mut draw);
        draw.end_pass(&pass);
    }

    #[test]
    fn code_find_recolors_across_syntax_boundaries_without_losing_source_bytes() {
        let fg = vec4(1.0, 0.0, 0.0, 1.0);
        let syntax = vec4(0.0, 1.0, 0.0, 1.0);
        let found = vec4(0.0, 0.0, 1.0, 1.0);
        let text = "ab한글cd";
        let colors = Rc::new(vec![(2..8, Some(syntax))]);
        let mut spans = code_spans(text, Some(&colors), fg, 14.0);
        recolor_spans(&mut spans, 1, 9, found);
        let mut offset = 0;
        let fragments: Vec<_> = spans
            .iter()
            .map(|span| {
                let start = offset;
                offset += span.len;
                (&text[start..offset], span.color)
            })
            .collect();
        assert_eq!(
            fragments,
            [
                ("a", fg),
                ("b", found),
                ("한글", found),
                ("c", found),
                ("d", fg)
            ]
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn decorated_scripts_follow_their_shifted_glyphs() {
        use crate::features::timeline::markdown::{model, worker};
        with_native_draw(|cx, d, opts| {
            let blocks = model::parse("<u><s>x<sup>2</sup><sub>2</sub></s></u>", None, false);
            let Block::Paragraph(items) = &blocks[0] else {
                panic!("paragraph")
            };
            let para = Para {
                size: 16.0,
                color: d.look.palette.foreground,
                bold: false,
            };
            let rich = prepare_legacy(
                cx,
                d,
                opts,
                worker::flatten(items),
                &para,
                320.0,
                1.4,
                Alignment::None,
            );
            let laid = &rich.laidout;
            let first = &laid.rows[0];
            let top = (first.origin_in_lpxs.y - first.ascender_in_lpxs) as f64;
            let (normal, normal_u) = decoration_lines(laid, top, 0);
            let (raised, raised_u) = decoration_lines(laid, top, 1);
            let (lowered, lowered_u) = decoration_lines(laid, top, 2);
            assert!(raised < normal && normal < lowered);
            assert!(raised_u < normal_u && normal_u < lowered_u);
        });
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn scripts_use_distinct_baselines_even_with_the_same_text_and_font_size() {
        use crate::features::timeline::markdown::{model, worker};
        with_native_draw(|cx, d, opts| {
            let para = Para {
                size: 16.0,
                color: d.look.palette.foreground,
                bold: false,
            };
            // Both inputs shape to the same bytes. The layout cache must
            // still distinguish the opposite baseline shifts.
            for (source, above) in [("x^2^", true), ("x~2~", false)] {
                let blocks = model::parse(source, None, false);
                let Block::Paragraph(items) = &blocks[0] else {
                    panic!("paragraph")
                };
                let rich = prepare_legacy(
                    cx,
                    d,
                    opts,
                    worker::flatten(items),
                    &para,
                    320.0,
                    1.4,
                    Alignment::None,
                );
                let glyphs = &rich.laidout.rows[0].glyphs;
                assert!(glyphs[1].font_size_in_lpxs < glyphs[0].font_size_in_lpxs);
                let delta = glyphs[1].origin_in_lpxs.y - glyphs[0].origin_in_lpxs.y;
                assert!(if above { delta < 0.0 } else { delta > 0.0 });
            }
        });
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn scrolled_code_culls_to_inner_clip_and_preserves_scaled_layout() {
        with_native_draw(|draw, d, _| {
            let text = "A한".repeat(1024);
            let laid = d.kit.layout(draw, Font::Mono, 14.0, 1.2, &text, None, 0.0);
            let clip = rect_xywh(90.0, 42.0, 80.0, 50.0);
            let origin = dvec2(-1500.0, clip.pos.y);
            d.kit.text_mono.font_scale = 1.5;
            // Detached tool sheets and final-position timeline rows.
            for viewport in [None, Some(rect_xywh(0.0, 0.0, 720.0, 400.0))] {
                d.kit.viewport = viewport;
                draw.begin_turtle(Walk::abs_rect(clip), Layout::default());
                d.kit
                    .draw_laidout(draw, Font::Mono, d.look.palette.foreground, origin, &laid);
                draw.end_turtle();
                let drawer = &d.kit.text_mono;
                let glyphs: usize = drawer
                    .draw_areas()
                    .map(|area| match area {
                        Area::Instance(i) => i.instance_count,
                        _ => 0,
                    })
                    .sum();
                assert!((1..24).contains(&glyphs), "{glyphs}");
                let bounds = drawer.area().rect(draw);
                assert_eq!(bounds.pos, origin);
                assert_eq!(bounds.size.x, (laid.size_in_lpxs.width * 1.5) as f64);
            }
        });
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn aligned_html_places_each_line_relative_to_the_paragraph_width() {
        use crate::features::timeline::markdown;
        with_native_draw(|draw, d, opts| {
            let source =
                "<p align='right'>longer text<br>x</p><p align='center'>longer text<br>x</p>";
            d.canvas.begin(DVec2::default());
            markdown::draw(draw, d, opts, source, 0.0, 0.0, 400.0, false, false);
            for (i, factor) in [1.0, 0.5].into_iter().enumerate() {
                let run = &d.canvas.runs[i];
                let rows = &run.laidout.rows;
                assert_eq!(rows.len(), 2);
                for row in rows {
                    assert!(
                        (row.origin_in_lpxs.x - (400.0 - row.width_in_lpxs) * factor).abs() < 0.1
                    );
                }
                let end = &rows[1];
                let click = run.origin
                    + dvec2(
                        (end.origin_in_lpxs.x + end.width_in_lpxs) as f64,
                        end.origin_in_lpxs.y as f64,
                    );
                assert_eq!(d.canvas.offset_at(click), Some(run.offset + run.len));
            }
        });
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn selection_preserves_captions_covered_rows_and_display_math_boundaries() {
        use crate::features::timeline::markdown;
        with_native_draw(|draw, d, opts| {
            let source = "<table><caption>Title</caption><tr><td rowspan='3'>A</td></tr><tr></tr><tr></tr><tr><td>---</td></tr></table>\n\n$$\nx\n$$\n\nNext";
            d.canvas.begin(DVec2::default());
            markdown::draw(draw, d, opts, source, 0.0, 0.0, 400.0, false, false);
            d.canvas.selection = Some((0, d.canvas.source_len()));
            let html = d.canvas.selected_html().unwrap();
            assert_eq!(html, markdown::copy::document(source, None));
            assert!(html.contains("<caption>Title</caption><tbody>"), "{html}");
            assert!(html.contains("<tr></tr><tr></tr>"), "{html}");
            assert!(
                html.contains("<pre><code class=\"language-math\">\nx\n</code></pre><p>Next</p>"),
                "{html}"
            );
            assert_eq!(
                d.canvas.selected_text().unwrap(),
                "Title\nA\n\n\n---\n$$\nx\n$$\nNext"
            );
            assert!(d.canvas.hits.iter().any(|(_, hit)| matches!(hit,
                HitTarget::Copy { text, .. } if &**text == "$$\nx\n$$")));
        });
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn copied_blocks_keep_merged_cell_positions_math_and_note_targets() {
        use crate::features::timeline::markdown;
        with_native_draw(|draw, d, opts| {
            let source = "<table><tr><td rowspan='2' colspan='2'>A</td><td>B</td></tr><tr><td>C</td></tr></table>\n\nTerm\n: detail[^x]\n\n$$a < b$$\n\n[^x]: note";
            d.canvas.begin(DVec2::default());
            markdown::draw(draw, d, opts, source, 0.0, 0.0, 400.0, false, false);
            d.canvas.selection = Some((0, d.canvas.source_len()));
            let html = d.canvas.selected_html().unwrap();
            assert_eq!(html, markdown::copy::document(source, None));
            assert_eq!(
                d.canvas.selected_text().unwrap(),
                "A\t\tB\n\t\tC\nTerm\ndetail1\n$$a < b$$\nnote"
            );
            assert!(d.canvas.hits.iter().any(|(_, hit)| matches!(hit,
                HitTarget::Copy { text, .. } if &**text == "$$a < b$$")));
        });
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn copy_preserves_empty_rows_ordinals_and_only_crossed_rules() {
        use crate::features::timeline::markdown;
        with_native_draw(|draw, d, opts| {
            d.canvas.begin(DVec2::default());
            markdown::draw(
                draw,
                d,
                opts,
                "| |\n| --- |\n| one |\n| |\n| |\n| two |\n| |",
                0.0,
                0.0,
                400.0,
                false,
                false,
            );
            let end = d.canvas.source_len();
            d.canvas.selection = Some((0, end));
            assert_eq!(d.canvas.selected_text().unwrap(), "\none\n\n\ntwo\n");
            assert_eq!(d.canvas.caret_rect(0, true), d.canvas.caret_rect(1, true));
            assert_eq!(
                d.canvas.caret_rect(end, false),
                d.canvas.caret_rect(end - 1, false)
            );
            assert!(
                d.canvas.caret_rect(0, true).is_some() && d.canvas.caret_rect(end, false).is_some()
            );

            d.canvas.begin(DVec2::default());
            markdown::draw(
                draw,
                d,
                opts,
                "---\n\n3. first\n4. second\n\n---",
                0.0,
                0.0,
                400.0,
                false,
                false,
            );
            let end = d.canvas.source_len();
            d.canvas.selection = Some((0, 3));
            assert!(!d.canvas.selected_html().unwrap().contains("<hr>"));
            d.canvas.selection = Some((6, end));
            let html = d.canvas.selected_html().unwrap();
            assert!(
                html.contains("<li value=\"4\"><p>second</p>") && !html.contains("<hr>"),
                "{html}"
            );
            d.canvas.selection = Some((0, end));
            assert_eq!(d.canvas.selected_html().unwrap().matches("<hr>").count(), 2);
        });
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn copied_ranges_clip_styles_skip_chip_padding_and_keep_table_ancestors() {
        use crate::features::timeline::markdown;
        with_native_draw(|draw, d, opts| {
            let source = "## Heading\n\n- **bold** and `code` [one](one.md)[two](two.md)\n\n| Name | Count |\n| --- | ---: |\n| alpha | 12 |\n| beta | 34 |\n| | 56 |";
            d.canvas.begin(DVec2::default());
            markdown::draw(draw, d, opts, source, 0.0, 0.0, 400.0, false, false);
            d.canvas.selection = Some((0, d.canvas.source_len()));
            assert_eq!(
                d.canvas.selected_text().unwrap(),
                "Heading\nbold and code onetwo\nName\tCount\nalpha\t12\nbeta\t34\n\t56"
            );
            let html = d.canvas.selected_html().unwrap();
            assert!(
                html.starts_with("<h2>Heading</h2><ul><li><p><strong>bold</strong> and <code "),
                "{html}"
            );
            assert!(
                html.contains(">code</code> <a href=\"one.md\">one</a><a href=\"two.md\">two</a>")
            );
            assert!(!html.contains(CHIP_PADDING));
            let list = d.canvas.runs[1].offset;
            d.canvas.selection = Some((list + 8, list + 1));
            assert_eq!(
                d.canvas.selected_html().unwrap(),
                "<ul><li><p><strong>old</strong> and</p></li></ul>"
            );
            let alpha = d.canvas.runs[4].offset;
            d.canvas.selection = Some((alpha + 2, alpha + "alpha\t1".len()));
            let event = TextClipboardEvent::default();
            d.canvas.copy_selection(&event).unwrap();
            assert_eq!(event.response.take().as_deref(), Some("pha\t1"));
            let html = event.html_response.take().unwrap();
            assert!(
                html.starts_with("<table style=\"border-collapse:collapse\"><tbody><tr><td "),
                "{html}"
            );
            assert!(html.contains(">pha</td><td "));
            assert!(html.ends_with("text-align:right\">1</td></tr></tbody></table>"));
        });
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn rich_reply_controls_reflow_preserve_copy_and_survive_eviction() {
        use crate::features::timeline::markdown;

        with_native_draw(|draw, d, opts| {
            let source = "::::tabs\n:::tab Rust\nfirst\n:::\n:::tab 한국어\n:::details More evidence\nsrc/lib.rs:42\n:::\n:::\n::::\n\n:::card A\nOne\n:::\n:::card B\nTwo\n:::";
            let mut paint = |d: &mut Draw, width| {
                opts.counter = 0;
                d.canvas.begin(dvec2(0.0, 0.0));
                let height = markdown::draw(draw, d, opts, source, 0.0, 0.0, width, true, false);
                d.canvas.selection = Some((0, d.canvas.source_len()));
                (height, d.canvas.selected_text().unwrap())
            };
            let (_, first) = paint(d, 205.0);
            assert!(first.contains("first") && !first.contains("More evidence"));
            let html = d.canvas.selected_html().unwrap();
            assert!(html.contains("<strong>Rust</strong>") && html.contains("<p>first</p>"));
            assert!(!html.contains("More evidence") && !html.contains("src/lib"));
            let (rect, key) = d
                .canvas
                .hits
                .iter()
                .find_map(|(r, hit)| match hit {
                    HitTarget::MarkdownTab { key, index: 1 } => Some((*r, key.clone())),
                    _ => None,
                })
                .unwrap();
            assert!(rect.pos.x >= 0.0 && rect.pos.x + rect.size.x <= 205.0 && rect.size.y >= 40.0);
            d.state.select_markdown_tab(&key, 1);
            let (_, folded) = paint(d, 205.0);
            assert!(folded.contains("More evidence") && !folded.contains("src/lib"));
            let html = d.canvas.selected_html().unwrap();
            assert!(html.contains("<strong>More evidence</strong>"));
            assert!(!html.contains("<p>first</p>") && !html.contains("src/lib"));
            let toggle = d
                .canvas
                .hits
                .iter()
                .find_map(|(_, hit)| match hit {
                    HitTarget::Toggle(key) => Some(key.clone()),
                    _ => None,
                })
                .unwrap();
            d.state.toggle(&toggle);
            let (narrow, expanded) = paint(d, 205.0);
            assert!(expanded.contains("src/lib.rs:42") && !expanded.contains("first"));
            assert!(d.canvas.hits.iter().any(|(_, hit)| matches!(hit,
                HitTarget::Link { href, .. } if href.as_ref() == "src/lib.rs:42")));
            d.state.evict_presentation();
            let (wide, restored) = paint(d, 680.0);
            assert!(wide < narrow);
            assert_eq!(restored, expanded);
        });
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn synchronous_markdown_reflows_without_retaining_every_pane_width() {
        use crate::features::timeline::markdown;

        with_native_draw(|draw, d, opts| {
            let text = "A paragraph with **bold** words and spaces for wrapping. ".repeat(4);
            let mut measure = |width| {
                d.measure(|d| markdown::draw(draw, d, opts, &text, 0.0, 0.0, width, false, false))
            };
            let narrow = measure(160.0);
            for width in 161..200 {
                measure(f64::from(width));
            }
            assert!(measure(680.0) < narrow);
            assert_eq!(measure(160.0), narrow);
            assert_eq!(d.state.markdown_paragraphs.entries.borrow().len(), 1);
        });
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn sliced_preparation_restores_find_and_code_identity_and_measures_the_whole_row() {
        use super::super::worker::ParseOptions;

        with_native_draw(|draw, d, _| {
            let text = "```\nneedle one\n```\n\nneedle two\n\n```\nneedle three\n```";
            let source = Rc::new(serde_json::json!({"item": {"text": text}}));
            let mut find = FindMark {
                pattern: Regex::new("needle").unwrap(),
                occurrence: 2,
                seen: 0,
            };
            d.state.markdown_worker.update(
                ("row", "host", "agent"),
                source,
                true,
                ParseOptions {
                    root: None,
                    linkify: false,
                    find: Some(&find.pattern),
                },
                0.0,
                |_| true,
            );
            let snapshot = d.state.markdown_worker.candidate().unwrap();
            let mut opts = MdOpts {
                font_size: 14.0,
                key: "row",
                find: Some(&mut find),
                core: None,
                host_id: "host",
                workspace_root: None,
                syntax_theme: "one",
                counter: 0,
            };
            let mut doc = DocumentLayout {
                prefix: PrefixLayout::for_snapshot(&snapshot, None),
                snapshot,
                look: d.look,
                theme_epoch: crate::theme::epoch(),
                width: 320.0,
                font_size: opts.font_size,
                occurrence: Some(2),
                resume: None,
                projection: None,
                cache: ParagraphCache::default(),
            };
            // Expire between blocks, independently of machine speed.
            for _ in 0..3 {
                doc.cache.pending = false;
                doc.cache.advance_available = true;
                doc.cache.advance_deadline = None;
                doc.cache.inline_remaining = INTERACTIVE_SOURCE_BYTES;
                doc.cache.inline_deadline = Some(Instant::now() + Duration::from_secs(60));
                measured(draw, d, &mut opts, |cx, d, opts| {
                    draw_document(cx, d, opts, &mut doc, 0.0, 0.0)
                });
                if !doc.cache.pending {
                    break;
                }
            }
            assert!(!doc.cache.pending);
            assert!(doc.cache.entries.borrow().values().any(|entry| {
                entry.prepared().is_some_and(|p| {
                    p.rich.text.starts_with("needle three") && p.found == Some((0, 6))
                })
            }));
            doc.cache.frozen = true;
            let height = d.measure(|d| draw_document(draw, d, &mut opts, &mut doc, 0.0, 0.0));
            assert!(height > 2.0 * (24.0 + block_gap(d.look.compact)) + opts.font_size);
            assert_eq!(opts.counter, 2);
            assert_eq!(find.seen, 3);
        });
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn projected_scroll_preserves_copy_find_carets_and_nested_row_offsets() {
        use super::super::worker::ParseOptions;

        with_native_draw(|cx, d, _| {
            let mut source = String::new();
            for i in 0..16 {
                source.push_str(&format!("[paragraph {i}](https://example.org/p{i})\n\n"));
            }
            for i in 1..=24 {
                source.push_str(&format!("{i}. [list {i}](https://example.org/l{i})\n"));
            }
            source.push_str("\n| head | value |\n| --- | --- |\n");
            for i in 0..24 {
                source.push_str(&format!(
                    "| [table {i}](https://example.org/t{i}) | 한글 |\n"
                ));
            }
            source.push_str("\nneedle at the very end");
            let mut mark = FindMark {
                pattern: Regex::new("needle").unwrap(),
                occurrence: 0,
                seen: 0,
            };
            d.state.markdown_worker.update(
                ("long", "host", "agent"),
                Rc::new(serde_json::json!({"item": {"text": source}})),
                true,
                ParseOptions {
                    root: None,
                    linkify: false,
                    find: Some(&mark.pattern),
                },
                0.0,
                |_| true,
            );
            let snapshot = d.state.markdown_worker.candidate().unwrap();
            let mut opts = MdOpts {
                font_size: 14.0,
                key: "long",
                find: Some(&mut mark),
                core: None,
                host_id: "host",
                workspace_root: None,
                syntax_theme: "one",
                counter: 0,
            };
            let deadline = Instant::now() + Duration::from_secs(60);
            let mut doc = DocumentLayout {
                prefix: PrefixLayout::for_snapshot(&snapshot, None),
                snapshot,
                look: d.look,
                theme_epoch: crate::theme::epoch(),
                width: 300.0,
                font_size: opts.font_size,
                occurrence: Some(0),
                resume: None,
                projection: None,
                cache: ParagraphCache {
                    advance_available: true,
                    advance_deadline: Some(deadline),
                    inline_remaining: INTERACTIVE_SOURCE_BYTES,
                    inline_deadline: Some(deadline),
                    ..Default::default()
                },
            };
            let height = measured(cx, d, &mut opts, |cx, d, opts| {
                draw_document(cx, d, opts, &mut doc, 0.0, 12.0)
            });
            assert!(!doc.cache.pending);
            doc.cache.frozen = true;
            d.canvas.begin(DVec2::default());
            assert_eq!(draw_document(cx, d, &mut opts, &mut doc, 0.0, 12.0), height);
            let find_y = d.state.find_y.unwrap();
            d.canvas.selection = Some((d.canvas.source_len(), 0));
            let text = d.canvas.selected_text().unwrap();
            let hash = d.canvas.selection_source_hash();
            let html = d.canvas.selected_html().unwrap();
            assert!(html.contains("<tbody><tr><td ") && html.contains("https://example.org/t0"));
            assert!(text.contains("head\tvalue\ntable 0\t한글"));
            let targets = ["paragraph 3", "list 17", "table 18", "paragraph 1"].map(|word| {
                let offset = text.find(word).unwrap();
                (offset, d.canvas.caret_rect(offset, true).unwrap())
            });
            let viewport = rect_xywh(0.0, 0.0, 300.0, 42.0);
            d.kit.viewport = Some(viewport);
            d.canvas.viewport = Some(viewport);
            for (offset, caret) in targets {
                let origin = dvec2(0.0, 10.0 - caret.pos.y);
                d.canvas.begin(origin);
                d.state.find_y = None;
                opts.counter = 0;
                opts.find.as_deref_mut().unwrap().seen = 0;
                assert_eq!(
                    draw_document(cx, d, &mut opts, &mut doc, 0.0, origin.y + 12.0),
                    height
                );
                assert_eq!(opts.counter, 1);
                assert_eq!(opts.find.as_ref().unwrap().seen, 1);
                assert_eq!(d.state.find_y, Some(origin.y + find_y));
                assert_eq!(
                    d.canvas.caret_rect(offset, true),
                    Some(caret.translate(origin))
                );
                assert_eq!(d.canvas.selected_text().as_deref(), Some(text.as_str()));
                assert_eq!(d.canvas.selection_source_hash(), hash);
                assert_eq!(d.canvas.selected_html().as_deref(), Some(html.as_str()));
                assert!(
                    d.canvas
                        .selection_rects()
                        .iter()
                        .all(|r| viewport.contains(r.center()))
                );
                assert!(matches!(
                    d.canvas.hit_at(caret.center()),
                    Some(HitTarget::Link { .. })
                ));
                assert!(!d.canvas.hits.iter().any(|(_, hit)| matches!(
                    hit, HitTarget::Link { href, .. } if href.as_ref() == "https://example.org/t0"
                )));
            }
            assert!(doc.projection.is_some());
        });
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn late_frames_progress_through_both_table_passes_without_rewalking_the_prefix() {
        use super::super::worker::ParseOptions;

        with_native_draw(|cx, d, opts| {
            let text = format!(
                "| wide column | count |\n|---|---|\n{}",
                "| abcdefghijklmnopqrstuvwxyz | match |\n".repeat(8)
            );
            d.state.markdown_worker.update(
                ("row", "host", "agent"),
                Rc::new(serde_json::Value::String(text)),
                true,
                ParseOptions {
                    root: None,
                    linkify: false,
                    find: None,
                },
                0.0,
                |_| true,
            );
            let doc = d.state.markdown_worker.candidate().unwrap();
            let chunk = &doc.tail;
            let Block::Table { columns, rows, .. } = &chunk.blocks[0] else {
                panic!("expected table")
            };
            let color = d.look.palette.foreground;
            let cache = &mut d.state.markdown_paragraphs;
            cache.snapshot = Some(chunk.clone());
            cache.owner = Some(chunk.blocks.clone());
            cache.inline_remaining = INTERACTIVE_SOURCE_BYTES;
            cache.inline_deadline = Some(Instant::now() + Duration::from_secs(60));
            // Make exactly one new cell eligible per draw, including cache hits.
            let mut passes = 0;
            let measured = loop {
                let cache = &mut d.state.markdown_paragraphs;
                cache.pending = false;
                cache.advance_available = true;
                cache.advance_deadline = Some(Instant::now());
                passes += 1;
                assert!(
                    passes <= rows.len() * columns * 2 + 1,
                    "no progress on a late frame"
                );
                if let Some(done) = table_layout(cx, d, opts, *columns, rows, 240.0, color) {
                    break done;
                }
            };
            assert_eq!(passes, rows.len() * columns * 2 + 1);
            d.state.markdown_paragraphs.frozen = true;
            let full = table_layout(cx, d, opts, *columns, rows, 240.0, color).unwrap();
            assert_eq!(measured.edges, full.edges);
            assert_eq!(measured.row_heights, full.row_heights);
            assert!(measured.max_scroll > 0.0);
        });
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn streaming_table_prefix_keeps_find_keys_height_and_selection_in_sync() {
        use super::super::worker::ParseOptions;

        with_native_draw(|draw, d, _| {
            let mut previous = None;
            let head = format!(
                "{}| needle | path |\n| --- | --- |\n| one | [source](src/lib.rs) |\n\n```\nneedle\n```\n\n",
                "prefix\n\n".repeat(10)
            );
            let viewport = rect_xywh(0.0, 0.0, 320.0, 60.0);
            d.kit.viewport = Some(viewport);
            d.canvas.viewport = Some(viewport);
            let pattern = Regex::new("needle").unwrap();
            let tails = ["open", "open needle", "open needle\n\nnext"];
            for (revision, tail) in tails.into_iter().enumerate() {
                let text = format!("{head}{tail}");
                let mut find = FindMark {
                    pattern: pattern.clone(),
                    occurrence: 2,
                    seen: 0,
                };
                d.state.markdown_worker.release_backlog();
                d.state.markdown_worker.update(
                    ("row", "host", "agent"),
                    Rc::new(serde_json::json!({"item": {"text": text}})),
                    true,
                    ParseOptions {
                        root: None,
                        linkify: false,
                        find: Some(&find.pattern),
                    },
                    revision as f64,
                    |_| false,
                );
                let snapshot = d.state.markdown_worker.candidate().unwrap();
                let mut opts = MdOpts {
                    font_size: 14.0,
                    key: "row",
                    find: Some(&mut find),
                    core: None,
                    host_id: "host",
                    workspace_root: None,
                    syntax_theme: "one",
                    counter: 0,
                };
                let deadline = Instant::now() + Duration::from_secs(60);
                let mut doc = DocumentLayout {
                    prefix: PrefixLayout::for_snapshot(&snapshot, previous.as_ref()),
                    snapshot,
                    look: d.look,
                    theme_epoch: crate::theme::epoch(),
                    width: 320.0,
                    font_size: opts.font_size,
                    occurrence: Some(2),
                    resume: None,
                    projection: None,
                    cache: ParagraphCache {
                        advance_available: true,
                        advance_deadline: Some(deadline),
                        inline_remaining: INTERACTIVE_SOURCE_BYTES,
                        inline_deadline: Some(deadline),
                        ..Default::default()
                    },
                };
                let height = d.measure(|d| draw_document(draw, d, &mut opts, &mut doc, 0.0, 0.0));
                assert!(!doc.cache.pending);
                assert_eq!(opts.counter, 2);
                let matches = if revision == 0 { 2 } else { 3 };
                assert_eq!(opts.find.as_ref().unwrap().seen, matches);
                assert!(d.state.markdown_worker.publish(doc.snapshot.revision));
                if let Some(previous) = &mut previous {
                    doc.inherit_projection(previous);
                }
                doc.cache.frozen = true;
                opts.counter = 0;
                opts.find.as_deref_mut().unwrap().seen = 0;
                d.state.find_y = None;
                d.canvas.begin(dvec2(0.0, 0.0));
                assert_eq!(
                    draw_document(draw, d, &mut opts, &mut doc, 0.0, 0.0),
                    height
                );
                assert_eq!(opts.counter, 2);
                assert_eq!(opts.find.as_ref().unwrap().seen, matches);
                assert_eq!(d.state.find_y.is_some(), revision != 0);
                assert!(d.state.find_y.is_none_or(|y| y > viewport.size.y));
                assert!(
                    d.canvas.hits.is_empty(),
                    "offscreen rows must not own input"
                );
                d.canvas.selection = Some((0, d.canvas.source_len()));
                let selected = d.canvas.selected_text().unwrap();
                assert!(selected.contains("needle\tpath\none\tsource"));
                let html = d.canvas.selected_html().unwrap();
                assert!(
                    html.contains("<a href=\"src/lib.rs\">source</a></td></tr></tbody></table>")
                );
                assert!(html.contains("<code>needle</code></pre>"));
                assert!(selected.ends_with(tail.replace("\n\n", "\n").as_str()));
                previous = Some(doc);
            }
        });
    }

    #[test]
    fn installed_font_arrival_invalidates_an_unchanged_published_document() {
        let source = Rc::new(serde_json::json!({"item": {"text": "```\n守护进程 Հայերեն 𐐀\n```"}}));
        let snapshot = Rc::new(ParsedSnapshot {
            revision: 1,
            epoch: 1,
            source,
            replaces_previous: false,
            find_pattern: None,
            inline: InlinePreparation::Live,
            prefix: None,
            stable_end: 0,
            tail: Rc::new(ParsedChunk {
                blocks: Rc::new(Vec::new()),
                codes: HashMap::new(),
                paragraphs: HashMap::new(),
            }),
        });
        let look = Look {
            palette: crate::theme::current_palette(),
            typo: crate::theme::current_typography(),
            compact: true,
            mobile: true,
            list_inset: 12.0,
            syntax: psess_highlight::SyntaxThemeId::One,
        };
        let opts = MdOpts {
            font_size: 14.0,
            key: "font-arrival",
            find: None,
            core: None,
            host_id: "test",
            workspace_root: None,
            syntax_theme: "one",
            counter: 0,
        };
        let published = DocumentLayout {
            snapshot: snapshot.clone(),
            prefix: PrefixLayout::for_snapshot(&snapshot, None),
            look,
            theme_epoch: 7,
            width: 320.0,
            font_size: opts.font_size,
            occurrence: None,
            resume: None,
            projection: None,
            cache: ParagraphCache::default(),
        };
        assert!(published.matches(&snapshot, look, 320.0, &opts, 7));
        // Neither source, width, font size nor palette changed: only a newly
        // discovered face changes the glyph coverage of this retained layout.
        assert!(!published.matches(&snapshot, look, 320.0, &opts, 8));
    }

    #[test]
    fn an_unfinished_preparation_for_another_width_never_replaces_the_current_document() {
        let snapshot = Rc::new(ParsedSnapshot {
            revision: 1,
            epoch: 1,
            source: Rc::new(serde_json::json!({"item": {"text": "A paragraph"}})),
            replaces_previous: false,
            find_pattern: None,
            inline: InlinePreparation::Live,
            prefix: None,
            stable_end: 0,
            tail: Rc::new(ParsedChunk {
                blocks: Rc::new(Vec::new()),
                codes: HashMap::new(),
                paragraphs: HashMap::new(),
            }),
        });
        let look = Look {
            palette: crate::theme::current_palette(),
            typo: crate::theme::current_typography(),
            compact: false,
            mobile: false,
            list_inset: 16.0,
            syntax: psess_highlight::SyntaxThemeId::One,
        };
        let opts = MdOpts {
            font_size: 14.0,
            key: "resize",
            find: None,
            core: None,
            host_id: "test",
            workspace_root: None,
            syntax_theme: "one",
            counter: 0,
        };
        let doc = |width: f64| DocumentLayout {
            snapshot: snapshot.clone(),
            prefix: PrefixLayout::for_snapshot(&snapshot, None),
            look,
            theme_epoch: 1,
            width,
            font_size: opts.font_size,
            occurrence: None,
            resume: None,
            projection: None,
            cache: ParagraphCache::default(),
        };
        // Wide again after a narrow window: the published wide layout is current, and the
        // preparation the narrow window started must not finish and replace it.
        let mut presentation = MarkdownPresentation {
            epoch: 1,
            published: Some(doc(722.0)),
            preparing: Some(doc(210.0)),
            reprepare_published: false,
        };
        assert!(!presentation.retarget(&snapshot, look, 722.0, &opts, 1));
        assert!(presentation.preparing.is_none());
        // A preparation for the requested width keeps going.
        presentation.preparing = Some(doc(722.0));
        presentation.published = Some(doc(210.0));
        assert!(!presentation.retarget(&snapshot, look, 722.0, &opts, 1));
        assert_eq!(
            presentation.preparing.as_ref().map(|doc| doc.width),
            Some(722.0)
        );
        // Neither matches: the stale preparation goes and a new one is needed.
        presentation.preparing = Some(doc(210.0));
        assert!(presentation.retarget(&snapshot, look, 500.0, &opts, 1));
        assert!(presentation.preparing.is_none());
    }
}

#[cfg(test)]
mod image_interaction_tests {
    use super::*;

    #[test]
    fn html_image_limits_preserve_aspect_and_alignment() {
        let size = ImageSize {
            width: Some(ImageLength::Pixels(96)),
            height: Some(ImageLength::Pixels(64)),
        };
        let wide = image_bounds(200, 100, 10.0, 0.0, 300.0, size, Alignment::Right, false);
        assert_eq!(wide, rect_xywh(214.0, 0.0, 96.0, 48.0));
        let tall = image_bounds(100, 200, 10.0, 0.0, 300.0, size, Alignment::Center, false);
        assert_eq!(tall, rect_xywh(144.0, 0.0, 32.0, 64.0));
        let relative = ImageSize {
            width: Some(ImageLength::Percent(50)),
            height: None,
        };
        let half = image_bounds(200, 100, 0.0, 0.0, 300.0, relative, Alignment::Left, false);
        assert_eq!(half, rect_xywh(0.0, 0.0, 100.0, 50.0));
    }

    #[test]
    fn decoded_image_bounds_replace_placeholder_height_in_paragraphs_and_tables() {
        // Plain and linked images use the paragraph width; table images use
        // the column width minus its 12px padding on each side.
        for available in [300.0, 357.0, 720.0] {
            let bounds = image_bounds(
                240,
                100,
                12.0,
                8.0,
                available,
                ImageSize::default(),
                Alignment::None,
                false,
            );
            assert_eq!(bounds.pos.y, 8.0);
            assert!((bounds.size.x - available).abs() < 1e-9);
            assert!((bounds.size.y - available * 100.0 / 240.0).abs() < 1e-9);
            assert!(bounds.size.y < 320.0);
            // The same height returned by image() is measured by the table:
            // only the authored 8px cell padding remains below the raster.
            let row_height = bounds.size.y + 16.0;
            assert!((row_height - (bounds.pos.y + bounds.size.y) - 8.0).abs() < 1e-9);
        }
    }

    #[test]
    fn file_images_keep_intrinsic_size_unless_they_exceed_the_column() {
        let size = |w, h| {
            image_bounds(
                w,
                h,
                0.0,
                0.0,
                300.0,
                ImageSize::default(),
                Alignment::None,
                true,
            )
            .size
        };
        assert_eq!(size(16, 16), dvec2(16.0, 16.0));
        assert_eq!(size(100, 1000), dvec2(100.0, 1000.0));
        assert_eq!(size(400, 1200), dvec2(300.0, 900.0));
    }

    #[test]
    fn image_geometry_recomputes_when_decoded_dimensions_or_width_change() {
        let landscape = image_bounds(
            240,
            100,
            10.0,
            20.0,
            300.0,
            ImageSize::default(),
            Alignment::None,
            false,
        );
        let portrait = image_bounds(
            100,
            240,
            10.0,
            20.0,
            300.0,
            ImageSize::default(),
            Alignment::None,
            false,
        );
        assert_eq!(landscape.size.y, 125.0);
        assert_eq!(portrait.size.y, 320.0);
        assert_eq!(portrait.pos.y, landscape.pos.y);
        assert!((portrait.size.x / portrait.size.y - 100.0 / 240.0).abs() < 1e-9);
        assert!((portrait.pos.x - (10.0 + (300.0 - portrait.size.x) * 0.5)).abs() < 1e-9);
        let narrow = image_bounds(
            240,
            100,
            10.0,
            20.0,
            120.0,
            ImageSize::default(),
            Alignment::None,
            false,
        );
        assert_eq!(narrow.size.x, 120.0);
        assert_eq!(narrow.size.y, 50.0);
    }

    #[test]
    fn linked_images_open_the_authored_link_without_changing_plain_image_actions() {
        let blocks = super::super::model::parse(
            "before [![설명](https://images.test/linked.png)](https://docs.test/guide) after ![plain](https://images.test/plain.png)",
            None,
            false,
        );
        let Block::Paragraph(inlines) = &blocks[0] else {
            panic!("paragraph missing")
        };
        let targets: Vec<_> = inlines
            .iter()
            .filter_map(|inline| {
                let Inline::Image { url, alt, link, .. } = inline else {
                    return None;
                };
                Some(image_hit(url, alt, link.as_ref()))
            })
            .collect();
        assert!(matches!(&targets[0], HitTarget::Link { href, text, .. }
            if href.as_ref() == "https://docs.test/guide" && text.as_ref() == "설명"));
        assert_eq!(
            targets[1],
            HitTarget::Image {
                key: "https://images.test/plain.png".into()
            }
        );
    }
}
