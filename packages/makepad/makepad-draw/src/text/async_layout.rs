//! Exact CPU layout with thread-local fonts and bounded UI glyph hydration.
//!
//! `request` only clones shared source/definition handles. The caller assigns a
//! revision to each source/span snapshot; requests never hash document content.
//! Font registration (including converting dependency bytes to Arc) and loading
//! a previously unseen font face remain indivisible operations. Row/glyph buffer
//! reservation is also an allocator operation, not a claimed wall-clock bound.
use {
    super::{
        cache::vec_bytes,
        color::Color,
        font::{Font, FontId, GlyphId},
        font_family::FontFamilyId,
        fonts::Fonts,
        geom::{Point, Rect, Size},
        layouter::{LaidoutGlyph, LaidoutRow, LaidoutText, LayoutOptions, Layouter, RowGlyphs, Settings, Span},
        loader::{FontDefinition, FontFamilyDefinition},
        source_index::{GlyphIndex, SourceIndex},
        substr::Substr,
    },
    makepad_platform::UiSignal,
    std::{
        cell::{Cell, RefCell},
        collections::{HashMap, VecDeque},
        future::{poll_fn, Future},
        pin::Pin,
        rc::Rc,
        sync::{atomic::{AtomicBool, AtomicU64, Ordering}, Arc, Condvar, Mutex},
        task::{Context, Poll, Waker},
    },
};

const RETIREMENT_BYTES: usize = 32 * 1024 * 1024;
const RETIREMENT_BATCHES: usize = 64;
const GLYPHS_PER_TICK: usize = 4096;
const ROWS_PER_TICK: usize = 128;

// The same layout algorithm runs synchronously for measurements and as a
// worker-local coroutine for AsyncLayout. Never split an OpenType run to meet
// a quota: a call into rustybuzz or one Unicode iterator step is indivisible.
pub(super) struct Budget {
    limit: Cell<usize>,
    remaining: Cell<usize>,
}

impl Budget {
    pub(super) fn unlimited() -> Self { Self::new(usize::MAX) }

    pub(super) fn cooperative(&self) -> bool { self.limit.get() != usize::MAX }

    fn new(limit: usize) -> Self { Self { limit: Cell::new(limit), remaining: Cell::new(limit) } }

    fn reset(&self, limit: usize) {
        self.limit.set(limit);
        self.remaining.set(limit);
    }

    #[inline]
    pub(super) async fn spend(&self, work: usize) {
        if self.limit.get() == usize::MAX { return; }
        if self.remaining.get() < work {
            let mut yielded = false;
            poll_fn(|_| {
                if yielded { return Poll::Ready(()); }
                yielded = true;
                Poll::Pending
            }).await;
        }
        self.remaining.set(self.remaining.get().saturating_sub(work));
    }
}

pub(super) fn immediate<T>(future: impl Future<Output = T>) -> T {
    match std::pin::pin!(future).poll(&mut Context::from_waker(Waker::noop())) {
        Poll::Ready(value) => value,
        Poll::Pending => unreachable!("unlimited layout cannot suspend"),
    }
}

struct RetiredRows {
    batches: VecDeque<(Vec<LaidoutRow>, usize)>,
    bytes: usize,
}

thread_local! {
    static DEFER_LAYOUT_DROP: Cell<bool> = const { Cell::new(false) };
    static RETIRED_ROWS: RefCell<RetiredRows> = const { RefCell::new(RetiredRows {
        batches: VecDeque::new(), bytes: 0,
    }) };
}

pub(super) fn enable_deferred_layout_drop() {
    DEFER_LAYOUT_DROP.with(|enabled| enabled.set(true));
}

pub(super) fn retire_rows(rows: &mut Vec<LaidoutRow>, row_allocations: usize) {
    // Workers have no Fonts/UI and destroy their own local Rc values directly.
    if rows.is_empty() || !DEFER_LAYOUT_DROP.try_with(Cell::get).unwrap_or(false) { return; }
    // A local edit or a small label shouldn't pin its whole source until a tick.
    if rows.len() <= 4 && rows.iter().all(|row| row.glyphs.len() <= 64) { return; }
    let bytes = vec_bytes(rows) + row_allocations;
    let _ = RETIRED_ROWS.try_with(|retired| {
        let mut pending = retired.borrow_mut();
        // Backpressure: dispose this incoming snapshot on its owner instead of
        // growing a backlog or forcing a synchronous drain of older snapshots.
        if pending.batches.len() == RETIREMENT_BATCHES || bytes > RETIREMENT_BYTES - pending.bytes {
            return;
        }
        let wake = pending.batches.is_empty();
        pending.bytes += bytes;
        pending.batches.push_back((std::mem::take(rows), bytes));
        if wake { UiSignal::RETIRED_LAYOUTS.raise(); }
    });
}

/// Drain deferred layout destruction on the owning UI thread without drawing.
/// Returns true when more work remains after at most 4096 glyphs and 128 rows.
/// The caller must schedule another paced drain when true; this function never
/// emits a UI signal. Retiring the first snapshot supplies the initial wakeup.
pub fn collect_retired_layouts() -> bool {
    let mut glyph_budget = GLYPHS_PER_TICK;
    let mut row_budget = ROWS_PER_TICK;
    RETIRED_ROWS.with(|retired| {
        let mut retired = retired.borrow_mut();
        while let Some((rows, _)) = retired.batches.front_mut() {
            while let Some(row) = rows.last_mut() {
                if row_budget == 0 { return true; }
                if !row.glyphs.retire(&mut glyph_budget) { return true; }
                rows.pop();
                row_budget -= 1;
            }
            let (_, bytes) = retired.batches.pop_front().unwrap();
            retired.bytes -= bytes;
        }
        false
    })
}

