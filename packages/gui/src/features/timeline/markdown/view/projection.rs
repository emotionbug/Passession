//! A published assistant owns its source runs and its block positions together.
//! Build them at the row's final origin, never at PortalList's tentative position.
//! Later paints only revisit blocks intersecting the viewport. The complete
//! source remains attached to the canvas even if no block intersects it.
use super::*;

struct Position {
    chunk: usize,
    block: usize,
    top: f64,
    bottom: f64,
    counter: usize,
    seen: usize,
    first_run: usize,
    first_insert: usize,
    path_position: (usize, usize),
    nested: Option<Box<Nested>>,
}

struct ImageScope {
    host: String,
    generation: Option<u64>,
    root: Option<String>,
    occurrence: String,
}

impl ImageScope {
    fn matches(&self, opts: &MdOpts) -> bool {
        self.host == opts.host_id
            && self.generation == images::generation(opts.host_id)
            && self.root.as_deref() == opts.workspace_root
            && self.occurrence == opts.key
    }
}

#[derive(Default)]
pub(super) struct Projection {
    blocks: Vec<Position>,
    runs: Rc<SelectionRuns>,
    origin: DVec2,
    height: f64,
    counter: usize,
    seen: usize,
    find_y: Option<f64>,
    // Text ink is not bounded by line advance. Keep the worst overhang on
    // each side, including when several blocks can paint into the same gap.
    above: f64,
    below: f64,
    diagrams: Vec<usize>,
    diagram_epoch: u64,
    locale: &'static str,
    image_scope: Option<ImageScope>,
    owner: Option<DrawListId>,
    dpi: f64,
    // A published prefix can move into a successor only after publication;
    // while preparing, the previous revision must remain fully selectable.
    extend: Option<PrefixMeasurement>,
}

impl Projection {
    fn visible(&self, top: f64, bottom: f64) -> std::ops::Range<usize> {
        let first = self.blocks.partition_point(|b| b.bottom + self.below < top);
        let end = self
            .blocks
            .partition_point(|b| b.top - self.above <= bottom);
        first.min(end)..end
    }

    fn finish(&self, opts: &mut MdOpts) -> f64 {
        opts.counter = self.counter;
        if let Some(find) = &mut opts.find {
            find.seen = self.seen;
        }
        self.height
    }

    fn extend_from(&mut self, measured: PrefixMeasurement) {
        let n = self.blocks.partition_point(|p| p.chunk < measured.chunks);
        if let Some(first) = self.blocks.get(n) {
            let runs = Rc::make_mut(&mut self.runs);
            runs.truncate(first.first_run);
            runs.inserts.truncate(first.first_insert);
            runs.paths.truncate(first.path_position);
            self.blocks.truncate(n);
            self.diagrams.retain(|&i| i < n);
        }
        self.height = measured.height;
        self.counter = measured.counter;
        self.seen = measured.seen;
    }
}

impl DocumentLayout {
    pub(super) fn inherit_projection(&mut self, previous: &mut Self) {
        if let (Some(prefix), Some(old)) = (&self.prefix, &previous.prefix)
            && Rc::ptr_eq(&prefix.entries, &old.entries)
            && let Some(measure) = old.measured
            && let Some(mut projection) = previous.projection.take()
            && projection.extend.is_none()
        {
            projection.extend = Some(measure);
            self.projection = Some(projection);
        }
    }

    fn chunk(&self, index: usize) -> &Rc<ParsedChunk> {
        self.prefix
            .as_ref()
            .and_then(|prefix| prefix.chunks.get(index))
            .unwrap_or(&self.snapshot.tail)
    }

    fn select_chunk(&self, d: &mut Draw, index: usize) {
        let cache = &mut d.state.markdown_paragraphs;
        let chunk = self.chunk(index);
        cache.snapshot = Some(chunk.clone());
        cache.owner = Some(chunk.blocks.clone());
        cache.entries = if let Some(prefix) = &self.prefix
            && index < prefix.chunks.len()
        {
            prefix.entries.clone()
        } else {
            self.cache.entries.clone()
        };
    }

    fn draw_at(
        &self,
        cx: &mut Cx2d,
        d: &mut Draw,
        opts: &mut MdOpts,
        p: &Position,
        pos: DVec2,
    ) -> f64 {
        self.select_chunk(d, p.chunk);
        opts.counter = p.counter;
        if let Some(find) = &mut opts.find {
            find.seen = p.seen;
        }
        draw_block(
            cx,
            d,
            opts,
            &self.chunk(p.chunk).blocks[p.block],
            pos.x,
            pos.y + p.top,
            self.width,
            self.look.palette.foreground,
            0,
            None,
        )
    }

