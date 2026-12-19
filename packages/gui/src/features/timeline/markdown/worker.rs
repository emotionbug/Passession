//! Small revisions prepare inline, whether completed or following the reveal clock.
//! Stable Markdown prefixes retain parsed blocks; only the mutable tail is
//! captured, parsed and flattened again. Unsafe context uses a full parse.
//! A captured revision finishes before newer demand replaces it.

use super::super::canvas::CHIP_PADDING;
use super::super::links::FileLinkSourceType;
use super::super::reveal::{
    Reveal, clamp_to_safe_reveal_boundary, trim_incomplete_trailing_cluster,
};
use super::model::{self, Block, Definition, Inline, Style};
use regex::Regex;
use serde_json::Value;
use std::borrow::Cow;
use std::collections::{HashMap, LinkedList};
use std::rc::Rc;
use std::sync::{Arc, mpsc};
#[cfg(not(target_arch = "wasm32"))]
use std::sync::{LazyLock, Mutex};

const CAPTURE_BYTES: usize = 64 * 1024;
pub(super) const INTERACTIVE_SOURCE_BYTES: usize = 16 * 1024;
const PARSER_QUEUE_CAPACITY: usize = 64;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum InlinePreparation {
    #[default]
    Background,
    Live,
    History,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ParagraphKey {
    pub address: usize,
    pub len: usize,
}

impl ParagraphKey {
    pub fn of(inlines: &[Inline]) -> Self {
        Self {
            address: inlines.as_ptr() as usize,
            len: inlines.len(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SemanticSpan {
    pub len: usize,
    pub style: Style,
    pub code: bool,
    pub link: bool,
}

/// Byte range, destination, source kind and display text of one paragraph link.
pub type SemanticLink = (usize, usize, Arc<str>, FileLinkSourceType, Arc<str>);

/// Sparse, sorted paint ranges; viewport drawing skips undecorated prose.
#[derive(Clone, Copy, Debug)]
pub struct Decoration {
    pub start: usize,
    pub end: usize,
    pub code: bool,
    pub style: Style,
}

#[derive(Debug, Default)]
pub struct SemanticParagraph {
    pub text: Arc<str>,
    pub copy_end: usize,
    pub empty: bool,
    pub contains_images: bool,
    pub find_matches: Arc<[(usize, usize)]>,
    pub spans: Arc<[SemanticSpan]>,
    pub decorations: Arc<[Decoration]>,
    pub links: Arc<[SemanticLink]>,
    pub link_max_ends: Arc<[usize]>,
}

impl SemanticParagraph {
    /// Search the same text as model::inline_text, then restore layout byte
    /// offsets. Only the padding inserted by flatten is excluded, not spaces
    /// authored inside a chip or in the surrounding text.
    pub(super) fn matches(&self, pattern: &Regex) -> Arc<[(usize, usize)]> {
        let pad = CHIP_PADDING.len();
        let chips = self.decorations.iter().filter(|r| r.code || r.style.kbd);
        let mut padding = chips
            .flat_map(|chip| [chip.start - pad, chip.end])
            .peekable();
        let mut clean = String::new();
        let text = if padding.peek().is_some() {
            clean.reserve(self.text.len());
            let mut cursor = 0;
            for at in padding.clone() {
                clean.push_str(&self.text[cursor..at]);
                cursor = at + pad;
            }
            clean.push_str(&self.text[cursor..]);
            clean.as_str()
        } else {
            self.text.as_ref()
        };
        let mut skipped = 0;
        pattern
            .find_iter(text)
            .map(|m| {
                // Start after leading padding; end before trailing padding.
                while padding.next_if(|&at| at <= m.start() + skipped).is_some() {
                    skipped += pad;
                }
                let start = m.start() + skipped;
                while padding.next_if(|&at| at < m.end() + skipped).is_some() {
                    skipped += pad;
                }
                (start, m.end() + skipped)
            })
            .collect::<Vec<_>>()
            .into()
    }
}

/// Immutable chunks keep paragraph addresses and geometry reusable across
/// append revisions; the prefix spine never retains superseded open tails.
pub struct ParsedChunk {
    pub blocks: Rc<Vec<Block>>,
    pub codes: HashMap<usize, Arc<SemanticParagraph>>,
    pub paragraphs: HashMap<ParagraphKey, Arc<SemanticParagraph>>,
}

pub struct ParsedPrefix {
    pub previous: Option<Rc<ParsedPrefix>>,
    pub chunk: Rc<ParsedChunk>,
}

impl Drop for ParsedPrefix {
    fn drop(&mut self) {
        // Evicting a response with many incremental boundaries must not
        // recursively destroy an arbitrarily deep persistent spine.
        let mut previous = self.previous.take();
        while let Some(node) = previous {
            match Rc::try_unwrap(node) {
                Ok(mut node) => previous = node.previous.take(),
                Err(_) => break,
            }
        }
    }
}

pub struct ParsedSnapshot {
    pub revision: u64,
    pub epoch: u64,
    pub source: Rc<Value>,
    pub replaces_previous: bool,
    pub find_pattern: Option<String>,
    pub(super) inline: InlinePreparation,
    pub prefix: Option<Rc<ParsedPrefix>>,
    pub tail: Rc<ParsedChunk>,
    pub stable_end: usize,
}

impl ParsedSnapshot {
    pub fn source_text(&self) -> &str {
        entry_text(&self.source)
    }

    pub fn chunks(&self) -> Vec<Rc<ParsedChunk>> {
        let mut chunks = Vec::new();
        let mut prefix = self.prefix.as_ref();
        while let Some(node) = prefix {
            chunks.push(node.chunk.clone());
            prefix = node.previous.as_ref();
        }
        chunks.reverse();
        chunks.push(self.tail.clone());
        chunks
    }
}

#[derive(Default)]
struct ParsedPart {
    blocks: Vec<Block>,
    codes: HashMap<usize, Arc<SemanticParagraph>>,
    paragraphs: HashMap<ParagraphKey, Arc<SemanticParagraph>>,
}

impl From<ParsedPart> for ParsedChunk {
    fn from(part: ParsedPart) -> Self {
        Self {
            blocks: Rc::new(part.blocks),
            codes: part.codes,
            paragraphs: part.paragraphs,
        }
    }
}

struct ParsedDocument {
    revision: u64,
    epoch: u64,
    replaces_previous: bool,
    find_pattern: Option<String>,
    inline: InlinePreparation,
    stable: Option<ParsedPart>,
    tail: ParsedPart,
    start: usize,
    stable_end: usize,
    fence: Option<Fence>,
}

fn entry_text(entry: &Value) -> &str {
    // A file snapshot owns just its source, not a conversation entry.
    if let Value::String(text) = entry {
        return text;
    }
    entry
        .get("item")
        .and_then(|item| item.get("text"))
        .and_then(Value::as_str)
        .unwrap_or("")
}

#[derive(Clone)]
struct Demand {
    entry: Rc<Value>,
    bytes: usize,
    live: bool,
}

impl Demand {
    fn same(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.entry, &other.entry)
            && self.bytes == other.bytes
            && self.live == other.live
    }

    fn text(&self) -> &str {
        entry_text(&self.entry)
    }
}

struct Capture {
    demand: Demand,
    offset: usize,
    // A linked list avoids reallocating an ever-growing descriptor vector on
    // the event thread. The worker joins chunks into its own contiguous buffer.
    chunks: LinkedList<String>,
    revision: ParseRevision,
}

impl Capture {
    fn new(demand: Demand, revision: ParseRevision) -> Self {
        Self {
            demand,
            offset: revision.start,
            chunks: LinkedList::new(),
            revision,
        }
    }
}

/// Offsets in the source and in the normalized code are deliberately separate.
/// The previous semantic paragraph already owns the immutable rendered lines.
struct Fence {
    start: usize,
    resume: usize,
    header: Arc<str>,
    code: Arc<str>,
    complete: usize,
}

struct ParseRevision {
    revision: u64,
    epoch: u64,
    reveal_bytes: usize,
    live: bool,
    inline: InlinePreparation,
    start: usize,
    replaces_previous: bool,
    fence: Option<Fence>,
}

// A newly revealed definition or HTML after the closer needs the omitted
// source. Keep the same demand and epoch while recapturing that revision.
type ParseResult = Result<ParsedDocument, ParseRevision>;

struct ParseRequest {
    revision: ParseRevision,
    root: Option<String>,
    linkify: bool,
    find: Option<Regex>,
    result: mpsc::SyncSender<ParseResult>,
    chunks: LinkedList<String>,
    bytes: usize,
}

fn parse_document(
    text: &str,
    mut revision: ParseRevision,
    options: &ParseOptions<'_>,
) -> ParseResult {
    let end = revealed_end(
        text,
        revision.reveal_bytes.saturating_sub(revision.start),
        revision.live,
    );
    let text = &text[..end];
    let previous = revision.fence.take();
    let mut start = revision.start;
    let mut offset = start;
    let mut complete = 0;
    let mut lines = None;
    let source = if let Some(fence) = &previous {
        // Replay the actual opener so CommonMark still owns tab expansion,
        // indentation, language decoding and the exact closing delimiter.
        start = fence.start;
        offset -= fence.header.len();
        complete = fence.complete;
        if complete > 0 {
            lines = Some(&fence.code[..complete - 1]);
        }
        let mut resumed = String::with_capacity(fence.header.len() + text.len());
        resumed.push_str(&fence.header);
        resumed.push_str(text);
        Cow::Owned(resumed)
    } else {
        Cow::Borrowed(text)
    };
    let plan = model::stream::scan(&source);
    if plan.is_none() && revision.start != 0 {
        revision.start = 0;
        return Err(revision);
    }
    let mut stable = None;
    let mut stable_end = start;
    let mut fence = None;
    let tail = if let Some(plan) = plan {
        let parse = |source: &str, lines: Option<&str>| {
            if source.is_empty() {
                return ParsedPart::default();
            }
            let blocks = model::parse_plain(source, options.root, options.linkify, lines);
            index_blocks(blocks, options.find)
        };
        let split = plan.stable;
        if split > 0 {
            stable = Some(parse(&source[..split], lines.take()));
            stable_end = offset + split;
        }
        let tail = parse(&source[split..], lines);
        if let Some(open) = plan.open {
            let header = if split == 0
                && let Some(previous) = previous
            {
                previous.header
            } else {
                complete = 0;
                Arc::from(&source[split..open.header_end])
            };
            let code = tail.codes.values().next().expect("top-level fence");
            fence = Some(Fence {
                start: stable_end,
                resume: offset + open.resume,
                header,
                code: code.text.clone(),
                complete: complete + open.complete,
            });
        }
        tail
    } else {
        parse_part(&source, options)
    };
    Ok(ParsedDocument {
        revision: revision.revision,
        epoch: revision.epoch,
        replaces_previous: revision.replaces_previous,
        stable,
        tail,
        start,
        stable_end,
        fence,
        inline: revision.inline,
        find_pattern: options.find.map(|pattern| pattern.as_str().to_owned()),
    })
}

fn parse_part(text: &str, options: &ParseOptions<'_>) -> ParsedPart {
    let blocks = model::parse(text, options.root, options.linkify);
    index_blocks(blocks, options.find)
}

fn index_blocks(blocks: Vec<Block>, find: Option<&Regex>) -> ParsedPart {
    let mut paragraphs = HashMap::new();
    let mut codes = HashMap::new();
    collect_blocks(&blocks, &mut paragraphs, &mut codes);
    if let Some(pattern) = find {
        for rich in paragraphs.values_mut().chain(codes.values_mut()) {
            let rich = Arc::get_mut(rich).expect("unshared paragraph");
            rich.find_matches = rich.matches(pattern);
        }
    }
    ParsedPart {
        blocks,
        paragraphs,
        codes,
    }
}

struct ParserMailbox {
    send: mpsc::SyncSender<ParseResult>,
    results: mpsc::Receiver<ParseResult>,
}

impl ParserMailbox {
    fn new() -> Self {
        let (send, results) = mpsc::sync_channel(1);
        Self { send, results }
    }
}

fn parse_request(request: ParseRequest) {
    // A single capture slice already owns the complete tail. Only larger
    // revisions need to join multiple UTF-8 slices before parsing.
    let mut chunks = request.chunks.into_iter();
    let mut text = chunks.next().unwrap_or_default();
    text.reserve_exact(request.bytes - request.revision.start - text.len());
    for chunk in chunks {
        text.push_str(&chunk);
    }
    let document = parse_document(
        &text,
        request.revision,
        &ParseOptions {
            root: request.root.as_deref(),
            linkify: request.linkify,
            find: request.find.as_ref(),
        },
    );
    // Every owner has only one in-flight job and a one-slot result
    // mailbox; a deleted row simply drops this completed result.
    #[cfg(not(target_arch = "wasm32"))]
    let _ = request.result.send(document);
    #[cfg(target_arch = "wasm32")]
    if request.result.try_send(document).is_ok() {
        crate::common::wake::CHAT.raise();
    }
}

/// Fixed process-wide CPU concurrency and queue length, independent of how
/// many historical rows retain their source/layout snapshots.
#[cfg(not(target_arch = "wasm32"))]
static PARSER_QUEUE: LazyLock<mpsc::SyncSender<ParseRequest>> = LazyLock::new(|| {
    let (send, receive) = mpsc::sync_channel::<ParseRequest>(PARSER_QUEUE_CAPACITY);
    let receive = Arc::new(Mutex::new(receive));
    for index in 0..2 {
        let receive = receive.clone();
        std::thread::Builder::new()
            .name(format!("markdown-parse-{index}"))
            .spawn(move || {
                loop {
                    let request = {
                        let receive = receive.lock().expect("Markdown request queue");
                        receive.recv()
                    };
                    let Ok(request) = request else { break };
                    parse_request(request);
                }
            })
            .expect("spawn Markdown parser");
    }
    send
});

/// Return the request for retry only when the queue is full.
#[cfg(not(target_arch = "wasm32"))]
fn submit_parse(request: ParseRequest) -> Option<ParseRequest> {
    match PARSER_QUEUE.try_send(request) {
        Ok(()) => None,
        Err(mpsc::TrySendError::Full(request)) => Some(request),
        Err(mpsc::TrySendError::Disconnected(_)) => panic!("Markdown parser pool disconnected"),
    }
}

#[cfg(target_arch = "wasm32")]
fn submit_parse(request: ParseRequest) -> Option<ParseRequest> {
    thread_local! {
        static PENDING: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }
    let pending = PENDING.get();
    if pending >= PARSER_QUEUE_CAPACITY {
        return Some(request);
    }
    PENDING.set(pending + 1);
    crate::common::background::spawn("markdown-parse", move || {
        PENDING.set(PENDING.get() - 1);
        parse_request(request);
    })
    .expect("queue Markdown parser");
    None
}

/// Parsing settings shared by every revision until the worker's epoch changes.
pub struct ParseOptions<'a> {
    pub root: Option<&'a str>,
    pub linkify: bool,
    pub find: Option<&'a Regex>,
}

/// Per-row state. Rc entry identities are revision tokens, not content hashes;
/// same-length replacements therefore schedule a new authoritative parse too.
#[derive(Default)]
pub struct MarkdownWorker {
    owner: Option<(String, String, String)>,
    root: Option<String>,
    linkify: bool,
    find: Option<Regex>,
    parser: Option<ParserMailbox>,
    latest: Option<Demand>,
    capture: Option<Capture>,
    active: Option<Demand>,
    completed: Option<Demand>,
    candidate: Option<Rc<ParsedSnapshot>>,
    published: Option<Rc<ParsedSnapshot>>,
    fence: Option<Fence>,
    revision: u64,
    epoch: u64,
    reveal: Reveal,
    release: bool,
}

impl MarkdownWorker {
    /// Call once in the row's preparation pass, never in its final paint pass.
    /// Returns whether the UI should schedule another preparation frame.
    /// `admit_history` is consulted only for short completed sources that
    /// have not already used the live inline path.
    pub fn update(
        &mut self,
        owner: (&str, &str, &str),
        entry: Rc<Value>,
        live: bool,
        options: ParseOptions<'_>,
        now: f64,
        admit_history: impl FnOnce(usize) -> bool,
    ) -> bool {
        let ParseOptions {
            root,
            linkify,
            find,
        } = options;
        let reset = self
            .owner
            .as_ref()
            .map(|(row, host, agent)| (row.as_str(), host.as_str(), agent.as_str()))
            != Some(owner)
            || self.root.as_deref() != root
            || self.linkify != linkify
            || self.find.as_ref().map(Regex::as_str) != find.map(Regex::as_str);
        if reset {
            // Keep one in-flight job and let its revision finish. Its epoch
            // cannot publish into recycled rows or changed settings.
            let revision = self.revision;
            let epoch = self.epoch.wrapping_add(1);
            let parser = self.parser.take();
            let active = self.active.take();
            *self = Self {
                owner: Some((owner.0.to_owned(), owner.1.to_owned(), owner.2.to_owned())),
                root: root.map(str::to_owned),
                linkify,
                find: find.cloned(),
                revision,
                epoch,
                parser,
                active,
                ..Self::default()
            };
        }
        let target = entry_text(&entry).len();
        let release = std::mem::take(&mut self.release);
        // A worker-bound tail already spans preparation frames. Don't queue
        // extra full parses for intermediate animation positions.
        let stable = self.published.as_ref().map_or(0, |old| old.stable_end);
        let inline_tail = target.saturating_sub(stable) <= INTERACTIVE_SOURCE_BYTES;
        let paced = live && !release && self.latest.is_some() && inline_tail;
        let bytes = self.reveal.advance(target, paced, now);
        self.latest = Some(Demand { entry, bytes, live });

        if let Some(parser) = &self.parser
            && let Ok(result) = parser.results.try_recv()
        {
            let finished = self.active.take().expect("active Markdown demand");
            match result {
                Ok(document) if document.epoch == self.epoch => {
                    self.accept(document, finished);
                }
                Err(revision) if revision.epoch == self.epoch => {
                    self.capture = Some(Capture::new(finished, revision));
                }
                _ => {}
            }
        }
        if self.active.is_none() && self.capture.is_none() && self.candidate.is_none() {
            let latest = self.latest.as_ref().expect("current demand");
            if !self
                .completed
                .as_ref()
                .is_some_and(|done| done.same(latest))
            {
                let previous = self.published.as_ref();
                let replaces_previous = previous.is_some_and(|old| {
                    !Rc::ptr_eq(&latest.entry, &old.source)
                        && !latest.text().starts_with(old.source_text())
                });
                let stable = if !replaces_previous && latest.bytes >= stable {
                    stable
                } else {
                    0
                };
                let fence = self
                    .fence
                    .take()
                    .filter(|fence| !replaces_previous && latest.bytes >= fence.resume);
                let start = fence.as_ref().map_or(stable, |fence| fence.resume);
                let source_bytes = latest.text().len();
                // Short history shares the exact inline path with live text,
                // but the caller budgets this extra work across the frame.
                // A code block still needs contiguous text for highlighting,
                // find and layout. Budget that work, not just the new lines.
                let inline = if source_bytes - stable > INTERACTIVE_SOURCE_BYTES {
                    InlinePreparation::Background
                } else if latest.live
                    || previous.is_some_and(|snapshot| snapshot.inline == InlinePreparation::Live)
                {
                    InlinePreparation::Live
                } else if source_bytes <= INTERACTIVE_SOURCE_BYTES && admit_history(source_bytes) {
                    InlinePreparation::History
                } else {
                    InlinePreparation::Background
                };
                self.revision = self.revision.wrapping_add(1);
                let mut revision = ParseRevision {
                    revision: self.revision,
                    epoch: self.epoch,
                    start,
                    replaces_previous,
                    reveal_bytes: latest.bytes,
                    live: latest.live,
                    inline,
                    fence,
                };
                loop {
                    if revision.inline == InlinePreparation::Background {
                        self.capture = Some(Capture::new(latest.clone(), revision));
                        break;
                    }
                    let result = parse_document(
                        &latest.text()[revision.start..],
                        revision,
                        &ParseOptions {
                            root: self.root.as_deref(),
                            linkify: self.linkify,
                            find: self.find.as_ref(),
                        },
                    );
                    match result {
                        Ok(document) => {
                            self.accept(document, latest.clone());
                            break;
                        }
                        Err(mut full) => {
                            if source_bytes > INTERACTIVE_SOURCE_BYTES {
                                full.inline = InlinePreparation::Background;
                            }
                            revision = full;
                        }
                    }
                }
            }
        }
        if let Some(capture) = &mut self.capture {
            let text = capture.demand.text();
            // Retain complete tail context for grapheme-safe reveal; the
            // stable prefix is owned by immutable parsed chunks, not copied.
            let target = text.len();
            let mut end = capture.offset.saturating_add(CAPTURE_BYTES).min(target);
            while !text.is_char_boundary(end) {
                end -= 1;
            }
            if end > capture.offset {
                capture
                    .chunks
                    .push_back(text[capture.offset..end].to_owned());
                capture.offset = end;
            }
            if capture.offset == target {
                let capture = self.capture.take().expect("finished capture");
                let parser = self.parser.get_or_insert_with(ParserMailbox::new);
                // Queue saturation retains the completed bounded capture; it
                // never blocks the UI or restarts source copying.
                let request = ParseRequest {
                    revision: capture.revision,
                    root: self.root.clone(),
                    linkify: self.linkify,
                    find: self.find.clone(),
                    result: parser.send.clone(),
                    chunks: capture.chunks,
                    bytes: capture.offset,
                };
                if let Some(request) = submit_parse(request) {
                    self.capture = Some(Capture {
                        demand: capture.demand,
                        offset: capture.offset,
                        revision: request.revision,
                        chunks: request.chunks,
                    });
                } else {
                    self.active = Some(capture.demand);
                }
            }
        }
        self.is_pending()
    }

    fn accept(&mut self, document: ParsedDocument, demand: Demand) {
        let mut prefix = if document.start > 0 {
            self.published.as_ref().and_then(|old| old.prefix.clone())
        } else {
            None
        };
        if let Some(stable) = document.stable {
            prefix = Some(Rc::new(ParsedPrefix {
                previous: prefix,
                chunk: Rc::new(stable.into()),
            }));
        }
        self.fence = document.fence;
        self.candidate = Some(Rc::new(ParsedSnapshot {
            revision: document.revision,
            epoch: document.epoch,
            source: demand.entry.clone(),
            replaces_previous: document.replaces_previous,
            find_pattern: document.find_pattern,
            inline: document.inline,
            prefix,
            tail: Rc::new(document.tail.into()),
            stable_end: document.stable_end,
        }));
        self.completed = Some(demand);
    }

    /// Attach a literal header to a static document once parsing completes,
    /// before any layout has borrowed its first candidate. It participates in
    /// projection, selection and copy without being parsed as Markdown.
    pub(crate) fn prepend_to_first(&mut self, header: &mut Option<Block>) {
        let Some(candidate) = self.candidate.as_mut() else {
            return;
        };
        let Some(header) = header.take() else {
            return;
        };
        let snapshot = Rc::get_mut(candidate).expect("unpublished first candidate");
        let mut prefix = &mut snapshot.prefix;
        while let Some(node) = prefix {
            prefix = &mut Rc::get_mut(node)
                .expect("unpublished first prefix")
                .previous;
        }
        *prefix = Some(Rc::new(ParsedPrefix {
            previous: None,
            chunk: Rc::new(index_blocks(vec![header], None).into()),
        }));
    }

    /// The row returns to the screen after it was hidden: text received
    /// meanwhile is shown whole on its next update, like a first sight.
    pub fn release_backlog(&mut self) {
        self.release = true;
    }

    /// The final paint pass must retain preparation demand from the dry pass.
    pub fn is_pending(&self) -> bool {
        self.active.is_some()
            || self.capture.is_some()
            || self.candidate.is_some()
            || self.latest.as_ref().is_some_and(|latest| {
                latest.bytes < latest.text().len()
                    || !self
                        .completed
                        .as_ref()
                        .is_some_and(|done| done.same(latest))
            })
    }

    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    pub fn candidate(&self) -> Option<Rc<ParsedSnapshot>> {
        self.candidate.clone()
    }

    pub fn published(&self) -> Option<Rc<ParsedSnapshot>> {
        self.published.clone()
    }

    /// The view calls this only after every layout in the candidate is ready.
    /// A source owner and its exact geometry are thus committed together.
    pub fn publish(&mut self, revision: u64) -> bool {
        let Some(candidate) = &self.candidate else {
            return false;
        };
        if candidate.revision != revision {
            return false;
        }
        self.published = self.candidate.take();
        true
    }
}

fn revealed_end(text: &str, bytes: usize, live: bool) -> usize {
    if !live {
        text.len()
    } else if bytes >= text.len() {
        trim_incomplete_trailing_cluster(text).len()
    } else {
        clamp_to_safe_reveal_boundary(text, bytes)
    }
}

fn collect_blocks(
    blocks: &[Block],
    paragraphs: &mut HashMap<ParagraphKey, Arc<SemanticParagraph>>,
    codes: &mut HashMap<usize, Arc<SemanticParagraph>>,
) {
    for block in blocks {
        match block {
            Block::Paragraph(inlines)
            | Block::Aligned(_, inlines)
            | Block::Heading { inlines, .. } => collect_inlines(inlines, paragraphs),
            Block::Definitions(items) => {
                for item in items {
                    match item {
                        Definition::Term(text) => collect_inlines(text, paragraphs),
                        Definition::Detail(blocks) => collect_blocks(blocks, paragraphs, codes),
                    }
                }
            }
            Block::Quote(blocks) => collect_blocks(blocks, paragraphs, codes),
            Block::Section { title, blocks, .. } => {
                if !title.is_empty() {
                    collect_inlines(title, paragraphs);
                }
                collect_blocks(blocks, paragraphs, codes);
            }
            Block::Panels { panels, .. } => {
                for panel in panels {
                    if !panel.title.is_empty() {
                        collect_inlines(&panel.title, paragraphs);
                    }
                    collect_blocks(&panel.blocks, paragraphs, codes);
                }
            }
            Block::List { items, .. } | Block::Footnotes(items) => {
                for item in items {
                    collect_blocks(&item.blocks, paragraphs, codes);
                }
            }
            Block::Table { caption, rows, .. } => {
                if !caption.is_empty() {
                    collect_inlines(caption, paragraphs);
                }
                for cell in rows.iter().flatten() {
                    collect_inlines(&cell.inlines, paragraphs);
                }
            }
            Block::Code { text, .. } => collect_code(text, codes),
            Block::DisplayMath(math) => collect_code(math.body(), codes),
            Block::Rule => {}
        }
    }
}

fn collect_code(text: &str, codes: &mut HashMap<usize, Arc<SemanticParagraph>>) {
    codes.insert(
        text.as_ptr() as usize,
        Arc::new(SemanticParagraph {
            text: Arc::from(text),
            empty: text.is_empty(),
            copy_end: text.len(),
            spans: vec![SemanticSpan {
                len: text.len(),
                style: Style::default(),
                code: true,
                link: false,
            }]
            .into(),
            ..SemanticParagraph::default()
        }),
    );
}

fn collect_inlines(
    inlines: &[Inline],
    paragraphs: &mut HashMap<ParagraphKey, Arc<SemanticParagraph>>,
) {
    // The painter partitions top-level images into separate visual blocks.
    // Include the complete cell too: table layout consumes the unsplit slice.
    paragraphs.insert(ParagraphKey::of(inlines), Arc::new(flatten(inlines)));
    let mut start = 0;
    for (index, inline) in inlines.iter().enumerate() {
        if matches!(inline, Inline::Image { .. }) {
            if index > start {
                paragraphs.insert(
                    ParagraphKey::of(&inlines[start..index]),
                    Arc::new(flatten(&inlines[start..index])),
                );
            }
            start = index + 1;
        }
    }
    if start > 0 && start < inlines.len() {
        paragraphs.insert(
            ParagraphKey::of(&inlines[start..]),
            Arc::new(flatten(&inlines[start..])),
        );
    }
}

pub(super) fn flatten(inlines: &[Inline]) -> SemanticParagraph {
    #[derive(Default)]
    struct FlatBuilder {
        spans: Vec<SemanticSpan>,
        decorations: Vec<Decoration>,
        links: Vec<SemanticLink>,
        contains_images: bool,
    }
    fn push(
        text: &mut String,
        rich: &mut FlatBuilder,
        value: &str,
        style: Style,
        code: bool,
        link: bool,
    ) {
        if value.is_empty() {
            return;
        }
        let start = text.len();
        text.push_str(value);
        let span = SemanticSpan {
            len: value.len(),
            style,
            code,
            link,
        };
        match rich.spans.last_mut() {
            // Adjacent links can share a style but not a destination. Keep
            // their spans distinct so a clipped selection has the right href.
            Some(last)
                if !link
                    && !style.footnote
                    && last.style == style
                    && last.code == code
                    && !last.link =>
            {
                last.len += value.len()
            }
            _ => rich.spans.push(span),
        }
        if code || style.kbd || style.strike || style.highlight || style.underline {
            rich.decorations.push(Decoration {
                start,
                end: text.len(),
                code,
                style,
            });
        }
    }
    fn visit(text: &mut String, rich: &mut FlatBuilder, inlines: &[Inline], link: bool) {
        for inline in inlines {
            match inline {
                Inline::Text { text: value, style } | Inline::Code { text: value, style } => {
                    if value.is_empty() {
                        continue;
                    }
                    let code = matches!(inline, Inline::Code { .. });
                    if code || style.kbd {
                        push(text, rich, CHIP_PADDING, Style::default(), false, link);
                    }
                    push(text, rich, value, *style, code, link);
                    if code || style.kbd {
                        push(text, rich, CHIP_PADDING, Style::default(), false, link);
                    }
                }
                Inline::FootnoteRef { number, .. } => {
                    let style = Style {
                        superscript: true,
                        footnote: true,
                        ..Style::default()
                    };
                    push(text, rich, &number.to_string(), style, false, link);
                }
                Inline::Link {
                    href,
                    kind,
                    children,
                } => {
                    let start = text.len();
                    visit(text, rich, children, true);
                    if text.len() > start {
                        rich.links.push((
                            start,
                            text.len(),
                            Arc::from(href.as_str()),
                            *kind,
                            Arc::from(text[start..].trim_matches(|c| CHIP_PADDING.contains(c))),
                        ));
                    }
                }
                Inline::Break => push(text, rich, "\n", Style::default(), false, link),
                Inline::Image { .. } => rich.contains_images = true,
            }
        }
    }
    let mut rich = FlatBuilder::default();
    let mut text = String::new();
    visit(&mut text, &mut rich, inlines, false);
    rich.links.sort_by_key(|link| (link.0, link.1));
    let mut max_end = 0;
    let link_max_ends: Arc<[usize]> = rich
        .links
        .iter()
        .map(|link| {
            max_end = max_end.max(link.1);
            max_end
        })
        .collect::<Vec<_>>()
        .into();
    let empty = text.trim_matches('\n').is_empty();
    let copy_end = text.trim_end_matches('\n').len();
    SemanticParagraph {
        text: Arc::from(text),
        empty,
        contains_images: rich.contains_images,
        copy_end,
        find_matches: Arc::default(),
        link_max_ends,
        spans: Arc::from(rich.spans),
        decorations: Arc::from(rich.decorations),
        links: Arc::from(rich.links),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const OPTIONS: ParseOptions<'_> = ParseOptions {
        root: None,
        linkify: true,
        find: None,
    };

    #[test]
    fn captures_bounded_chunks_and_does_not_restart_for_new_tokens() {
        let first = Rc::new(json!({"item": {"text": "a".repeat(CAPTURE_BYTES * 4)}}));
        let next = Rc::new(json!({"item": {"text": "b".repeat(CAPTURE_BYTES * 4)}}));
        let mut worker = MarkdownWorker::default();
        assert!(worker.update(OWNER, first.clone(), true, OPTIONS, 0.0, |_| false));
        let capture = worker.capture.as_ref().unwrap();
        assert_eq!(capture.offset, CAPTURE_BYTES);
        assert!(Rc::ptr_eq(&capture.demand.entry, &first));
        assert!(
            worker.is_pending(),
            "final paint must keep the dry-pass capture scheduled"
        );
        assert!(worker.update(OWNER, next.clone(), false, OPTIONS, 0.01, |_| false));
        let capture = worker.capture.as_ref().unwrap();
        assert_eq!(capture.offset, CAPTURE_BYTES * 2);
        assert!(Rc::ptr_eq(&capture.demand.entry, &first));
        let latest = worker.latest.as_ref().unwrap();
        assert!(Rc::ptr_eq(&latest.entry, &next));
        assert!(!latest.live);
        assert_eq!(latest.bytes, CAPTURE_BYTES * 4);
    }

    #[test]
    fn same_length_edits_are_distinct_demands() {
        let first = Demand {
            entry: Rc::new(json!({"item": {"text": "before"}})),
            bytes: 6,
            live: false,
        };
        let replacement = Demand {
            entry: Rc::new(json!({"item": {"text": "after!"}})),
            bytes: 6,
            live: false,
        };
        assert!(!first.same(&replacement));
        assert!(first.same(&first.clone()));
    }

    #[test]
    fn worker_reveal_uses_full_unicode_context_and_flushes_final_source() {
        let text = "prefix 👩🏽‍💻 suffix";
        assert_eq!(revealed_end(text, "prefix 👩".len(), true), "prefix ".len());
        assert_eq!(revealed_end(text, 1, false), text.len());
        let trailing = "complete 🇦";
        assert_eq!(
            revealed_end(trailing, trailing.len(), true),
            "complete ".len()
        );
        assert_eq!(
            revealed_end(trailing, trailing.len(), false),
            trailing.len()
        );
        let followed = "🇦 rest";
        assert_eq!(revealed_end(followed, "🇦".len(), true), "🇦".len());
    }

    #[test]
    fn captured_tail_preserves_markdown_and_graphemes_across_slices() {
        let prefix = "첫 문단\n\n";
        let tail = "**두 번째** 문단 e\u{301} 끝";
        for chunks in [vec![tail], vec!["**두 ", "번째** 문단 e", "\u{301} 끝"]] {
            let (result, receive) = mpsc::sync_channel(1);
            let bytes = prefix.len() + tail.len();
            parse_request(ParseRequest {
                revision: ParseRevision {
                    revision: 2,
                    epoch: 1,
                    reveal_bytes: bytes,
                    live: false,
                    inline: InlinePreparation::Background,
                    start: prefix.len(),
                    replaces_previous: false,
                    fence: None,
                },
                root: None,
                linkify: true,
                find: None,
                result,
                chunks: chunks.into_iter().map(str::to_owned).collect(),
                bytes,
            });
            let Ok(parsed) = receive.try_recv().unwrap() else {
                panic!("plain tail must not request a full parse")
            };
            assert_eq!(parsed.tail.blocks, model::parse(tail, None, true));
        }
    }

    #[test]
    fn semantic_text_and_ranges_preserve_utf8_and_nested_styles() {
        let inlines = vec![
            Inline::Text {
                text: "é ".into(),
                style: Style {
                    bold: true,
                    ..Style::default()
                },
            },
            Inline::Link {
                href: "file.rs".into(),
                kind: FileLinkSourceType::Markdown,
                children: vec![Inline::Code {
                    text: "👩🏽‍💻".into(),
                    style: Style {
                        strike: true,
                        ..Style::default()
                    },
                }],
            },
            Inline::Break,
            Inline::Text {
                text: "終".into(),
                style: Style::default(),
            },
        ];
        let rich = flatten(&inlines);
        let pad = CHIP_PADDING;
        assert_eq!(&*rich.text, format!("é {pad}👩🏽‍💻{pad}\n終"));
        assert_eq!(
            rich.spans.iter().map(|span| span.len).sum::<usize>(),
            rich.text.len()
        );
        let start = "é ".len() + pad.len();
        let end = start + "👩🏽‍💻".len();
        let decoration = rich.decorations[0];
        assert_eq!((decoration.start, decoration.end), (start, end));
        assert!(decoration.code && decoration.style.strike);
        // The link covers the chip's padding; its text does not.
        assert_eq!(
            (rich.links[0].0, rich.links[0].1),
            ("é ".len(), end + pad.len())
        );
        assert_eq!(&*rich.links[0].4, "👩🏽‍💻");
        assert_eq!(&*rich.links[0].2, "file.rs");
        assert!(rich.spans[2].code && rich.spans[2].link && rich.spans[2].style.strike);
    }

    #[test]
    fn semantic_index_covers_nested_blocks_cells_and_image_segments() {
        let blocks = model::parse(
            "# Heading\n\n> quoted\n\n- item\n\n| column |\n| --- |\n| cell |\n\nbefore ![alt](image.png) after",
            None,
            false,
        );
        let mut paragraphs = HashMap::new();
        collect_blocks(&blocks, &mut paragraphs, &mut HashMap::new());
        let Block::Paragraph(inlines) = blocks.last().unwrap() else {
            panic!("expected mixed image paragraph");
        };
        assert!(paragraphs[&ParagraphKey::of(inlines)].contains_images);
        for text in [
            "Heading", "quoted", "item", "column", "cell", "before ", " after",
        ] {
            assert!(
                paragraphs.values().any(|rich| &*rich.text == text),
                "missing {text:?}"
            );
        }
    }

    #[test]
    fn publication_is_exact_and_candidate_blocks_new_capture() {
        let entry = Rc::new(json!({"item": {"text": "latest"}}));
        let snapshot = Rc::new(ParsedSnapshot {
            revision: 7,
            epoch: 0,
            source: message("old"),
            replaces_previous: false,
            find_pattern: None,
            inline: InlinePreparation::Background,
            prefix: None,
            stable_end: 0,
            tail: Rc::new(ParsedChunk {
                blocks: Rc::new(Vec::new()),
                codes: HashMap::new(),
                paragraphs: HashMap::new(),
            }),
        });
        let mut worker = MarkdownWorker {
            owner: Some(("row".into(), "host".into(), "agent".into())),
            linkify: true,
            candidate: Some(snapshot.clone()),
            ..MarkdownWorker::default()
        };
        assert!(worker.update(OWNER, entry, false, OPTIONS, 0.0, |_| false));
        assert!(worker.capture.is_none());
        assert!(worker.parser.is_none());
        assert!(!worker.publish(6));
        assert!(worker.publish(7));
        assert!(Rc::ptr_eq(&worker.published().unwrap(), &snapshot));
        assert!(worker.candidate().is_none());
        assert!(
            worker.is_pending(),
            "publishing an older candidate must still schedule latest demand"
        );
    }

    #[test]
    fn owner_context_and_query_changes_advance_epoch_without_ui_parsing() {
        let entry = Rc::new(json!({"item": {"text": "a".repeat(CAPTURE_BYTES * 8)}}));
        let mut worker = MarkdownWorker::default();
        worker.update(OWNER, entry.clone(), false, OPTIONS, 0.0, |_| false);
        let first = worker.epoch();
        worker.update(
            ("row", "other-host", "agent"),
            entry.clone(),
            false,
            OPTIONS,
            0.0,
            |_| false,
        );
        assert_ne!(worker.epoch(), first);
        let second = worker.epoch();
        let pattern = model::find_pattern("a").unwrap();
        worker.update(
            ("row", "other-host", "agent"),
            entry,
            false,
            ParseOptions {
                find: Some(&pattern),
                ..OPTIONS
            },
            0.0,
            |_| false,
        );
        assert_ne!(worker.epoch(), second);
        assert!(worker.candidate().is_none());
        assert!(worker.published().is_none());
        assert!(worker.parser.is_none());
        assert_eq!(worker.capture.as_ref().unwrap().offset, CAPTURE_BYTES);
    }

    #[test]
    fn code_and_full_paragraph_semantics_are_uncapped() {
        let text = "é漢👩🏽‍💻".repeat(10_000);
        let blocks = model::parse(&text, None, false);
        let mut paragraphs = HashMap::new();
        let mut codes = HashMap::new();
        collect_blocks(&blocks, &mut paragraphs, &mut codes);
        assert_eq!(blocks.len(), 1);
        let paragraph = paragraphs.values().next().unwrap();
        assert_eq!(paragraph.text.as_ref(), text.as_str());
        let code = vec![Block::Code {
            lang: String::new(),
            text: text.clone(),
            diff: None,
        }];
        collect_blocks(&code, &mut paragraphs, &mut codes);
        let Block::Code { text: source, .. } = &code[0] else {
            unreachable!()
        };
        let prepared = codes.get(&(source.as_ptr() as usize)).unwrap();
        assert_eq!(&*prepared.text, text);
        assert_eq!(prepared.spans[0].len, text.len());
        assert!(prepared.spans[0].code);
    }

    #[test]
    fn rich_reply_worker_indexes_hidden_bodies_and_keeps_multifile_patch_copy_exact() {
        use super::super::directives::LineKind;
        let patch = "--- a/old.rs\n+++ /dev/null\n@@ -1 +0,0 @@\n-안녕\n--- a/a.rs\n+++ b/new.rs\n@@ -3 +3 @@\n+added  \n";
        let source = format!(":::fold See **patch**\n```patch\n{patch}\n```\n:::\n");
        let find = Regex::new("patch|added").unwrap();
        let part = parse_part(
            &source,
            &ParseOptions {
                find: Some(&find),
                ..OPTIONS
            },
        );
        let [Block::Section { title, blocks, .. }] = part.blocks.as_slice() else {
            panic!("expected fold")
        };
        assert_eq!(
            &*part.paragraphs[&ParagraphKey::of(title)].find_matches,
            &[(4, 9)]
        );
        let [
            Block::Code {
                text,
                diff: Some(diff),
                ..
            },
        ] = blocks.as_slice()
        else {
            panic!("expected patch")
        };
        assert_eq!(
            diff.files,
            [Some("old.rs".to_owned()), Some("new.rs".to_owned())]
        );
        let line = diff
            .lines
            .iter()
            .find(|line| line.kind == LineKind::Added)
            .unwrap();
        assert_eq!(&text[line.bytes.clone()], "+added  \n");
        let code = &part.codes[&(text.as_ptr() as usize)];
        assert_eq!(&code.text[..code.copy_end], patch);
        assert_eq!(code.find_matches.len(), 1);
        assert!(
            matches!(model::parse("```diff explicit.rs\n+++ b/other.rs\n```", None, false).as_slice(),
            [Block::Code { diff: Some(diff), .. }] if diff.files[0].as_deref() == Some("explicit.rs"))
        );
    }

    #[test]
    fn code_copy_preserves_blank_lines_from_fenced_source() {
        let blocks = model::parse("```text\né漢 \n\n```\n", None, false);
        let mut codes = HashMap::new();
        collect_blocks(&blocks, &mut HashMap::new(), &mut codes);
        let code = codes.values().next().unwrap();
        // The fence's last line break ends the code; its blank last line stays.
        assert_eq!(&code.text[..code.copy_end], "é漢 \n");
    }

    const OWNER: (&str, &str, &str) = ("row", "host", "agent");

    fn message(text: &str) -> Rc<Value> {
        Rc::new(json!({"item": {"text": text}}))
    }

    #[test]
    fn short_history_is_exact_on_first_preparation_and_reuses_the_published_row() {
        let source = "# Completed\n\n**한국어** 🇦";
        let entry = message(source);
        let mut worker = MarkdownWorker::default();
        assert!(
            worker.update(OWNER, entry.clone(), false, OPTIONS, 0.0, |bytes| {
                assert_eq!(bytes, source.len());
                true
            })
        );
        assert!(worker.parser.is_none(), "no parser round trip");
        let first = worker
            .candidate()
            .expect("first preparation exposes a candidate");
        assert_eq!(first.inline, InlinePreparation::History);
        assert!(first.chunks().iter().any(|chunk| {
            chunk
                .paragraphs
                .values()
                .any(|paragraph| paragraph.text.as_ref() == "한국어 🇦")
        }));
        assert!(worker.publish(first.revision));

        // Scrolling back to a warm row consumes neither a reveal step nor
        // a new inline reservation; it keeps the same source/layout identity.
        assert!(
            !worker.update(OWNER, entry.clone(), false, OPTIONS, 1.0, |_| {
                panic!("a settled historical row must not reparse");
            })
        );
        assert!(Rc::ptr_eq(&worker.published().unwrap(), &first));

        let new_owner = ("recycled", "host", "agent");
        let replacement = message("Different completed row");
        worker.update(new_owner, replacement.clone(), false, OPTIONS, 1.0, |_| {
            true
        });
        let next = worker
            .candidate()
            .expect("recycled row uses its own source");
        assert_ne!(next.epoch, first.epoch);
        assert!(Rc::ptr_eq(&next.source, &replacement));
        assert!(worker.published().is_none());
    }

    #[test]
    fn live_burst_publishes_the_full_paragraph_while_the_turn_is_still_running() {
        let mut worker = MarkdownWorker::default();
        worker.update(OWNER, message("a"), true, OPTIONS, 0.0, |_| false);
        assert!(worker.publish(worker.candidate().unwrap().revision));
        let text = format!("a{}", "한글".repeat(1600));
        let grown = message(&text);
        for frame in 0..=6 {
            let now = 1.0 + frame as f64 / 60.0;
            worker.update(OWNER, grown.clone(), true, OPTIONS, now, |_| false);
            if let Some(next) = worker.candidate() {
                assert!(worker.publish(next.revision));
            }
            let published = worker.published().unwrap();
            let shown = &published.tail.paragraphs.values().next().unwrap().text;
            assert!(text.starts_with(shown.as_ref()));
            if frame == 0 {
                assert!(shown.len() > 1 && shown.len() < text.len());
            }
            if frame == 6 {
                assert_eq!(shown.as_ref(), text);
                assert!(!worker.is_pending());
            }
        }
    }

    #[test]
    fn large_open_paragraph_does_not_capture_an_animation_prefix() {
        let mut worker = MarkdownWorker::default();
        worker.update(OWNER, message("a"), true, OPTIONS, 0.0, |_| false);
        assert!(worker.publish(worker.candidate().unwrap().revision));
        let text = "a".repeat(2 * CAPTURE_BYTES);
        worker.update(OWNER, message(&text), true, OPTIONS, 1.0, |_| false);
        let capture = worker.capture.as_ref().unwrap();
        assert_eq!(capture.revision.reveal_bytes, text.len());
        assert_eq!(capture.offset, CAPTURE_BYTES);
    }

    #[test]
    fn completion_releases_the_backlog_at_once() {
        let mut worker = MarkdownWorker::default();
        worker.update(OWNER, message("a"), true, OPTIONS, 0.0, |_| false);
        let grown = message(&"a".repeat(10_000));
        worker.update(OWNER, grown.clone(), true, OPTIONS, 1.0, |_| false);
        assert!(worker.latest.as_ref().unwrap().bytes < 10_000);
        worker.update(OWNER, grown, false, OPTIONS, 1.01, |_| false);
        let latest = worker.latest.as_ref().unwrap();
        assert_eq!((latest.bytes, latest.live), (10_000, false));
    }

    #[test]
    fn text_received_while_hidden_is_shown_whole_on_return() {
        let mut worker = MarkdownWorker::default();
        worker.update(OWNER, message("a"), true, OPTIONS, 0.0, |_| false);
        // Hidden: no preparation pass ran while the text arrived.
        worker.release_backlog();
        let hidden = message(&"a".repeat(5000));
        worker.update(OWNER, hidden, true, OPTIONS, 60.0, |_| false);
        assert_eq!(worker.latest.as_ref().unwrap().bytes, 5000);
        // Growth the reader watches is paced again.
        let next = message(&"a".repeat(6000));
        worker.update(OWNER, next, true, OPTIONS, 60.02, |_| false);
        let bytes = worker.latest.as_ref().unwrap().bytes;
        assert!(bytes > 5000 && bytes < 6000, "{bytes}");

        worker.release_backlog();
        let large = message(&"a".repeat(50_000));
        worker.update(OWNER, large, true, OPTIONS, 120.0, |_| false);
        assert_eq!(worker.latest.as_ref().unwrap().bytes, 50_000);
        let next = message(&"a".repeat(60_000));
        worker.update(OWNER, next, true, OPTIONS, 120.02, |_| false);
        assert_eq!(worker.latest.as_ref().unwrap().bytes, 60_000);
    }

    #[test]
    fn background_parse_keeps_frames_scheduled_until_its_result_is_published() {
        let source = "# Title\n\nparagraph\n\n- item";
        let complete = message(source);
        let mut worker = MarkdownWorker::default();
        // An exhausted frame allowance falls back to the worker pool.
        assert!(worker.update(OWNER, complete.clone(), false, OPTIONS, 0.0, |_| false));
        assert!(worker.active.is_some() && worker.candidate.is_none());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while worker.candidate.is_none() {
            assert!(
                worker.is_pending(),
                "the final paint must schedule a frame while the parse is in flight"
            );
            assert!(
                std::time::Instant::now() < deadline,
                "the parser result never arrived"
            );
            #[cfg(not(target_arch = "wasm32"))]
            std::thread::sleep(std::time::Duration::from_millis(1));
            #[cfg(target_arch = "wasm32")]
            crate::common::background::run_queued(std::time::Duration::ZERO);
            // The next frame's preparation pass collects the result; no other event is needed.
            assert!(worker.update(OWNER, complete.clone(), false, OPTIONS, 0.0, |_| false));
        }
        let revision = worker.candidate().unwrap().revision;
        assert!(
            worker.is_pending(),
            "an unpublished candidate still needs its layout passes"
        );
        assert!(worker.publish(revision));
        assert!(!worker.is_pending());
        assert!(
            !worker.update(OWNER, complete, false, OPTIONS, 0.0, |_| false),
            "a published document stops scheduling frames"
        );
        assert_eq!(worker.published().unwrap().source_text(), source);
    }

    fn append_inline(
        worker: &mut MarkdownWorker,
        source: &str,
        options: ParseOptions<'_>,
    ) -> Rc<ParsedSnapshot> {
        let root = options.root;
        let linkify = options.linkify;
        worker.release_backlog();
        worker.update(OWNER, message(source), true, options, 0.0, |_| false);
        let snapshot = worker.candidate().expect("inline snapshot");
        let rendered: Vec<_> = snapshot
            .chunks()
            .iter()
            .flat_map(|chunk| chunk.blocks.iter().cloned())
            .collect();
        let visible = trim_incomplete_trailing_cluster(source);
        assert_eq!(
            rendered,
            model::parse(visible, root, linkify),
            "{visible:?}"
        );
        assert!(worker.publish(snapshot.revision));
        snapshot
    }

    #[test]
    fn streaming_emoji_and_definition_lists_reuse_only_safe_prefixes() {
        let mut worker = MarkdownWorker::default();
        let first = "old\n\n:rocket: go\n\nTerm\n: one\n\nNext";
        let a = append_inline(&mut worker, first, OPTIONS);
        assert_eq!(a.stable_end, "old\n\n:rocket: go\n\n".len());
        let b = append_inline(&mut worker, &format!("{first}\n: two\n\nplain"), OPTIONS);
        assert!(Rc::ptr_eq(&a.chunks()[0].blocks, &b.chunks()[0].blocks));
        let c = append_inline(
            &mut worker,
            &format!("{first}\n: two\n\nplain\n\nlast"),
            OPTIONS,
        );
        assert!(c.stable_end > b.stable_end);
    }

    #[test]
    fn find_crosses_chip_boundaries_and_returns_exact_layout_bytes() {
        let source = "前<kbd>Ctrl</kbd>+`P`後";
        for query in ["前Ctrl+P後", "Ctrl", "+P", "P後"] {
            let pattern = model::find_pattern(query).unwrap();
            let part = index_blocks(model::parse(source, None, false), Some(&pattern));
            let rich = part.paragraphs.values().next().unwrap();
            assert_eq!(model::find_match_count(source, query), 1);
            let &[(start, end)] = rich.find_matches.as_ref() else {
                panic!("{rich:?}")
            };
            let selected = &rich.text[start..end];
            assert_eq!(selected.replace(CHIP_PADDING, ""), query);
            assert!(!selected.starts_with(CHIP_PADDING) && !selected.ends_with(CHIP_PADDING));
        }
    }

    #[test]
    fn later_footnotes_renumber_a_previously_stable_prefix() {
        let mut worker = MarkdownWorker::default();
        let first = "old[^a] then[^b]\n\nmore\n\nlast";
        append_inline(&mut worker, first, OPTIONS);
        let second = format!("{first}\n\n[^b]: B\n\n");
        append_inline(&mut worker, &second, OPTIONS);
        let snapshot = append_inline(&mut worker, &format!("{second}[^a]: A\n\n"), OPTIONS);
        let mut texts = Vec::new();
        for chunk in snapshot.chunks() {
            model::text_blocks(&chunk.blocks, &mut texts);
        }
        assert_eq!(texts, ["old1 then2", "more", "last", "A", "B"]);
    }

    #[test]
    fn streamed_fences_keep_split_delimiters_unicode_and_blank_lines_exact() {
        for source in [
            "소개\n```rust\nlet x: Vec<한> = vec![];\n\n👩🏽‍💻\n```\n끝",
            "  ~~~~patch a.rs\r\n  +한글\r\n\t+more\r\n  ~~~\r\n  ~~~~  \r\nend",
            "````md\n:::tip\n[x]: y\n<b>é</b>\n```\n````not closed\n\n````\n",
            "```text\n\n\none\n``` \t\n```\n~~~rust\nfn b() {}\n~~~\n",
            "- first\n\n  ```rust\n  let nested = 1;\n  ```\n\nnext",
        ] {
            let mut worker = MarkdownWorker::default();
            for (offset, ch) in source.char_indices() {
                append_inline(&mut worker, &source[..offset + ch.len_utf8()], OPTIONS);
            }
        }
    }

    #[test]
    fn open_fence_captures_only_the_unfinished_line_and_new_bytes() {
        let mut worker = MarkdownWorker::default();
        let lines = "let a = b < c;\n".repeat(800);
        let head = format!("heading\n\n```rs\n{lines}");
        let source = format!("{head}let x = ");
        let published = append_inline(&mut worker, &source, OPTIONS);
        let old = published.tail.codes.values().next().unwrap();
        let grown = format!("{source}{}", "한".repeat(CAPTURE_BYTES));
        worker.update(OWNER, message(&grown), true, OPTIONS, 1.0, |_| false);
        let capture = worker.capture.as_ref().expect("bounded capture");
        let revision = &capture.revision;
        let fence = revision.fence.as_ref().unwrap();
        assert!(Arc::ptr_eq(&fence.code, &old.text));
        assert_eq!(revision.start, head.len());
        assert_eq!(fence.complete, lines.len());
        assert_eq!(
            capture.chunks.front().unwrap().as_str(),
            &grown[head.len()..capture.offset]
        );
    }

    #[test]
    fn resumed_fence_keeps_one_find_copy_and_language_owner_then_freezes_on_close() {
        let mut worker = MarkdownWorker::default();
        let pattern = model::find_pattern("첫 second").unwrap();
        let options = || ParseOptions {
            find: Some(&pattern),
            ..OPTIONS
        };
        let prefix = "See `a < b`\n\n";
        let start = format!("{prefix}```rust title\nlet a: Vec<u8>;\n첫\nsec");
        let a = append_inline(&mut worker, &start, options());
        let next = format!("{start}ond\n\n``");
        let b = append_inline(&mut worker, &next, options());
        assert!(Rc::ptr_eq(
            a.prefix.as_ref().unwrap(),
            b.prefix.as_ref().unwrap()
        ));
        let closed = format!("{next}`\n");
        let c = append_inline(&mut worker, &closed, options());
        assert_eq!(c.stable_end, closed.len());
        let chunk = &c.prefix.as_ref().unwrap().chunk;
        let [Block::Code { lang, text, .. }] = chunk.blocks.as_slice() else {
            panic!("fence must remain a single block")
        };
        assert_eq!(lang, "rust");
        let rich = &chunk.codes[&(text.as_ptr() as usize)];
        assert_eq!(&rich.text[..rich.copy_end], "let a: Vec<u8>;\n첫\nsecond\n");
        let &[(from, to)] = rich.find_matches.as_ref() else {
            panic!("one match across the reused line boundary")
        };
        assert_eq!(&rich.text[from..to], "첫\nsecond");
        let d = append_inline(&mut worker, &format!("{closed}more"), options());
        assert!(Rc::ptr_eq(chunk, &d.prefix.as_ref().unwrap().chunk));
    }

    #[test]
    fn outside_context_or_replacement_invalidates_a_fence_checkpoint() {
        let source = "[see][ref] [more][two lines]\n\n```html\n[ref]: literal\n<div>\n";
        for suffix in [
            "```\n\n[ref]: src/main.rs",
            "```\n\n[two\nlines]: src/main.rs",
            "```\n\n[ref]:\n  https://example.com",
            "```\n\n<details><summary>summary</summary>\n\nbody\n</details>",
            "```\n\n:::tip\n\nbody\n:::",
        ] {
            let mut worker = MarkdownWorker::default();
            append_inline(&mut worker, source, OPTIONS);
            let full = append_inline(&mut worker, &format!("{source}{suffix}"), OPTIONS);
            assert!(full.prefix.is_none());
            assert!(worker.fence.is_none());
        }
        let mut worker = MarkdownWorker::default();
        append_inline(&mut worker, source, OPTIONS);
        let edited = source.replace("<div>", "<pre>");
        let next = append_inline(&mut worker, &edited, OPTIONS);
        assert!(next.replaces_previous);
    }

    #[test]
    fn incremental_prefix_reuse_matches_full_parse() {
        for revisions in [
            vec![
                "# Heading\n\nstable **bold**\n\nopen",
                "# Heading\n\nstable **bold**\n\nopen tail\n\nnext",
                "# Heading\n\nstable **bold**\n\nopen tail\n\nnext 👩🏽‍💻\n\nlast",
            ],
            vec![
                "[target]\n\nold\n\nnew",
                "[target]\n\nold\n\nnew\n\n[target]: https://example.com",
            ],
            vec![
                "head\n\nbody\n\nlast",
                "head\n\nbody\n\nlast\n\n```rs\nlet a = 1;",
                "head\n\nbody\n\nlast\n\n```rs\nlet a = 1;\n```\n\nend",
            ],
            vec![
                "head\n\nbody\n\nlast",
                "head\n\nbody\n\nlast\n\n<div>\nHTML\n</div>",
            ],
            vec!["head\n\nbody\n\nlast", "edited\n\nbody\n\nlast"],
            vec!["Term\n: first\n\nNext", "Term\n: first\n\nNext\n: second"],
            vec![
                "head\n\n| a | b |\n| - | - |\n| x | y |",
                "head\n\n| a | b |\n| - | - |\n| x | y |\n\nend",
            ],
        ] {
            let mut worker = MarkdownWorker::default();
            let mut previous: Option<Rc<ParsedSnapshot>> = None;
            for (index, source) in revisions.iter().enumerate() {
                worker.release_backlog();
                worker.update(
                    OWNER,
                    message(source),
                    index == 0,
                    OPTIONS,
                    index as f64,
                    |_| false,
                );
                let candidate = worker.candidate().expect("small revision parsed inline");
                let chunks = candidate.chunks();
                let actual: Vec<Block> = chunks
                    .iter()
                    .flat_map(|chunk| chunk.blocks.iter().cloned())
                    .collect();
                assert_eq!(actual, model::parse(source, None, true), "{source}");
                if index == 1 && revisions[0].starts_with("# Heading") {
                    let old = previous.as_ref().unwrap();
                    assert!(
                        Rc::ptr_eq(&old.chunks()[0].blocks, &candidate.chunks()[0].blocks,),
                        "stable blocks must retain paragraph identity"
                    );
                }
                assert!(worker.publish(candidate.revision));
                previous = Some(candidate);
            }
        }
    }
}