#[derive(Clone, Debug, Default)]
pub(super) struct FontCatalog {
    pub revision: u64,
    pub fonts: HashMap<FontId, FontDefinition>,
    pub families: HashMap<FontFamilyId, FontFamilyDefinition>,
    pub fallback_requests: Option<Arc<super::fallback::FallbackRequests>>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Key {
    revision: u64,
    fonts: u64,
    options: LayoutOptions,
}

#[derive(Debug)]
struct TransferGlyph {
    origin: Point<f32>,
    font: FontId,
    size: f32,
    color: Option<Color>,
    id: GlyphId,
    cluster: usize,
    advance: f32,
    offset: Size<f32>,
    bounds: Rect<f32>,
}

#[derive(Debug)]
struct TransferRow {
    origin: Point<f32>,
    start: usize,
    end: usize,
    newline: bool,
    width: f32,
    ascender: f32,
    descender: f32,
    line_gap: f32,
    above: f32,
    below: f32,
    glyphs: Vec<TransferGlyph>,
    glyph_index: Arc<GlyphIndex>,
}

#[derive(Debug)]
struct Transfer {
    key: Key,
    text: Arc<str>,
    size: Size<f32>,
    rows: Vec<TransferRow>,
    source_index: Arc<SourceIndex>,
}

impl Transfer {
    // Executed only by the worker. No Font, Rc, rasterizer, or texture escapes.
    async fn from_layout(key: Key, mut text: LaidoutText, budget: &Budget) -> Self {
        let mut rows = Vec::with_capacity(text.rows.len());
        for row in std::mem::take(text.rows.flat_mut()) {
            budget.spend(16).await;
            let mut glyphs = Vec::with_capacity(row.glyphs.len());
            for (index, glyph) in row.glyphs.into_owned().into_iter().enumerate() {
                if index % 256 == 0 { budget.spend(64).await; }
                glyphs.push(TransferGlyph {
                    origin: glyph.origin_in_lpxs,
                    font: glyph.font.id(),
                    size: glyph.font_size_in_lpxs,
                    color: glyph.color,
                    id: glyph.id,
                    cluster: glyph.cluster,
                    advance: glyph.advance_in_ems,
                    offset: glyph.offset_in_ems,
                    bounds: glyph.paint_bounds_in_ems,
                });
            }
            rows.push(TransferRow {
                origin: row.origin_in_lpxs,
                start: row.text.start_in_parent(),
                end: row.text.end_in_parent(),
                newline: row.newline,
                width: row.width_in_lpxs,
                ascender: row.ascender_in_lpxs,
                descender: row.descender_in_lpxs,
                line_gap: row.line_gap_in_lpxs,
                above: row.line_spacing_above_in_lpxs,
                below: row.line_spacing_below_in_lpxs,
                glyph_index: row.glyph_index,
                glyphs,
            });
        }
        Self {
            key,
            text: text.text.parent().clone(),
            size: text.size_in_lpxs,
            source_index: text.source_index.clone(),
            rows,
        }
    }
}

#[derive(Debug, Default)]
struct Mailbox {
    cancelled: AtomicBool,
    requested: Mutex<Option<(Key, usize)>>,
    interrupted: AtomicBool,
    result: Mutex<Option<Transfer>>,
}

impl Mailbox {
    fn accepts(&self, key: Key) -> bool {
        !self.cancelled.load(Ordering::Relaxed)
            && self.requested.lock().unwrap().is_some_and(|(requested, _)| requested == key)
    }
}

#[derive(Debug)]
struct Job {
    owner: u64,
    key: Key,
    text: Arc<str>,
    spans: Arc<Vec<Span>>,
    catalog: Arc<FontCatalog>,
    mailbox: Arc<Mailbox>,
    submitted: Option<std::time::Instant>,
}

const MAX_QUEUED_LAYOUTS: usize = 64;
const MAX_ACTIVE: usize = 4;
const WORK_QUANTUM: usize = 4096;

#[derive(Debug, Default)]
struct Metrics {
    quanta: usize,
    cancelled: usize,
    wait_us: u64,
    cancelled_us: u64,
}

#[derive(Debug, Default)]
struct Queue {
    jobs: VecDeque<Job>,
    garbage: Vec<Transfer>,
    garbage_bytes: usize,
    catalog: u64,
    metrics: Metrics,
    stopped: bool,
}

/// Brings a worker layouter's families in line with `catalog`: new families
/// are defined, families whose font list changed are redefined (dropping the
/// stale loaded family), unchanged ones are left loaded.
fn apply_catalog_families(
    layouter: &mut Layouter,
    applied: &mut HashMap<FontFamilyId, FontFamilyDefinition>,
    catalog: &FontCatalog,
) {
    layouter.set_fallback_requests(catalog.fallback_requests.clone());
    for (&id, definition) in &catalog.families {
        match applied.get(&id) {
            Some(current) if current == definition => continue,
            Some(_) => layouter.redefine_font_family(id, definition.clone()),
            None => layouter.define_font_family(id, definition.clone()),
        }
        applied.insert(id, definition.clone());
    }
}

// Futures never leave the layout thread. A bounded set of in-flight jobs
// shares a shaper and font catalog; no loader borrow crosses a suspension.
struct Active {
    owner: u64,
    key: Key,
    len: usize,
    mailbox: Arc<Mailbox>,
    task: Pin<Box<dyn Future<Output = Option<Transfer>>>>,
    protect_growth: bool,
    tracing: bool,
    cpu_us: u64,
}

impl Active {
    fn current(&self, catalog: u64) -> bool {
        if self.key.fonts != catalog || self.mailbox.cancelled.load(Ordering::Relaxed) { return false; }
        let Some((key, len)) = *self.mailbox.requested.lock().unwrap() else { return false };
        if key == self.key { return true; }
        // A burst can preempt one revision. Let the next captured layout
        // progress round-robin while further growth coalesces behind it.
        // Withdrawal, replacement by a shorter document, resize and catalog
        // changes always preempt, even in that protected quantum sequence.
        if key.fonts == self.key.fonts && key.options == self.key.options && len > self.len {
            if self.protect_growth { return true; }
            self.mailbox.interrupted.store(true, Ordering::Relaxed);
        }
        false
    }
}

struct Worker {
    layouter: Rc<RefCell<Layouter>>,
    applied_families: HashMap<FontFamilyId, FontFamilyDefinition>,
    catalog: Option<u64>,
    active: VecDeque<Active>,
    prefer_active: bool,
    budget: Rc<Budget>,
}

impl std::fmt::Debug for Worker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Worker").field("active", &self.active.len()).finish_non_exhaustive()
    }
}

impl Worker {
    fn new(mut settings: Settings) -> Self {
        settings.loader.rasterizer.grayscale_atlas_size = Size::new(1, 1);
        settings.loader.rasterizer.color_atlas_size = Size::new(1, 1);
        Self {
            layouter: Rc::new(RefCell::new(Layouter::new(settings))),
            applied_families: HashMap::new(), catalog: None,
            active: VecDeque::new(), prefer_active: false,
            budget: Rc::new(Budget::new(WORK_QUANTUM)),
        }
    }

    fn admit(&mut self, job: Job) -> Active {
        let Job { owner, key, text, spans, catalog, mailbox, submitted } = job;
        if self.catalog != Some(key.fonts) {
            let mut layouter = self.layouter.borrow_mut();
            for (&id, definition) in &catalog.fonts {
                if !layouter.is_font_known(id) { layouter.define_font(id, definition.clone()); }
            }
            apply_catalog_families(&mut layouter, &mut self.applied_families, &catalog);
            self.catalog = Some(key.fonts);
        }
        let layouter = self.layouter.clone();
        let destination = mailbox.clone();
        let len = text.len();
        let budget = self.budget.clone();
        let task = Box::pin(async move {
            let text = Layouter::layout_cooperative(&layouter, text.into(), &spans, key.options, &budget).await;
            if !destination.accepts(key) { return None; }
            Some(Transfer::from_layout(key, text, &budget).await)
        });
        Active {
            owner, key, len, task, tracing: submitted.is_some(), cpu_us: 0,
            protect_growth: mailbox.interrupted.swap(false, Ordering::Relaxed), mailbox,
        }
    }