    // Diagram source and export status can change synchronously on a tap.
    fn diagrams_changed(
        &self,
        cx: &mut Cx2d,
        d: &mut Draw,
        opts: &mut MdOpts,
        projection: &Projection,
    ) -> bool {
        let dry = std::mem::replace(&mut d.kit.dry, true);
        let mut scratch = std::mem::take(d.canvas);
        let find_y = d.state.find_y.take();
        let changed = projection.diagrams.iter().any(|&index| {
            let p = &projection.blocks[index];
            d.canvas.begin(DVec2::default());
            d.canvas.recording = true;
            let h = self.draw_at(cx, d, opts, p, projection.origin);
            d.state.markdown_paragraphs.nested = None;
            let end = projection
                .blocks
                .get(index + 1)
                .map_or(projection.runs.len(), |p| p.first_run);
            let previous = &projection.runs[p.first_run..end];
            p.top + h != p.bottom
                || previous.len() != d.canvas.runs.len()
                || previous.iter().zip(d.canvas.runs.iter()).any(|(a, b)| {
                    a.origin != b.origin
                        || a.clip != b.clip
                        || (!Rc::ptr_eq(&a.laidout, &b.laidout)
                            && a.laidout.text.as_str() != b.laidout.text.as_str())
                })
        });
        d.state.find_y = find_y;
        std::mem::swap(&mut scratch, d.canvas);
        d.kit.dry = dry;
        changed
    }

    fn capture(
        &self,
        cx: &mut Cx2d,
        d: &mut Draw,
        opts: &mut MdOpts,
        pos: DVec2,
        projection: &mut Projection,
    ) {
        let mut gap = 0.0;
        let mut first = 0;
        if let Some(measured) = projection.extend.take() {
            projection.extend_from(measured);
            first = measured.chunks;
            gap = measured.gap;
            if opts
                .find
                .as_ref()
                .is_none_or(|f| f.occurrence >= measured.seen)
            {
                projection.find_y = None;
            }
        }
        projection.locale = crate::common::locale_tag();
        projection.owner = d.result_owner(cx);
        projection.diagram_epoch = crate::features::timeline::mermaid::epoch();
        projection.dpi = cx.current_dpi_factor();
        projection.origin = pos - d.canvas.origin;
        d.state.markdown_paragraphs.has_images = false;
        let origin = std::mem::take(&mut d.canvas.origin);
        let pos = projection.origin;
        std::mem::swap(&mut d.canvas.runs, &mut projection.runs);
        let previous_y = d.state.find_y.take();
        d.kit.dry = true;
        d.canvas.recording = true;
        let tail = self.prefix.as_ref().map_or(0, |p| p.chunks.len());
        for chunk in first..=tail {
            for (block, source) in self.chunk(chunk).blocks.iter().enumerate() {
                let top = projection.height + gap;
                let mut p = Position {
                    chunk,
                    block,
                    top,
                    bottom: top,
                    counter: projection.counter,
                    seen: projection.seen,
                    first_run: d.canvas.runs.len(),
                    first_insert: d.canvas.runs.inserts.len(),
                    path_position: d.canvas.runs.paths.position(),
                    nested: None,
                };
                d.state.markdown_paragraphs.diagram = false;
                let h = self.draw_at(cx, d, opts, &p, pos);
                p.bottom += h;
                p.nested = d.state.markdown_paragraphs.nested.take();
                if d.state.markdown_paragraphs.diagram {
                    projection.diagrams.push(projection.blocks.len());
                }
                for run in &d.canvas.runs[p.first_run..] {
                    if let Some((a, b)) = run.laidout.paint_y_bounds() {
                        let dy = run.origin.y - projection.origin.y;
                        projection.above = projection.above.max(top - dy - a as f64);
                        projection.below = projection.below.max(dy + b as f64 - p.bottom);
                    }
                }
                // Branch and step rails continue through the following gap.
                if matches!(
                    source,
                    Block::Section {
                        kind: Section::Branch { .. } | Section::Step { .. },
                        ..
                    }
                ) {
                    projection.below = projection.below.max(4.0);
                }
                gap = after_block(source, self.look.compact);
                projection.height = p.bottom;
                projection.counter = opts.counter;
                projection.seen = opts.find.as_ref().map_or(0, |f| f.seen);
                projection.blocks.push(p);
            }
        }
        projection.image_scope = d.state.markdown_paragraphs.has_images.then(|| ImageScope {
            host: opts.host_id.to_owned(),
            generation: images::generation(opts.host_id),
            root: opts.workspace_root.map(str::to_owned),
            occurrence: opts.key.to_owned(),
        });
        d.kit.dry = false;
        d.canvas.recording = false;
        d.canvas.origin = origin;
        projection.find_y = projection
            .find_y
            .or_else(|| d.state.find_y.map(|y| y - pos.y));
        d.state.find_y = previous_y;
        std::mem::swap(&mut d.canvas.runs, &mut projection.runs);
    }