    // A new owner can run before the next long slice, but a continuous supply
    // of new work cannot starve a suspended iterator. Never run two revisions
    // of one owner at once.
    fn take_job(&mut self, queue: &mut Queue) -> Option<Job> {
        if !self.active.is_empty() && (self.prefer_active || self.active.len() >= MAX_ACTIVE) {
            return None;
        }
        let index = queue.jobs.iter().position(|job| !self.active.iter().any(|a| a.owner == job.owner))?;
        queue.jobs.remove(index)
    }

    fn advance(&mut self, job: Option<Job>, catalog: u64, quantum: usize) -> Metrics {
        let mut metrics = Metrics::default();
        self.prefer_active = job.is_some();
        let mut active = if let Some(job) = job {
            if let Some(start) = job.submitted { metrics.wait_us = start.elapsed().as_micros() as u64; }
            if job.key.fonts != catalog || !job.mailbox.accepts(job.key) {
                metrics.cancelled = 1;
                return metrics;
            }
            self.admit(job)
        } else if let Some(active) = self.active.pop_front() {
            active
        } else {
            return metrics;
        };
        if active.current(catalog) {
            self.budget.reset(quantum);
            let start = active.tracing.then(std::time::Instant::now);
            let poll = active.task.as_mut().poll(&mut Context::from_waker(Waker::noop()));
            if let Some(start) = start { active.cpu_us += start.elapsed().as_micros() as u64; }
            metrics.quanta = 1;
            match poll {
                Poll::Pending => {
                    self.active.push_back(active);
                    return metrics;
                }
                Poll::Ready(Some(result)) if active.mailbox.accepts(active.key) => {
                    let old = active.mailbox.result.lock().unwrap().replace(result);
                    drop(old);
                    return metrics;
                }
                Poll::Ready(_) => (),
            }
        }
        metrics.cancelled = 1;
        metrics.cancelled_us = active.cpu_us;
        metrics
    }
}

impl Queue {
    fn account(&mut self, metrics: Metrics) {
        self.metrics.quanta = self.metrics.quanta.saturating_add(metrics.quanta);
        self.metrics.cancelled = self.metrics.cancelled.saturating_add(metrics.cancelled);
        self.metrics.wait_us = self.metrics.wait_us.saturating_add(metrics.wait_us);
        self.metrics.cancelled_us = self.metrics.cancelled_us.saturating_add(metrics.cancelled_us);
    }
}

#[derive(Debug)]
pub(super) struct Service {
    state: Arc<(Mutex<Queue>, Condvar)>,
    /// Without threads (the web build) the worker lives on the UI thread and
    /// `AsyncLayout::poll` advances one cooperative quantum.
    #[cfg(target_arch = "wasm32")]
    worker: RefCell<Worker>,
}

impl Service {
    #[cfg(not(target_arch = "wasm32"))]
    fn new(settings: Settings) -> Arc<Self> {
        let state = Arc::new((Mutex::new(Queue::default()), Condvar::new()));
        let worker_state = state.clone();
        std::thread::Builder::new().name("makepad-exact-layout".into()).spawn(move || {
            let mut worker = Worker::new(settings);
            let mut metrics = Metrics::default();
            loop {
                let (job, garbage, catalog) = {
                    let (lock, wake) = &*worker_state;
                    let mut queue = lock.lock().unwrap();
                    queue.account(metrics);
                    while worker.active.is_empty() && queue.jobs.is_empty() && queue.garbage.is_empty() && !queue.stopped {
                        queue = wake.wait(queue).unwrap();
                    }
                    if queue.stopped { return; }
                    queue.garbage_bytes = 0;
                    (worker.take_job(&mut queue), std::mem::take(&mut queue.garbage), queue.catalog)
                };
                drop(garbage);
                metrics = worker.advance(job, catalog, WORK_QUANTUM);
            }
        }).expect("failed to start exact text layout worker");
        Arc::new(Self { state })
    }

    #[cfg(target_arch = "wasm32")]
    fn new(settings: Settings) -> Arc<Self> {
        Arc::new(Self { state: Arc::default(), worker: RefCell::new(Worker::new(settings)) })
    }

    /// Advance at most one bounded quantum per web poll, not a document.
    #[cfg(target_arch = "wasm32")]
    fn run_next(&self, glyphs: usize, rows: usize) {
        if glyphs == 0 || rows == 0 { return; }
        let mut worker = self.worker.borrow_mut();
        let (job, catalog) = {
            let mut queue = self.state.0.lock().unwrap();
            (worker.take_job(&mut queue), queue.catalog)
        };
        let quantum = WORK_QUANTUM.min(glyphs).min(rows.saturating_mul(32));
        let metrics = worker.advance(job, catalog, quantum);
        let mut queue = self.state.0.lock().unwrap();
        queue.account(metrics);
    }

    pub(super) fn take_metrics(&self) -> (usize, usize, u64, u64) {
        let metrics = std::mem::take(&mut self.state.0.lock().unwrap().metrics);
        (metrics.quanta, metrics.cancelled, metrics.wait_us, metrics.cancelled_us)
    }

    pub(super) fn invalidate_catalog(&self, revision: u64) {
        let mut queue = self.state.0.lock().unwrap();
        queue.catalog = revision;
        let removed = queue.jobs.len();
        queue.jobs.clear();
        queue.metrics.cancelled = queue.metrics.cancelled.saturating_add(removed);
        drop(queue);
        #[cfg(target_arch = "wasm32")]
        self.worker.borrow_mut().active.clear();
    }

    fn submit(&self, job: Job) -> Result<(), Job> {
        let (lock, wake) = &*self.state;
        let mut queue = lock.lock().unwrap();
        queue.catalog = queue.catalog.max(job.key.fonts);
        queue.jobs.retain(|waiting| !waiting.mailbox.cancelled.load(Ordering::Relaxed));
        if let Some(waiting) = queue.jobs.iter_mut().find(|waiting| waiting.owner == job.owner) {
            *waiting = job;
            queue.metrics.cancelled = queue.metrics.cancelled.saturating_add(1);
        } else {
            if queue.jobs.len() >= MAX_QUEUED_LAYOUTS { return Err(job); }
            queue.jobs.push_back(job);
        }
        wake.notify_one();
        Ok(())
    }

    fn withdraw(&self, owner: u64) {
        #[cfg(target_arch = "wasm32")]
        self.worker.borrow_mut().active.retain(|job| job.owner != owner);
        self.state.0.lock().unwrap().jobs.retain(|job| job.owner != owner);
    }

    fn retire(&self, transfer: Transfer) {
        // Without a worker there may never be another poll to release garbage.
        if cfg!(target_arch = "wasm32") { return; }
        let bytes = transfer.text.len() + vec_bytes(&transfer.rows)
            + transfer.source_index.retained_bytes() + transfer.source_index.row_allocations;
        let (lock, wake) = &*self.state;
        let mut queue = lock.lock().unwrap();
        if queue.garbage.len() == RETIREMENT_BATCHES || bytes > RETIREMENT_BYTES - queue.garbage_bytes {
            return;
        }
        queue.garbage_bytes += bytes;
        queue.garbage.push(transfer);
        wake.notify_one();
    }
}

impl Drop for Service {
    fn drop(&mut self) {
        let (lock, wake) = &*self.state;
        lock.lock().unwrap().stopped = true;
        wake.notify_one();
    }
}

#[derive(Debug)]
struct Hydration {
    transfer: Transfer,
    text: LaidoutText,
    row: Option<LaidoutRow>,
}

impl Hydration {
    fn new(transfer: Transfer) -> Self {
        Self {
            text: LaidoutText {
                text: Substr::from(transfer.text.clone()),
                size_in_lpxs: transfer.size,
                // Reserve once: incremental pushes never copy all prior rows.
                rows: Vec::with_capacity(transfer.rows.len()).into(),
                source_index: transfer.source_index.clone(),
                editor: None,
            },
            transfer,
            row: None,
        }
    }

    fn advance(&mut self, mut load_font: impl FnMut(FontId) -> Rc<Font>, glyph_budget: &mut usize, row_budget: &mut usize) -> bool {
        while self.text.rows.len() < self.transfer.rows.len() && *row_budget > 0 {
            let source = &self.transfer.rows[self.text.rows.len()];
            let row = self.row.get_or_insert_with(|| LaidoutRow {
                origin_in_lpxs: source.origin,
                text: self.text.text.substr(source.start..source.end).into(),
                newline: source.newline,
                width_in_lpxs: source.width,
                ascender_in_lpxs: source.ascender,
                descender_in_lpxs: source.descender,
                line_gap_in_lpxs: source.line_gap,
                line_spacing_above_in_lpxs: source.above,
                line_spacing_below_in_lpxs: source.below,
                // Includes the unwrapped giant-row case: no growing Vec copies.
                glyphs: RowGlyphs::new(Vec::with_capacity(source.glyphs.len()), false),
                glyph_index: source.glyph_index.clone(),
            });
            let end = row.glyphs.len().saturating_add(*glyph_budget).min(source.glyphs.len());
            for glyph in &source.glyphs[row.glyphs.len()..end] {
                row.glyphs.owned_mut().push(LaidoutGlyph {
                    origin_in_lpxs: glyph.origin,
                    font: load_font(glyph.font),
                    font_size_in_lpxs: glyph.size,
                    color: glyph.color,
                    id: glyph.id,
                    cluster: glyph.cluster,
                    advance_in_ems: glyph.advance,
                    offset_in_ems: glyph.offset,
                    paint_bounds_in_ems: glyph.bounds,
                });
                *glyph_budget -= 1;
            }
            if row.glyphs.len() != source.glyphs.len() { return false; }
            self.text.rows.flat_mut().push(self.row.take().unwrap());
            *row_budget -= 1;
        }
        self.text.rows.len() == self.transfer.rows.len()
    }
}

/// One caller-owned layout slot. Keep it alive across draws. A revision names an
/// immutable text/span snapshot; changing either requires a different revision.
/// `completed` remains coherent while a newer request is pending. A completion
/// for outdated source, layout options, or font catalog is never published.
#[derive(Debug)]
pub struct AsyncLayout {
    owner: u64,
    service: Option<Arc<Service>>,
    mailbox: Arc<Mailbox>,
    requested: Option<Key>,
    pending_admission: Option<Job>,
    completed_key: Option<Key>,
    completed: Option<Rc<LaidoutText>>,
    hydration: Option<Hydration>,
}

impl Default for AsyncLayout {
    fn default() -> Self {
        static NEXT_OWNER: AtomicU64 = AtomicU64::new(1);
        Self {
            owner: NEXT_OWNER.fetch_add(1, Ordering::Relaxed),
            service: None,
            mailbox: Arc::new(Mailbox::default()),
            requested: None,
            pending_admission: None,
            completed_key: None,
            completed: None,
            hydration: None,
        }
    }
}

impl AsyncLayout {
    pub fn new() -> Self { Self::default() }

    pub fn request(&mut self, fonts: &mut Fonts, revision: u64, text: Arc<str>, spans: Arc<Vec<Span>>, options: LayoutOptions) {
        let settings = fonts.settings;
        let service = fonts.async_service.get_or_insert_with(|| Service::new(settings));
        if let Some(previous) = &self.service {
            assert!(Arc::ptr_eq(previous, service), "AsyncLayout must stay with its Fonts instance");
        } else {
            self.service = Some(service.clone());
        }
        let key = Key { revision, fonts: fonts.catalog.revision, options };
        if self.requested != Some(key) {
            self.discard_hydration();
            self.requested = Some(key);
            if self.completed_key == Some(key) {
                // A resize can return to the already published width before
                // the intermediate request has finished.
                self.withdraw();
                return;
            }
            *self.mailbox.requested.lock().unwrap() = Some((key, text.len()));
            self.pending_admission = Some(Job {
                submitted: fonts.trace_layout.then(std::time::Instant::now),
                owner: self.owner, key, text, spans,
                catalog: fonts.catalog.clone(), mailbox: self.mailbox.clone(),
            });
        }
        self.retry_admission();
    }

    fn withdraw(&mut self) {
        self.pending_admission = None;
        *self.mailbox.requested.lock().unwrap() = None;
        self.mailbox.interrupted.store(false, Ordering::Relaxed);
        self.discard_hydration();
        if let Some(service) = &self.service {
            service.withdraw(self.owner);
            if let Some(result) = self.mailbox.result.lock().unwrap().take() { service.retire(result); }
        }
    }

    fn discard_hydration(&mut self) {
        if let Some(mut hydration) = self.hydration.take() {
            // A partially filled giant row needs the same paced drop as a
            // completed one. Its slot was reserved in Hydration::new.
            if let Some(row) = hydration.row.take() { hydration.text.rows.flat_mut().push(row); }
            self.service.as_ref().unwrap().retire(hydration.transfer);
        }
    }

    fn retry_admission(&mut self) {
        if let Some(job) = self.pending_admission.take() {
            // A full queue returns ownership of every source/span/catalog Arc.
            // The live caller retains its latest demand and retries without
            // rebuilding or hashing any document data.
            self.pending_admission = self.service.as_ref().unwrap().submit(job).err();
        }
    }

    /// Convert no more than these glyph/row counts on the UI thread. Returns true
    /// only when a fully hydrated, exactly current snapshot replaces `completed`.
    /// Poll once per preparation frame while `is_pending()`. The row's own
    /// animation clock covers admission, worker progress and hydration; none
    /// of these transitions should wake unrelated windows or hidden rows.
    pub fn poll(&mut self, fonts: &mut Fonts, max_glyphs: usize, max_rows: usize) -> bool {
        if self.requested.is_some_and(|key| key.fonts != fonts.catalog.revision) {
            self.withdraw();
            return false;
        }
        self.retry_admission();
        #[cfg(target_arch = "wasm32")]
        if let Some(service) = &self.service { service.run_next(max_glyphs, max_rows); }
        let mut glyphs = max_glyphs;
        let mut rows = max_rows;
        if self.hydration.is_none() {
            let result = self.mailbox.result.lock().unwrap().take();
            if let Some(result) = result {
                if self.requested != Some(result.key) || self.completed_key == Some(result.key) {
                    self.service.as_ref().unwrap().retire(result);
                    return false;
                }
                self.hydration = Some(Hydration::new(result));
            }
        }
        let Some(hydration) = &mut self.hydration else { return false };
        if !hydration.advance(|id| fonts.load_font(id), &mut glyphs, &mut rows) {
            return false;
        }
        let hydration = self.hydration.take().unwrap();
        let key = hydration.transfer.key;
        self.service.as_ref().unwrap().retire(hydration.transfer);
        self.completed = Some(Rc::new(hydration.text));
        self.completed_key = Some(key);
        true
    }