    /// None means ordinary preparation or a small, unprojected document.
    pub(super) fn projected(
        &mut self,
        cx: &mut Cx2d,
        d: &mut Draw,
        opts: &mut MdOpts,
        pos: DVec2,
    ) -> Option<f64> {
        if !self.cache.frozen
            || self.cache.pending
            || opts.counter != 0
            || opts.find.as_ref().is_some_and(|find| find.seen != 0)
            || (!d.dry() && (!d.canvas.runs.is_empty() || !d.canvas.clip_stack.is_empty()))
        {
            return None;
        }
        if self.projection.is_none() {
            if d.dry() || d.kit.viewport.is_none() {
                return None;
            }
            let mut count = 0;
            let tail = self.prefix.as_ref().map_or(0, |p| p.chunks.len());
            'count: for i in 0..=tail {
                for block in self.chunk(i).blocks.iter() {
                    count += match block {
                        Block::List { items, .. } | Block::Footnotes(items) => items.len().max(1),
                        Block::Definitions(items) => items.len().max(1),
                        Block::Table { rows, .. } => rows.len(),
                        Block::Quote(blocks) | Block::Section { blocks, .. } => blocks.len().max(1),
                        Block::Panels { panels, .. } => panels.len().max(1),
                        _ => 1,
                    };
                    if count >= MIN_ROWS {
                        break 'count;
                    }
                }
            }
            if count < MIN_ROWS {
                return None;
            }
        }
        // Use the row's idle scratch cache; never clone or clear the large
        // published paragraph map to paint a viewport.
        let cache = &mut d.state.markdown_paragraphs;
        let entries = cache.entries.clone();
        let frozen = std::mem::replace(&mut cache.frozen, true);
        std::mem::swap(&mut cache.images, &mut self.cache.images);
        let changed = cache.images.changed();
        let mut projection = self.projection.take();
        if let Some(old) = &mut projection {
            let moved = !d.dry() && old.origin != pos - d.canvas.origin;
            // Only a change to this document's measured dimensions or error
            // text can invalidate image geometry (including nested rows).
            // Visible replay always binds the current owner and DPI, even
            // when a sharper texture has exactly the previous dimensions.
            let rerouted = old
                .image_scope
                .as_ref()
                .is_some_and(|scope| !scope.matches(opts));
            if rerouted {
                d.state.markdown_paragraphs.images = images::InlineImages::default();
            }
            let refresh = !old.diagrams.is_empty()
                && old.extend.is_none()
                && (old.owner != d.result_owner(cx)
                    || old.dpi != cx.current_dpi_factor()
                    || old.diagram_epoch != crate::features::timeline::mermaid::epoch()
                    || d.dry());
            if old.locale != crate::common::locale_tag()
                || moved
                || rerouted
                || changed
                || (refresh && self.diagrams_changed(cx, d, opts, old))
            {
                projection = None;
            } else if refresh {
                old.owner = d.result_owner(cx);
                old.diagram_epoch = crate::features::timeline::mermaid::epoch();
                old.dpi = cx.current_dpi_factor();
            }
        }
        let height = if d.dry() {
            opts.counter = 0;
            if let Some(find) = &mut opts.find {
                find.seen = 0;
            }
            projection
                .as_ref()
                .filter(|p| p.extend.is_none())
                .map(|p| p.finish(opts))
        } else {
            let fresh = projection.is_none();
            let projection = projection.get_or_insert_with(Box::default);
            if fresh || projection.extend.is_some() {
                self.capture(cx, d, opts, pos, projection);
            }
            if let Some(y) = projection.find_y {
                d.state.find_y.get_or_insert(pos.y + y);
            }
            let visible = d.kit.viewport.map_or(0..projection.blocks.len(), |v| {
                projection.visible(v.pos.y - pos.y, v.pos.y + v.size.y - pos.y)
            });
            std::mem::swap(&mut d.canvas.runs, &mut projection.runs);
            for p in &mut projection.blocks[visible] {
                d.canvas.replay_runs(Some(p.first_run));
                d.state.markdown_paragraphs.nested = p.nested.take();
                self.draw_at(cx, d, opts, p, pos);
                p.nested = d.state.markdown_paragraphs.nested.take();
            }
            d.canvas.replay_runs(None);
            projection.runs = d.canvas.runs.clone();
            Some(projection.finish(opts))
        };
        self.projection = projection;
        let cache = &mut d.state.markdown_paragraphs;
        std::mem::swap(&mut cache.images, &mut self.cache.images);
        cache.entries = entries;
        cache.frozen = frozen;
        cache.owner = None;
        cache.snapshot = None;
        height
    }
}