    pub fn completed(&self) -> Option<&Rc<LaidoutText>> { self.completed.as_ref() }

    pub fn is_pending(&self) -> bool { self.requested != self.completed_key }
}

impl Drop for AsyncLayout {
    fn drop(&mut self) {
        self.mailbox.cancelled.store(true, Ordering::Relaxed);
        self.withdraw();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::{layouter::Style, selection::{Cursor, Selection}};

    fn fixture() -> (Layouter, Style) {
        let mut settings = Settings::default();
        settings.loader.rasterizer.grayscale_atlas_size = Size::new(1, 1);
        settings.loader.rasterizer.color_atlas_size = Size::new(1, 1);
        let mut layouter = Layouter::new(settings);
        let id = FontId::from(901);
        let family = FontFamilyId::from(902);
        layouter.define_font(id, FontDefinition {
            data: Arc::new(include_bytes!("../../../makepad-widgets/resources/LiberationMono-Regular.ttf").to_vec()),
            index: 0,
            variations: Vec::new(),
            ascender_fudge_in_ems: 0.125,
            descender_fudge_in_ems: -0.0625,
        });
        let fallback = FontId::from(903);
        layouter.define_font(fallback, FontDefinition {
            data: Arc::new(include_bytes!("../../../makepad-widgets/resources/fa-solid-900.ttf").to_vec()),
            index: 0,
            variations: Vec::new(),
            ascender_fudge_in_ems: 0.0,
            descender_fudge_in_ems: 0.0,
        });
        layouter.define_font_family(family, FontFamilyDefinition { font_ids: vec![id, fallback] });
        (layouter, Style { font_family_id: family, font_size_in_pts: 12.0, baseline_shift_in_ems: 0.0, color: Some(Color::RED) })
    }

    fn compare(expected: &LaidoutText, actual: &LaidoutText) {
        assert!(expected.text.shallow_eq(&actual.text));
        assert_eq!(expected.size_in_lpxs, actual.size_in_lpxs);
        assert_eq!(expected.rows.len(), actual.rows.len());
        for (a, b) in expected.rows.iter().zip(&actual.rows) {
            assert!(a.text.shallow_eq(&b.text));
            assert_eq!(a.origin_in_lpxs, b.origin_in_lpxs);
            assert_eq!(a.newline, b.newline);
            assert_eq!([a.width_in_lpxs, a.ascender_in_lpxs, a.descender_in_lpxs, a.line_gap_in_lpxs, a.line_spacing_above_in_lpxs, a.line_spacing_below_in_lpxs],
                [b.width_in_lpxs, b.ascender_in_lpxs, b.descender_in_lpxs, b.line_gap_in_lpxs, b.line_spacing_above_in_lpxs, b.line_spacing_below_in_lpxs]);
            assert_eq!(a.glyphs.len(), b.glyphs.len());
            for (a, b) in a.glyphs.iter().zip(&b.glyphs) {
                assert_eq!(a.origin_in_lpxs, b.origin_in_lpxs);
                assert_eq!(a.font.id(), b.font.id());
                assert_eq!(a.id, b.id);
                assert_eq!(a.cluster, b.cluster);
                assert_eq!(a.color, b.color);
                assert_eq!(a.font_size_in_lpxs, b.font_size_in_lpxs);
                assert_eq!(a.advance_in_ems, b.advance_in_ems);
                assert_eq!(a.offset_in_ems, b.offset_in_ems);
                assert_eq!(a.paint_bounds_in_lpxs(), b.paint_bounds_in_lpxs());
            }
        }
        for (index, _) in expected.text.char_indices() {
            let cursor = Cursor { index, prefer_next_row: true };
            let a = expected.cursor_to_position(cursor);
            let b = actual.cursor_to_position(cursor);
            assert_eq!((a.row_index, a.x_in_lpxs), (b.row_index, b.x_in_lpxs));
            assert_eq!(expected.text_prefix_hash(index), actual.text_prefix_hash(index));
            assert_eq!(expected.word_at(index), actual.word_at(index));
        }
        let selection = Selection { anchor: Cursor { index: 0, prefer_next_row: true }, cursor: Cursor { index: expected.text.len(), prefer_next_row: false } };
        assert_eq!(expected.selection_rects_in_lpxs_clipped(selection, 30.0, 100.0), actual.selection_rects_in_lpxs_clipped(selection, 30.0, 100.0));
    }

    #[test]
    fn worker_catalog_shares_missing_glyph_queue_and_refreshes_negative_epoch() {
        use super::super::fallback::{FallbackRequests, MissingGlyph};
        let family = FontFamilyId::from(902);
        let requests = Arc::new(FallbackRequests::new(vec![family]));
        let mut catalog = FontCatalog::default();
        catalog.fallback_requests = Some(requests.clone());
        let worker_catalog = catalog.clone();
        std::thread::spawn(move || {
            let (mut worker, style) = fixture();
            apply_catalog_families(&mut worker, &mut HashMap::new(), &worker_catalog);
            let text: Substr = "𐐀".into();
            worker.layout_shared(text.clone(), &[Span { style, len: text.len() }], LayoutOptions::default());
        }).join().unwrap();
        let missing = MissingGlyph { family, character: '𐐀' };
        assert_eq!(requests.drain().0, vec![missing]);
        let (mut ui, style) = fixture();
        apply_catalog_families(&mut ui, &mut HashMap::new(), &catalog);
        let text: Substr = "𐐀".into();
        let spans = [Span { style, len: text.len() }];
        ui.layout_shared(text.clone(), &spans, LayoutOptions::default());
        assert!(requests.drain().0.is_empty(), "UI and worker deduplicate the same miss");
        let refreshed = Arc::new(FallbackRequests::new(vec![family]));
        catalog.fallback_requests = Some(refreshed.clone());
        apply_catalog_families(&mut ui, &mut HashMap::new(), &catalog);
        ui.layout_shared(text, &spans, LayoutOptions::default());
        assert_eq!(refreshed.drain().0, vec![missing]);
    }

    #[test]
    fn cached_shapes_report_each_family_and_retry_overflow_on_the_next_drain() {
        use super::super::{fallback::{FallbackRequests, MissingGlyph}, layouter::BorrowedLayoutParams};
        let (mut layouter, style) = fixture();
        let family = style.font_family_id;
        let alias = FontFamilyId::from(904);
        layouter.define_font_family(alias, FontFamilyDefinition {
            font_ids: vec![FontId::from(901), FontId::from(903)],
        });
        let requests = Arc::new(FallbackRequests::new(vec![family, alias]));
        layouter.set_fallback_requests(Some(requests.clone()));
        let missing = MissingGlyph { family, character: '𐐀' };
        let text: Substr = "𐐀𐐀𐐀".into();
        let spans = [Span { style, len: text.len() }];
        for codepoint in 0x4000..0x5000 {
            requests.request(MissingGlyph { family, character: char::from_u32(codepoint).unwrap() });
        }
        layouter.layout_shared(text.clone(), &spans, LayoutOptions::default());
        assert!(requests.drain().1);
        while !requests.drain().0.is_empty() {}
        layouter.layout_shared(text.clone(), &spans, LayoutOptions::default());
        assert_eq!(requests.drain().0, vec![missing]);
        let other = [Span { style: Style { font_family_id: alias, ..style }, len: text.len() }];
        layouter.layout_shared(text.clone(), &other, LayoutOptions::default());
        assert_eq!(requests.drain().0, vec![MissingGlyph { family: alias, ..missing }]);
        let params = BorrowedLayoutParams { text: &text, spans: &spans, options: LayoutOptions::default() };
        layouter.get_or_layout(params);
        assert!(requests.drain().0.is_empty());
        let refreshed = Arc::new(FallbackRequests::new(vec![family]));
        layouter.set_fallback_requests(Some(refreshed.clone()));
        layouter.get_or_layout(params);
        assert_eq!(refreshed.drain().0, vec![missing]);
    }

    #[test]
    fn positioned_marks_survive_hydration_and_extend_visible_ink() {
        let (mut worker, style) = fixture();
        let (mut ui, _) = fixture();
        // Both marks remain separate glyphs in Liberation Mono.
        let source = "X\u{301}g\u{323}";
        let options = LayoutOptions::default();
        let layout = worker.layout_shared(source.into(), &[Span { style, len: source.len() }], options);
        let key = Key { revision: 1, fonts: 1, options };
        let transfer = immediate(Transfer::from_layout(key, layout, &Budget::unlimited()));
        let mut hydration = Hydration::new(transfer);
        let mut glyphs = 4;
        let mut rows = 1;
        assert!(hydration.advance(|id| ui.load_font(id), &mut glyphs, &mut rows));
        let text = &hydration.text;
        let row = &text.rows[0];
        let font = &row.glyphs[0].font;
        let mut buffer = rustybuzz::UnicodeBuffer::new();
        buffer.push_str(source);
        buffer.guess_segment_properties();
        let shaped = rustybuzz::shape(font.rustybuzz_face(), &[], buffer);
        let positions = shaped.glyph_positions();
        assert!(positions[1].y_offset > 0 && positions[3].y_offset < 0);
        for i in [1, 3] {
            let glyph = &row.glyphs[i];
            let delta = positions[i].y_offset as f32 / font.units_per_em() * glyph.font_size_in_lpxs;
            assert_eq!(glyph.paint_origin_in_lpxs().y, -delta);
            let bounds = glyph.paint_bounds_in_lpxs();
            let unshifted = glyph.paint_bounds_in_ems.origin.y * glyph.font_size_in_lpxs;
            assert_eq!(bounds.origin.y, unshifted - delta);
        }
        let top = row.origin_in_lpxs.y + row.glyphs[1].paint_bounds_in_lpxs().origin.y;
        let below = row.glyphs[3].paint_bounds_in_lpxs();
        let bottom = row.origin_in_lpxs.y + (below.origin.y + below.size.height);
        assert_eq!(text.paint_y_bounds(), Some((top, bottom)));
        assert_eq!(text.visible_row_range(top, top), 0..1);
        assert_eq!(text.visible_row_range(bottom, bottom), 0..1);
    }

    #[test]
    fn transferable_geometry_is_send_and_hydrates_exactly_with_tiny_budgets() {
        fn assert_send<T: Send>() {}
        assert_send::<Transfer>();
        assert_send::<Job>();
        let (mut worker, style) = fixture();
        let (mut ui, _) = fixture();
        for (source, wrap) in [
            ("a word.   café\n\ncombining e\u{301} 👩‍💻 日本語\u{a0}joined \u{f002}".repeat(80), true),
            ("unwrapped🙂".repeat(2048), false),
        ] {
            let text: Arc<str> = source.into();
            let spans = [
                Span { style, len: 3 },
                Span { style: Style { font_size_in_pts: 14.0, color: Some(Color::GREEN), ..style }, len: text.len() - 3 },
            ];
            let options = LayoutOptions { wrap, max_width_in_lpxs: Some(143.0), align: 0.25, line_spacing_scale: 1.25, first_row_indent_in_lpxs: 13.0, ..LayoutOptions::default() };
            let expected = worker.layout_shared(text.clone().into(), &spans, options);
            let background_text = text.clone();
            let background_spans = spans.clone();
            let transfer = std::thread::spawn(move || {
                let (layouter, _) = fixture();
                let mut worker = Worker::new(Settings::default());
                worker.layouter = Rc::new(RefCell::new(layouter));
                let mailbox = Arc::new(Mailbox::default());
                let key = Key { revision: 1, fonts: 1, options };
                *mailbox.requested.lock().unwrap() = Some((key, background_text.len()));
                let job = Job {
                    owner: 1, key, text: background_text, spans: Arc::new(background_spans.into()),
                    mailbox: mailbox.clone(), catalog: Arc::default(), submitted: None,
                };
                worker.advance(Some(job), key.fonts, WORK_QUANTUM);
                assert!(mailbox.result.lock().unwrap().is_none(), "one poll consumed a giant layout");
                for _ in 0..16384 {
                    if worker.active.is_empty() { break; }
                    worker.advance(None, key.fonts, WORK_QUANTUM);
                }
                let result = mailbox.result.lock().unwrap().take().expect("layout must resume to completion");
                result
            }).join().unwrap();
            let mut hydration = Hydration::new(transfer);
            loop {
                let before: usize = hydration.text.rows.iter().map(|row| row.glyphs.len()).sum::<usize>() + hydration.row.as_ref().map_or(0, |row| row.glyphs.len());
                let before_rows = hydration.text.rows.len();
                let mut glyphs = 7;
                let mut rows = 2;
                let ready = hydration.advance(|id| ui.load_font(id), &mut glyphs, &mut rows);
                let after: usize = hydration.text.rows.iter().map(|row| row.glyphs.len()).sum::<usize>() + hydration.row.as_ref().map_or(0, |row| row.glyphs.len());
                assert!(after - before <= 7);
                assert!(hydration.text.rows.len() - before_rows <= 2);
                if ready { break; }
            }
            compare(&expected, &hydration.text);
        }
    }

    #[test]
    fn retirement_limits_glyphs_rows_and_retained_sources_without_losing_drains() {
        // Exercise the same owner-thread retirement path as Fonts, isolated
        // from any other tests using the platform's thread-local UI state.
        std::thread::spawn(|| {
            enable_deferred_layout_drop();
            let (mut layouter, style) = fixture();
            let mut retire = |text: Substr| {
                let span = Span { style, len: text.len() };
                let result = layouter.layout_shared(text, &[span], LayoutOptions::default());
                Arc::downgrade(&result.rows[0].glyph_index)
            };
            let giant = retire("a".repeat(GLYPHS_PER_TICK + 1).into());
            assert!(giant.upgrade().is_some());
            assert!(collect_retired_layouts());
            assert!(giant.upgrade().is_some());
            assert!(!collect_retired_layouts());
            assert!(giant.upgrade().is_none());

            let empty = retire("\n".repeat(ROWS_PER_TICK).into());
            assert!(collect_retired_layouts());
            assert!(empty.upgrade().is_some());
            assert!(!collect_retired_layouts());
            assert!(empty.upgrade().is_none());

            // Short slices still keep the whole backing document alive.
            let source = Substr::from("a".repeat(RETIREMENT_BYTES / 8)).substr(..128);
            let first = retire(source.clone());
            for _ in 0..7 { retire(source.clone()); }
            let pressure = retire(source.clone());
            assert!(pressure.upgrade().is_none(), "over-budget snapshots must not accumulate");
            assert!(first.upgrade().is_some());
            assert!(!collect_retired_layouts());
            assert!(first.upgrade().is_none());
            let later = retire(source);
            assert!(later.upgrade().is_some(), "released capacity must be usable again");
            assert!(!collect_retired_layouts());
            assert!(later.upgrade().is_none());
        }).join().unwrap();
    }

    #[test]
    fn prefix_index_preserves_exact_bytes_across_samples() {
        let (mut layouter, style) = fixture();
        let text: Arc<str> = "aé🙂 ".repeat(1800).into();
        let result = layouter.layout_shared(text.clone().into(), &[Span { style, len: text.len() }], LayoutOptions::default());
        let mut hash = 0u64;
        for (index, byte) in text.bytes().enumerate() {
            assert_eq!(result.text_prefix_hash(index), hash);
            hash = hash.wrapping_mul(257).wrapping_add(byte as u64 + 1);
        }
        assert_eq!(result.text_prefix_hash(text.len()), hash);
    }

    #[test]
    fn cooperative_slices_preserve_unicode_geometry_and_preempt_stale_owners() {
        let (mut reference, style) = fixture();
        let mut worker = Worker::new(Settings::default());
        let (layouter, _) = fixture();
        worker.layouter = Rc::new(RefCell::new(layouter));
        let options = LayoutOptions {
            wrap: true, max_width_in_lpxs: Some(94.0), first_row_indent_in_lpxs: 16.0,
            align: 0.75, ..Default::default()
        };
        let job = |owner, text: Arc<str>| {
            let key = Key { revision: 1, fonts: 0, options };
            let mailbox = Arc::new(Mailbox::default());
            *mailbox.requested.lock().unwrap() = Some((key, text.len()));
            Job {
                owner, key, spans: Arc::new(vec![Span { style, len: text.len() }]),
                text, catalog: Arc::default(), mailbox, submitted: None,
            }
        };
        let source: Arc<str> = ("abc\t 가🇰🇷 e\u{301} 👩‍💻 \n\n".repeat(12) + &"x".repeat(1024)).into();
        let first = job(1, source.clone());
        let first_result = first.mailbox.clone();
        let obsolete = job(2, "word ".repeat(4096).into());
        let cancelled = obsolete.mailbox.clone();
        let short = job(3, "OK".into());
        let short_result = short.mailbox.clone();
        let mut queue = Queue::default();
        queue.jobs.extend([first, obsolete, short]);
        let mut slices = 0;
        while !queue.jobs.is_empty() || !worker.active.is_empty() {
            let job = worker.take_job(&mut queue);
            let metrics = worker.advance(job, 0, 512);
            if worker.active.iter().any(|a| a.owner == 2) {
                cancelled.cancelled.store(true, Ordering::Relaxed);
            }
            queue.account(metrics);
            slices += 1;
            if slices == 10 {
                assert_eq!(short_result.result.lock().unwrap().as_ref().unwrap().text.as_ref(), "OK");
                assert!(first_result.result.lock().unwrap().is_none());
                assert_eq!(queue.metrics.cancelled, 1);
            }
            assert!(slices < 10000, "suspended layout failed to advance");
        }
        assert!(cancelled.result.lock().unwrap().is_none());
        let expected = reference.layout_shared(source.clone().into(), &[Span { style, len: source.len() }], options);
        let mut hydrated = Hydration::new(first_result.result.lock().unwrap().take().unwrap());
        let (mut glyphs, mut rows) = (usize::MAX, usize::MAX);
        assert!(hydrated.advance(|id| reference.load_font(id), &mut glyphs, &mut rows));
        compare(&expected, &hydrated.text);
    }

    #[test]
    fn growing_stream_coalesces_after_preemption_but_withdrawal_always_stops_work() {
        let (layouter, style) = fixture();
        let mut worker = Worker::new(Settings::default());
        worker.layouter = Rc::new(RefCell::new(layouter));
        let mailbox = Arc::new(Mailbox::default());
        let job = |revision, words| {
            let key = Key { revision, fonts: 0, options: LayoutOptions {
                wrap: true, max_width_in_lpxs: Some(50.0), ..Default::default()
            }};
            let text: Arc<str> = "abc ".repeat(words).into();
            *mailbox.requested.lock().unwrap() = Some((key, text.len()));
            Job {
                owner: 1, key, spans: Arc::new(vec![Span { style, len: text.len() }]),
                text, catalog: Arc::default(), mailbox: mailbox.clone(), submitted: None,
            }
        };
        worker.advance(Some(job(1, 64)), 0, 128);
        let next = job(2, 65);
        assert_eq!(worker.advance(None, 0, 128).cancelled, 1);
        worker.advance(Some(next), 0, 128);
        let latest = job(3, 66);
        assert_eq!(worker.advance(None, 0, 128).quanta, 1);
        *mailbox.requested.lock().unwrap() = None;
        assert_eq!(worker.advance(None, 0, 128).cancelled, 1);
        assert!(mailbox.result.lock().unwrap().is_none());
        *mailbox.requested.lock().unwrap() = Some((latest.key, latest.text.len()));
        worker.advance(Some(latest), 0, 128);
        for _ in 0..4096 {
            if worker.active.is_empty() { break; }
            worker.advance(None, 0, 128);
        }
        assert_eq!(mailbox.result.lock().unwrap().as_ref().unwrap().key.revision, 3);
    }

    #[test]
    fn queued_owners_keep_fifo_position_and_only_the_latest_revision() {
        let service = Service {
            state: Arc::new((Mutex::new(Queue::default()), Condvar::new())),
            #[cfg(target_arch = "wasm32")]
            worker: RefCell::new(Worker::new(Settings::default())),
        };
        let job = |owner, revision| Job {
            owner, submitted: None,
            key: Key { revision, fonts: 0, options: LayoutOptions::default() },
            text: Arc::from("source"),
            spans: Arc::new(Vec::new()),
            catalog: Arc::new(FontCatalog::default()),
            mailbox: Arc::new(Mailbox::default()),
        };
        service.submit(job(1, 1)).unwrap();
        service.submit(job(2, 1)).unwrap();
        for revision in 2..100 { service.submit(job(1, revision)).unwrap(); }
        let queue = service.state.0.lock().unwrap();
        assert_eq!(queue.jobs.len(), 2);
        assert_eq!((queue.jobs[0].owner, queue.jobs[0].key.revision), (1, 99));
        assert_eq!((queue.jobs[1].owner, queue.jobs[1].key.revision), (2, 1));
    }

    #[test]
    fn full_queue_preserves_demand_and_retries_admission() {
        let service = Arc::new(Service {
            state: Arc::new((Mutex::new(Queue::default()), Condvar::new())),
            #[cfg(target_arch = "wasm32")]
            worker: RefCell::new(Worker::new(Settings::default())),
        });
        let job = |owner| Job {
            owner, submitted: None,
            key: Key { revision: 7, fonts: 0, options: LayoutOptions::default() },
            text: Arc::from("retained source"),
            spans: Arc::new(Vec::new()),
            catalog: Arc::new(FontCatalog::default()),
            mailbox: Arc::new(Mailbox::default()),
        };
        for owner in 0..MAX_QUEUED_LAYOUTS as u64 { service.submit(job(owner)).unwrap(); }
        let mut layout = AsyncLayout::new();
        layout.owner = 1000;
        layout.service = Some(service.clone());
        let demand = job(layout.owner);
        layout.requested = Some(demand.key);
        let source = demand.text.clone();
        layout.pending_admission = Some(demand);
        layout.retry_admission();
        assert!(layout.is_pending());
        assert!(Arc::ptr_eq(&source, &layout.pending_admission.as_ref().unwrap().text));
        assert_eq!(service.state.0.lock().unwrap().jobs.len(), MAX_QUEUED_LAYOUTS);
        // Cancellation pruning opens a slot without dropping the retained demand.
        service.state.0.lock().unwrap().jobs[0].mailbox.cancelled.store(true, Ordering::Relaxed);
        layout.retry_admission();
        assert!(layout.pending_admission.is_none());
        let queue = service.state.0.lock().unwrap();
        assert_eq!(queue.jobs.len(), MAX_QUEUED_LAYOUTS);
        assert_eq!(queue.jobs.back().unwrap().owner, 1000);
        assert!(Arc::ptr_eq(&source, &queue.jobs.back().unwrap().text));
    }

    #[test]
    fn settings_participate_in_completion_identity() {
        let original = Key { revision: 1, fonts: 1, options: LayoutOptions::default() };
        let mut changed = original;
        changed.options.wrap = !changed.options.wrap;
        assert_ne!(original, changed);
        changed = original;
        changed.options.line_spacing_scale = 1.5;
        assert_ne!(original, changed);
        changed = original;
        changed.fonts += 1;
        assert_ne!(original, changed);
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn a_short_revision_overtakes_partial_hydration_of_a_giant_row() {
        let mut cx = makepad_platform::Cx::new(Box::new(|_, _| {}));
        let mut settings = Settings::default();
        settings.loader.rasterizer.grayscale_atlas_size = Size::new(1, 1);
        settings.loader.rasterizer.color_atlas_size = Size::new(1, 1);
        let mut fonts = Fonts::new(&mut cx, settings);
        let font = FontId::from(941);
        let family = FontFamilyId::from(942);
        fonts.define_font(font, FontDefinition {
            data: Arc::new(include_bytes!("../../../makepad-widgets/resources/LiberationMono-Regular.ttf").to_vec()),
            index: 0, variations: Vec::new(), ascender_fudge_in_ems: 0.0, descender_fudge_in_ems: 0.0,
        });
        fonts.define_font_family(family, FontFamilyDefinition { font_ids: vec![font] });
        let style = Style { font_family_id: family, font_size_in_pts: 12.0, baseline_shift_in_ems: 0.0, color: None };
        let mut layout = AsyncLayout::new();
        let mut request = |layout: &mut AsyncLayout, revision, text: Arc<str>| {
            let spans = Arc::new(vec![Span { style, len: text.len() }]);
            layout.request(&mut fonts, revision, text, spans, LayoutOptions::default());
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while layout.mailbox.result.lock().unwrap().is_none() {
                assert!(std::time::Instant::now() < deadline, "worker never produced a layout");
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            layout.poll(&mut fonts, 1, 1)
        };
        assert!(!request(&mut layout, 1, "a".repeat(8192).into()));
        assert!(request(&mut layout, 2, "b".into()), "obsolete glyphs consumed the new frame's budget");
        assert_eq!(layout.completed().unwrap().text.as_str(), "b");
        assert!(!layout.is_pending());
    }

    #[test]
    fn a_family_redefinition_withholds_the_stale_result_and_relayouts_with_new_fonts() {
        let mut cx = makepad_platform::Cx::new(Box::new(|_, _| {}));
        let mut fonts = Fonts::new(&mut cx, Settings::default());
        let definition = |data: &[u8]| FontDefinition {
            data: Arc::new(data.to_vec()),
            index: 0,
            variations: Vec::new(),
            ascender_fudge_in_ems: 0.0,
            descender_fudge_in_ems: 0.0,
        };
        let (mono, sans, family) = (FontId::from(921), FontId::from(922), FontFamilyId::from(923));
        fonts.define_font(mono, definition(include_bytes!("../../../makepad-widgets/resources/LiberationMono-Regular.ttf")));
        fonts.define_font(sans, definition(include_bytes!("../../../makepad-widgets/resources/NotoSans-Regular.ttf")));
        fonts.define_font_family(family, FontFamilyDefinition { font_ids: vec![mono] });
        let text: Arc<str> = "Illuminate".into();
        let spans = Arc::new(vec![Span { style: Style { font_family_id: family, font_size_in_pts: 12.0, baseline_shift_in_ems: 0.0, color: None }, len: text.len() }]);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);

        let mut layout = AsyncLayout::new();
        layout.request(&mut fonts, 1, text.clone(), spans.clone(), LayoutOptions::default());
        while layout.mailbox.result.lock().unwrap().is_none() {
            assert!(std::time::Instant::now() < deadline, "worker never produced a layout");
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        fonts.redefine_font_family(family, FontFamilyDefinition { font_ids: vec![sans, mono] });
        assert!(!layout.poll(&mut fonts, usize::MAX, usize::MAX), "stale catalog revision was published");
        assert!(layout.completed().is_none());

        // The same source revision under the new catalog reaches the worker,
        // which must rebuild the family it already loaded.
        layout.request(&mut fonts, 1, text, spans, LayoutOptions::default());
        while !layout.poll(&mut fonts, usize::MAX, usize::MAX) {
            assert!(std::time::Instant::now() < deadline, "worker never relaid out the redefined family");
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        let completed = layout.completed().unwrap();
        let glyphs: Vec<_> = completed.rows.iter().flat_map(|row| &row.glyphs).collect();
        assert_eq!(glyphs.len(), "Illuminate".len());
        assert!(glyphs.iter().all(|glyph| glyph.font.id() == sans));
    }
}
