//! The monospaced terminal cell grid shared by the execution log output and the
//! interactive terminal: code-font cell metrics, the terminal ANSI palette, styled row
//! painting (backgrounds, find highlights, selection, glyphs, decorations) and the
//! selection model with its touch handles and text actions.

use makepad_widgets::*;
use psess_terminal::{CellStyle, Color, Line};

use super::{links, screen::Screen, stream::Stream};
use crate::common::{UiContext, UiEffect};
use crate::theme::{self, Palette, Typography};

live_design! {
    use link::theme::*;
    use link::shaders::*;
    use crate::theme::*;

    pub WaCellGrid = {{CellGrid}} {
        draw_text: {
            text_style: <PSESS_FONT_MONO> { line_spacing: 1.0 }
        }
        draw_text_bold: {
            text_style: <PSESS_FONT_MONO> { line_spacing: 1.0 }
        }
        // The code font ships no italic face; like the original's synthesized oblique, glyphs
        // shear 0.2 around the bottom of their box.
        draw_text_italic: {
            text_style: <PSESS_FONT_MONO> { line_spacing: 1.0 }
            uniform glyph_shear: float
            fn pixel(self) -> vec4 {
                // DrawText padded the quad before clipping and view transforms.
                // Sample only inside this glyph, never a neighbour in the atlas.
                let pad = self.rect_size.y * self.glyph_shear;
                let x = (self.pos.x * self.rect_size.x - (1.0 - self.pos.y) * pad)
                    / (self.rect_size.x - pad);
                let uv = mix(self.t_min, self.t_max, vec2(clamp(x, 0.0, 1.0), self.pos.y));
                let color = self.sample_glyph(uv);
                if x < 0.0 || x > 1.0 {
                    return vec4(0.0);
                }
                return color;
            }
        }
        draw_cell: {}
    }
}

/// A grid position in presented rows and cell columns.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct CellPos {
    pub row: usize,
    pub col: usize,
}

/// Colours shared by every painted row of one frame.
pub struct GridPaint<'a> {
    pub ansi: [Vec4; 16],
    pub palette: &'a Palette,
}

impl<'a> GridPaint<'a> {
    pub fn new(palette: &'a Palette) -> Self {
        Self {
            ansi: ansi(palette),
            palette,
        }
    }

    /// Foreground and optional background of a styled cell (`_TerminalPalette`): inverse
    /// swaps them, dim halves the foreground alpha.
    pub fn colors(&self, style: &CellStyle) -> (Vec4, Option<Vec4>) {
        let mut fg = color(&self.ansi, style.fg, style.bold).unwrap_or(self.palette.foreground);
        let mut bg = color(&self.ansi, style.bg, false);
        if style.inverse {
            let swapped = bg.unwrap_or(self.palette.surface0);
            bg = Some(fg);
            fg = swapped;
        }
        if style.dim {
            fg.w *= 0.5;
        }
        (fg, bg)
    }

    pub fn selection(&self) -> Vec4 {
        if self.palette.is_dark {
            vec4(1.0, 1.0, 1.0, 0.2)
        } else {
            vec4(0.0, 0.0, 0.0, 0.15)
        }
    }
}

/// The 16 ANSI colours of the current theme.
fn ansi(palette: &Palette) -> [Vec4; 16] {
    let h = crate::features::workspace::identity::rgb;
    if palette.is_dark {
        [
            palette.sidebar,
            h(0xe07070),
            h(0x5dba80),
            h(0xd4a44a),
            h(0x6a9de0),
            h(0xb07ad0),
            h(0x4aabb8),
            h(0xd4d4d8),
            palette.surface3,
            h(0xe89090),
            h(0x7ecf9a),
            h(0xe0be6e),
            h(0x8ab4e8),
            h(0xc49ae0),
            h(0x6ec2cc),
            h(0xf0f0f2),
        ]
    } else {
        [
            h(0x1a1a1e),
            h(0xdc2626),
            h(0x16a34a),
            h(0xca8a04),
            h(0x2563eb),
            h(0x9333ea),
            h(0x0891b2),
            h(0xffffff),
            h(0x3f3f46),
            h(0xef4444),
            h(0x22c55e),
            h(0xf59e0b),
            h(0x3b82f6),
            h(0xa855f7),
            h(0x06b6d4),
            h(0xfafafa),
        ]
    }
}

/// `_TerminalPalette._color`: indexed, 256-color cube, grays and RGB.
fn color(ansi: &[Vec4; 16], color: Color, bold: bool) -> Option<Vec4> {
    match color {
        Color::Default => None,
        Color::Indexed(index) if index < 16 => {
            // xterm.js `drawBoldTextInBrightColors`: bold normal colors brighten.
            let index = if bold && index < 8 { index + 8 } else { index };
            Some(ansi[usize::from(index)])
        }
        Color::Indexed(index) if index < 232 => {
            const STEPS: [f32; 6] = [0.0, 95.0, 135.0, 175.0, 215.0, 255.0];
            let cube = usize::from(index - 16);
            Some(vec4(
                STEPS[cube / 36] / 255.0,
                STEPS[(cube / 6) % 6] / 255.0,
                STEPS[cube % 6] / 255.0,
                1.0,
            ))
        }
        Color::Indexed(index) => {
            let gray = (8 + usize::from(index - 232) * 10) as f32 / 255.0;
            Some(vec4(gray, gray, gray, 1.0))
        }
        Color::Rgb(r, g, b) => Some(vec4(
            f32::from(r) / 255.0,
            f32::from(g) / 255.0,
            f32::from(b) / 255.0,
            1.0,
        )),
    }
}

#[derive(Live, LiveHook, LiveRegister)]
pub struct CellGrid {
    #[live]
    draw_text: DrawText,
    #[live]
    draw_text_bold: DrawText,
    #[live]
    draw_text_italic: DrawText,
    #[live]
    draw_cell: DrawColor,
    /// Cell size for the code font size and theme epoch (font changes) it was measured at.
    #[rust]
    cell: Option<(f64, f64, f64, u64)>,
}

impl CellGrid {
    /// The cell size of the code font size preference (12px default); a theme change (the
    /// code font itself) measures again.
    pub fn measure(&mut self, cx: &mut Cx2d) -> (f64, f64) {
        let px = theme::current_typography().code_font_size;
        let epoch = theme::epoch();
        if let Some((width, height, size, measured)) = self.cell
            && size == px
            && measured == epoch
        {
            return (width, height);
        }
        for drawer in [
            &mut self.draw_text,
            &mut self.draw_text_bold,
            &mut self.draw_text_italic,
        ] {
            drawer.text_style.font_size = Typography::pt(px);
        }
        self.draw_text_italic.set_glyph_shear(cx, 0.2);
        let laid = self
            .draw_text
            .layout(cx, 0.0, 0.0, None, false, Align::default(), "MMMMMMMMMM");
        let width = (f64::from(laid.size_in_lpxs.width) / 10.0).max(4.0);
        // xterm `lineHeight: 1.0`: rows are exactly one cell tall.
        let height = f64::from(laid.size_in_lpxs.height).ceil().max(8.0);
        self.cell = Some((width, height, px, epoch));
        (width, height)
    }

    /// The last measured cell size.
    pub fn cell(&self) -> Option<(f64, f64)> {
        self.cell.map(|(width, height, _, _)| (width, height))
    }

    /// Makepad can append to any earlier batch with matching atlas pages.
    /// Keep backgrounds below all glyphs in this layer, but above prior layers.
    pub fn begin_layer(&mut self, cx: &mut Cx2d) {
        let group = LiveId::unique();
        for vars in [
            &mut self.draw_cell.draw_vars,
            &mut self.draw_text.draw_vars,
            &mut self.draw_text_bold.draw_vars,
            &mut self.draw_text_italic.draw_vars,
        ] {
            vars.set_draw_call_group(group);
        }
        self.draw_cell.new_draw_call(cx);
    }

    pub fn fill(&mut self, cx: &mut Cx2d, rect: Rect, color: Vec4) {
        self.draw_cell.color = color;
        self.draw_cell.draw_abs(cx, rect);
    }

    /// Paints `line` at its absolute row `origin`: backgrounds, find `highlights`
    /// (char ranges, active flag), the selected cell span, glyphs and decorations. Returns the
    /// painted selection rect.
    pub fn draw_line(
        &mut self,
        cx: &mut Cx2d,
        origin: DVec2,
        line: &Line,
        paint: &GridPaint<'_>,
        highlights: &[(usize, usize, bool)],
        selection: Option<(usize, usize)>,
    ) -> Option<Rect> {
        let (width, height) = self.cell().unwrap_or((8.0, 14.0));
        let y = origin.y;
        let cells = |from: usize, count: usize| Rect {
            pos: dvec2(origin.x + from as f64 * width, y),
            size: dvec2(count as f64 * width, height),
        };
        // Backgrounds first.
        let mut col = 0usize;
        for run in &line.runs {
            if let (_, Some(bg)) = paint.colors(&run.style) {
                self.fill(cx, cells(col, run.cells), bg);
            }
            col += run.cells;
        }
        // Find highlights in char offsets, painted under the glyphs.
        for &(start, end, active) in highlights {
            let from = line.columns[start];
            let to = line.cell_end(end - 1);
            let base = if active { paint.ansi[4] } else { paint.ansi[3] };
            self.fill(
                cx,
                cells(from, to - from),
                vec4(base.x, base.y, base.z, if active { 0.45 } else { 0.35 }),
            );
        }
        let mut selected = None;
        if let Some((from, to)) = selection
            && to > from
        {
            let rect = cells(from, to - from);
            self.fill(cx, rect, paint.selection());
            selected = Some(rect);
        }
        // Glyphs, one draw per run.
        let mut col = 0usize;
        for run in &line.runs {
            let style = &run.style;
            let (fg, _) = paint.colors(style);
            let pos = dvec2(origin.x + col as f64 * width, y);
            // SGR 8 (`CellAttr.invisible`): the glyphs and their decorations take a transparent
            // foreground; the cells keep their width, background and selection.
            if style.hidden {
                col += run.cells;
                continue;
            }
            self.draw_glyph(cx, pos, &run.text, style, fg);
            if style.underline {
                self.fill(
                    cx,
                    Rect {
                        pos: dvec2(pos.x, y + height - 1.0),
                        size: dvec2(run.cells as f64 * width, 1.0),
                    },
                    fg,
                );
            }
            // SGR 9 (`TextDecoration.lineThrough`) at the middle of the row.
            if style.strike {
                self.fill(
                    cx,
                    Rect {
                        pos: dvec2(pos.x, (y + height * 0.5).floor()),
                        size: dvec2(run.cells as f64 * width, 1.0),
                    },
                    fg,
                );
            }
            col += run.cells;
        }
        selected
    }

    /// Main rows and cursor overpaint use the same synthetic styles.
    pub fn draw_glyph(
        &mut self,
        cx: &mut Cx2d,
        pos: DVec2,
        text: &str,
        style: &CellStyle,
        color: Vec4,
    ) {
        if style.hidden || text.trim().is_empty() {
            return;
        }
        let drawer = if style.italic {
            &mut self.draw_text_italic
        } else if style.bold {
            &mut self.draw_text_bold
        } else {
            &mut self.draw_text
        };
        drawer.color = color;
        drawer.draw_abs(cx, pos, text);
        if style.bold {
            drawer.draw_abs(cx, pos + dvec2(0.5, 0.0), text);
        }
    }
}

/// Terminal cells may share a column (combining marks) or span two columns.
/// Snap only at complete grapheme boundaries, never in a Hangul/emoji cluster.
pub fn grapheme_column(line: &Line, col: usize, next: bool) -> usize {
    use unicode_segmentation::UnicodeSegmentation;
    let mut chars = 0;
    let cells = line.cell_count();
    for grapheme in line.text.graphemes(true) {
        let start = line.columns.get(chars).copied().unwrap_or(cells);
        chars += grapheme.chars().count();
        let end = line.columns.get(chars).copied().unwrap_or(cells);
        if col < end {
            return if next || col.saturating_sub(start) > end.saturating_sub(col) {
                end
            } else {
                start
            };
        }
    }
    cells
}

/// The text of the selection `start..end` over `lines` (presented rows from `start.row`),
/// logical lines joined like `renderedText`.
pub fn selected_text(lines: &[&Line], start: CellPos, end: CellPos) -> String {
    let mut out = String::new();
    for (index, line) in lines.iter().enumerate() {
        let row = start.row + index;
        if row > end.row {
            break;
        }
        let from = if row == start.row { start.col } else { 0 };
        let to = if row == end.row { end.col } else { usize::MAX };
        out.extend(
            line.text
                .chars()
                .zip(line.columns.iter())
                .filter(|(_, col)| **col >= from && **col < to)
                .map(|(ch, _)| ch),
        );
        if row != end.row && !line.wraps_next {
            out.push('\n');
        }
    }
    out
}

/// Logs end at the last published output row; interactive terminals also expose
/// the rest of the screen and can paste into the PTY.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum GridKind {
    Log,
    Terminal,
}

impl GridKind {
    fn rows(self, screen: &Screen) -> usize {
        if !screen.is_retained() {
            return 0;
        }
        match self {
            Self::Log => screen.line_count().min(screen.total_rows()),
            Self::Terminal => screen.total_rows(),
        }
    }
}

pub struct GridInput<'a> {
    pub owner: Area,
    pub cell: Option<(f64, f64)>,
    pub session: Option<&'a mut Stream>,
    pub scroll: &'a mut ScrollBars,
    pub follow: &'a mut bool,
}

impl GridInput<'_> {
    fn raw_cell(&self, cx: &Cx, abs: DVec2, caret: bool) -> Option<CellPos> {
        let (width, height) = self.cell?;
        let rect = self.owner.rect(cx);
        let (shift, _) = cx.text_selection_viewport(self.owner, rect.pos, rect);
        let local = abs - shift - rect.pos + self.scroll.get_scroll_pos();
        let x = local.x / width;
        Some(CellPos {
            row: (local.y / height).floor() as usize,
            col: (if caret { x.round() } else { x.floor() }) as usize,
        })
    }

    /// Character drags target the nearest caret. Word and line drags use the
    /// cell under the pointer, including the right half of the final glyph.
    fn hit(
        &mut self,
        cx: &Cx,
        abs: DVec2,
        kind: GridKind,
        unit: TextSelectionUnit,
    ) -> Option<(&mut Screen, usize, CellPos)> {
        let caret = unit == TextSelectionUnit::Character;
        let mut pos = self.raw_cell(cx, abs, caret)?;
        let screen = &mut self.session.as_deref_mut()?.screen;
        let rows = kind.rows(screen);
        pos.row = pos.row.min(rows.checked_sub(1)?);
        if caret {
            pos.col = grapheme_column(screen.read(pos.row, 1).first()?, pos.col, false);
        }
        Some((screen, rows, pos))
    }

    fn link(&mut self, cx: &Cx, abs: DVec2) -> Option<String> {
        let pos = self.raw_cell(cx, abs, false)?;
        links::link_at(self.session.as_deref_mut()?, pos.row, pos.col)
    }

    fn scroll_by(&mut self, cx: &mut Cx, delta: DVec2) -> bool {
        let before = self.scroll.get_scroll_pos();
        self.scroll.set_scroll_pos(cx, before + delta);
        before != self.scroll.get_scroll_pos()
    }
}

fn cell_span(
    screen: &mut Screen,
    rows: usize,
    hit: CellPos,
    unit: TextSelectionUnit,
) -> (CellPos, CellPos) {
    if unit == TextSelectionUnit::Character {
        return (hit, hit);
    }
    let wraps = |screen: &mut Screen, row| screen.read(row, 1)[0].wraps_next;
    let mut first = hit.row;
    while first > 0 && wraps(screen, first - 1) {
        first -= 1;
    }
    let mut last = hit.row;
    while last + 1 < rows && wraps(screen, last) {
        last += 1;
    }
    if unit == TextSelectionUnit::Paragraph {
        // Include the hard newline, never a newline at a soft wrap or past EOF.
        let end = if last + 1 < rows {
            CellPos {
                row: last + 1,
                col: 0,
            }
        } else {
            CellPos {
                row: last,
                col: screen.read(last, 1)[0].cell_count(),
            }
        };
        return (CellPos { row: first, col: 0 }, end);
    }
    let lines = screen.read(first, last - first + 1);
    word_span(&lines, first, hit)
}

/// Unicode word boundaries are byte offsets in a logical line. Convert back
/// through the emulator's columns, not character counts or a guessed width.
fn word_span(lines: &[&Line], first: usize, hit: CellPos) -> (CellPos, CellPos) {
    let index = hit.row - first;
    let line = lines[index];
    let Some((char_index, _)) = line.cell_at_column(hit.col) else {
        let caret = CellPos {
            row: hit.row,
            col: line.cell_count(),
        };
        return (caret, caret);
    };
    let byte = line.text.char_indices().nth(char_index).unwrap().0;
    let offset = lines[..index]
        .iter()
        .map(|line| line.text.len())
        .sum::<usize>()
        + byte;
    let joined;
    let text = if lines.len() == 1 {
        &line.text
    } else {
        joined = lines
            .iter()
            .map(|line| line.text.as_str())
            .collect::<String>();
        &joined
    };
    let (start, end) = TextSelectionUnit::Word.span(text, offset);
    let position = |mut byte: usize, trailing: bool| {
        for (i, line) in lines.iter().enumerate() {
            if byte < line.text.len() || (trailing && byte == line.text.len()) {
                let n = line.text[..byte].chars().count();
                let col = if trailing && n > 0 {
                    line.cell_end(n - 1)
                } else {
                    line.columns[n]
                };
                return CellPos {
                    row: first + i,
                    col,
                };
            }
            byte -= line.text.len();
        }
        unreachable!("word boundary belongs to the logical line")
    };
    (position(start, false), position(end, true))
}

/// Reflow and a replaced or trimmed scrollback invalidate presented coordinates,
/// but ordinary appended output must not interrupt a selection.
struct GridSource {
    epoch: u64,
    revision: u64,
    alternate: bool,
    history: Option<psess_terminal::HistoryStart>,
}

impl GridSource {
    fn new(screen: &Screen) -> Self {
        Self {
            epoch: screen.search_epoch(),
            revision: screen.row_revision(),
            alternate: screen.modes().alternate_screen,
            history: screen.history_start(),
        }
    }

    fn current(&mut self, screen: &Screen) -> bool {
        if self.epoch != screen.search_epoch() {
            return false;
        }
        if self.revision == screen.row_revision() {
            return true;
        }
        if self.alternate != screen.modes().alternate_screen
            || self
                .history
                .as_ref()
                .is_some_and(|start| !screen.has_history_start(start))
        {
            return false;
        }
        if self.history.is_none() {
            self.history = screen.history_start();
        }
        self.revision = screen.row_revision();
        true
    }
}

pub struct GridSelection {
    kind: GridKind,
    source: Option<GridSource>,
    range: Option<(CellPos, CellPos)>,
    drag: TextSelectionController<CellPos>,
    touch_uid: Option<u64>,
    show_actions: bool,
    action_anchor: Option<Rect>,
    handles: TextSelectionHandles,
}

impl GridSelection {
    pub fn new(cx: &mut Cx, kind: GridKind) -> Self {
        Self {
            kind,
            source: None,
            range: None,
            drag: TextSelectionController::default(),
            touch_uid: None,
            show_actions: false,
            action_anchor: None,
            handles: TextSelectionHandles::new(cx),
        }
    }

    pub fn range(&self) -> Option<(CellPos, CellPos)> {
        self.range
    }

    pub fn can_pan(&self) -> bool {
        self.touch_uid.is_some() && !self.drag.is_active()
    }

    pub fn select_all(&mut self, cx: &mut Cx, owner: Area, session: Option<&mut Stream>) {
        let Some(session) = session else { return };
        let screen = &mut session.screen;
        let Some(row) = self.kind.rows(screen).checked_sub(1) else {
            return;
        };
        let end = CellPos {
            row,
            col: screen.read(row, 1)[0].cell_count(),
        };
        self.clear(cx, owner);
        self.source = Some(GridSource::new(screen));
        self.range = Some((CellPos::default(), end));
        self.show_actions = TextInteraction::is_mobile() && self.has_text();
        cx.claim_text_selection(owner);
        owner.redraw(cx);
    }

    fn capabilities(&self) -> TextActionCapabilities {
        TextActionCapabilities {
            copy: self.has_text(),
            select_all: true,
            paste: self.kind == GridKind::Terminal,
            ..Default::default()
        }
    }

    /// Start and end in reading order.
    pub fn ordered(&self) -> Option<(CellPos, CellPos)> {
        self.range
            .map(|(a, b)| if a <= b { (a, b) } else { (b, a) })
    }

    /// A non-empty range is selected.
    pub fn has_text(&self) -> bool {
        self.range.is_some_and(|(a, b)| a != b)
    }

    /// The selected cells of `row`, a row of `cells` painted cells.
    pub fn span(&self, row: usize, cells: usize) -> Option<(usize, usize)> {
        let (start, end) = self.ordered()?;
        if row < start.row || row > end.row || start == end {
            return None;
        }
        let from = if row == start.row { start.col } else { 0 };
        let to = if row == end.row {
            end.col.min(cells.max(1))
        } else {
            cells.max(1)
        };
        (to > from).then_some((from, to))
    }

    pub fn clear(&mut self, cx: &mut Cx, owner: Area) {
        self.handles.cancel(cx);
        self.drag.finish(cx);
        self.touch_uid = None;
        self.source = None;
        cx.clear_text_selection(owner);
        self.show_actions = false;
        self.action_anchor = None;
        self.range = None;
    }

    fn validate(&mut self, cx: &mut Cx, owner: Area, session: Option<&Stream>) {
        if let Some(source) = &mut self.source
            && !session.is_some_and(|s| source.current(&s.screen))
        {
            self.clear(cx, owner);
            owner.redraw(cx);
        }
    }

    fn begin(
        &mut self,
        cx: &mut Cx,
        input: &mut GridInput,
        abs: DVec2,
        unit: TextSelectionUnit,
        shift: bool,
    ) {
        let Some((screen, rows, hit)) = input.hit(cx, abs, self.kind, unit) else {
            return;
        };
        let mut seed = cell_span(screen, rows, hit, unit);
        if shift
            && let Some((anchor, _)) = self.range
        {
            seed.0 = anchor;
        }
        self.source = Some(GridSource::new(screen));
        let touch = self.touch_uid.is_some();
        input.scroll.cancel_touch_scroll();
        self.handles.cancel(cx);
        cx.clear_text_selection(input.owner);
        self.drag.begin(abs, touch, unit, seed);
        self.range = Some(seed);
        if self.has_text() {
            *input.follow = false;
        }
        self.show_actions = touch && TextInteraction::is_mobile();
        cx.claim_text_selection(input.owner);
        input.owner.redraw(cx);
    }

    fn extend(
        &mut self,
        cx: &mut Cx,
        input: &mut GridInput,
        point: DVec2,
        endpoint: Option<TextHandleEndpoint>,
    ) {
        let Some((screen, rows, hit)) = input.hit(cx, point, self.kind, self.drag.unit()) else {
            return;
        };
        let range = if let Some(endpoint) = endpoint {
            self.range
                .map(|range| TextSelectionController::handle_range(range, endpoint, hit))
        } else {
            self.drag
                .extend(hit, |unit| cell_span(screen, rows, hit, unit))
        };
        *input.follow = false;
        self.show_actions = false;
        if self.range != range {
            self.range = range;
            input.owner.redraw(cx);
        }
    }

    /// Called after scrollbar hit testing. Only unconsumed taps, swipes, focus
    /// and keyboard events continue to the terminal or log owner.
    pub fn handle_event(
        &mut self,
        cx: &mut Cx,
        event: &Event,
        scope: &mut Scope,
        mut input: GridInput,
    ) -> Hit {
        let owner = input.owner;
        self.validate(cx, owner, input.session.as_deref());
        if matches!(
            event,
            Event::Pause | Event::Background | Event::Shutdown | Event::AppLostFocus
        ) || matches!(event, Event::TouchUpdate(update) if update.cancelled && self.touch_uid.is_some())
        {
            self.clear(cx, owner);
            input.scroll.cancel_touch_scroll();
            owner.redraw(cx);
            return Hit::Nothing;
        }
        if let Some(action) = self.handles.handle_event(cx, event, owner) {
            input.scroll.cancel_touch_scroll();
            self.drag.finish(cx);
            self.touch_uid = None;
            self.show_actions = false;
            if action.phase != TextHandlePhase::Cancel {
                if action.scroll != DVec2::default() {
                    input.scroll_by(cx, action.scroll);
                }
                self.extend(cx, &mut input, action.abs, Some(action.endpoint));
                self.show_actions = action.phase == TextHandlePhase::End && self.has_text();
            }
            owner.redraw(cx);
            return Hit::Nothing;
        }
        if self.drag.is_active() && matches!(event, Event::NextFrame(_)) {
            let viewport = owner.clipped_rect(cx);
            if !owner.is_attached(cx)
                || !cx.fingers.is_area_captured(owner)
                || viewport.size.x <= 0.0
                || viewport.size.y <= 0.0
            {
                self.clear(cx, owner);
                owner.redraw(cx);
            } else if let Some((point, delta)) = self.drag.frame(cx, event, viewport) {
                if input.scroll_by(cx, delta) {
                    self.extend(cx, &mut input, point, None);
                    owner.redraw(cx);
                } else {
                    self.drag.stop_scroll();
                }
            }
        }
        let hit = event.hits(cx, owner);
        let open_link = |scope: &mut Scope, url| {
            if let Some(ui) = scope.data.get_mut::<UiContext>() {
                ui.push(UiEffect::OpenExternal { url });
            }
        };
        match &hit {
            Hit::FingerHoverIn(e) | Hit::FingerHoverOver(e) => {
                if TextInteraction::shortcut(e.modifiers) && input.link(cx, e.abs).is_some() {
                    cx.set_cursor(MouseCursor::Hand);
                }
            }
            Hit::FingerDown(e) => {
                if self.touch_uid.is_some() || self.drag.is_active() {
                    return Hit::Nothing;
                }
                self.touch_uid = e.device.touch_uid();
                if self.touch_uid.is_some() {
                    if self.source.is_none()
                        && let Some(session) = input.session.as_deref()
                    {
                        self.source = Some(GridSource::new(&session.screen));
                    }
                    return hit;
                }
                cx.set_key_focus(owner);
                if e.device.is_primary_hit() {
                    if TextInteraction::shortcut(e.modifiers)
                        && let Some(url) = input.link(cx, e.abs)
                    {
                        open_link(scope, url);
                    } else {
                        let unit = if e.modifiers.shift {
                            TextSelectionUnit::Character
                        } else {
                            TextSelectionUnit::from_taps(e.tap_count)
                        };
                        self.begin(cx, &mut input, e.abs, unit, e.modifiers.shift);
                    }
                } else if !TextInteraction::is_mobile()
                    && e.mouse_button().is_some_and(|button| button.is_secondary())
                    && let Some(session) = input.session.as_deref()
                    && self.kind.rows(&session.screen) > 0
                {
                    self.source = Some(GridSource::new(&session.screen));
                    cx.claim_text_selection(owner);
                    cx.show_text_context_menu(owner, e.abs, self.capabilities());
                }
            }
            Hit::FingerLongPress(e) => {
                if let Some(uid) = self.touch_uid
                    && e.device.touch_uid() == Some(uid)
                    && !self.drag.is_active()
                    && owner.clipped_rect(cx).contains(e.abs)
                {
                    self.begin(cx, &mut input, e.abs, TextSelectionUnit::Word, false);
                }
            }
            Hit::FingerMove(e) => {
                if e.device.touch_uid() != self.touch_uid {
                    return Hit::Nothing;
                }
                if !self.drag.is_active() {
                    return hit;
                }
                if let (Some(uid), Event::TouchUpdate(update)) = (self.touch_uid, event)
                    && let Some(touch) = update.touches.iter().find(|touch| touch.uid == uid)
                {
                    touch.handled.set(owner);
                }
                let viewport = owner.clipped_rect(cx);
                if let Some(point) = self.drag.pointer(cx, e.abs, viewport) {
                    self.extend(cx, &mut input, point, None);
                }
            }
            Hit::FingerUp(e) => {
                if e.device.touch_uid() != self.touch_uid {
                    return Hit::Nothing;
                }
                self.touch_uid = None;
                if self.drag.is_active() {
                    self.show_actions = self.drag.is_touch() && TextInteraction::is_mobile();
                    self.drag.finish(cx);
                    owner.redraw(cx);
                } else if e.device.is_touch() && e.is_over && e.was_tap() {
                    self.clear(cx, owner);
                    owner.redraw(cx);
                    if let Some(url) = input.link(cx, e.abs) {
                        open_link(scope, url);
                    } else {
                        return hit;
                    }
                }
            }
            _ => return hit,
        }
        Hit::Nothing
    }

    /// Call before painting rows.
    pub fn begin_frame(&mut self, cx: &mut Cx, owner: Area, session: Option<&Stream>) {
        self.validate(cx, owner, session);
        self.action_anchor = None;
    }

    /// Records the first selection rect visible in `viewport` as the actions anchor.
    pub fn painted(&mut self, rect: Rect, viewport: Rect) {
        let visible = rect.clip((viewport.pos, viewport.pos + viewport.size));
        if self.action_anchor.is_none() && visible.size.x > 0.0 && visible.size.y > 0.0 {
            self.action_anchor = Some(visible);
        }
    }

    /// Draws the touch handles and requests the floating text actions after the rows.
    pub fn draw_overlays(
        &mut self,
        cx: &mut Cx2d,
        owner: Area,
        origin: DVec2,
        cell: (f64, f64),
    ) {
        if !TextInteraction::is_mobile() {
            return;
        }
        let (width, height) = cell;
        let viewport = owner.rect(cx);
        if let Some((anchor, cursor)) = self.range {
            let caret = |point: CellPos| Rect {
                pos: origin + dvec2(point.col as f64 * width, point.row as f64 * height),
                size: dvec2(1.0, height),
            };
            if anchor == cursor {
                // Long-pressing an empty prompt still offers Paste and Select All.
                self.painted(caret(cursor), viewport);
            }
            self.handles.draw(
                cx,
                owner,
                viewport,
                caret(anchor),
                caret(cursor),
                anchor == cursor,
                false,
            );
        }
        if !self.handles.is_dragging() && (self.show_actions || cx.text_actions_active(owner)) {
            self.show_actions = false;
            if let Some(anchor) = self.action_anchor {
                cx.show_text_actions(owner, anchor, self.capabilities());
            } else {
                cx.clear_text_selection(owner);
                cx.claim_text_selection(owner);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use psess_terminal::Run;

    fn line(text: &str, columns: &[usize], cells: usize) -> Line {
        Line {
            text: text.to_owned(),
            columns: columns.to_vec(),
            runs: vec![Run {
                text: text.to_owned(),
                cells,
                style: CellStyle::default(),
            }],
            wraps_next: false,
        }
    }

    #[test]
    fn endpoints_skip_wide_hangul_and_combining_cells() {
        let row = line("한e\u{301}🙂", &[0, 2, 2, 3], 5);
        assert_eq!(grapheme_column(&row, 1, false), 0);
        assert_eq!(grapheme_column(&row, 0, true), 2);
        assert_eq!(grapheme_column(&row, 2, true), 3);
        assert_eq!(grapheme_column(&row, 4, false), 3);
        assert_eq!(grapheme_column(&row, usize::MAX, false), 5);
    }

    #[test]
    fn endpoints_keep_joined_emoji_and_code_whitespace() {
        let row = line("  👩\u{200d}💻\t", &[0, 1, 2, 2, 4, 6], 7);
        assert_eq!(grapheme_column(&row, 1, false), 1);
        assert_eq!(grapheme_column(&row, 2, true), 6);
        assert_eq!(grapheme_column(&row, 4, false), 2);
        assert_eq!(grapheme_column(&row, 6, true), 7);
    }

    #[test]
    fn selected_text_joins_soft_wraps_only() {
        let mut first = line("abcd", &[0, 1, 2, 3], 4);
        first.wraps_next = true;
        let second = line("ef", &[0, 1], 2);
        let third = line("gh", &[0, 1], 2);
        let lines = [&first, &second, &third];
        let text = selected_text(
            &lines,
            CellPos { row: 0, col: 2 },
            CellPos { row: 2, col: 1 },
        );
        assert_eq!(text, "cdef\ng");
    }

    #[test]
    fn wrapped_words_map_combining_marks_and_wide_glyphs_to_whole_cells() {
        let mut first = line("x e\u{301}c", &[0, 1, 2, 2, 3], 4);
        first.wraps_next = true;
        let last = line("lair 🙂", &[0, 1, 2, 3, 4, 5], 7);
        let lines = [&first, &last];
        for hit in [CellPos { row: 5, col: 2 }, CellPos { row: 6, col: 1 }] {
            let (start, end) = word_span(&lines, 5, hit);
            assert_eq!(selected_text(&lines, start, end), "e\u{301}clair");
        }
        let (start, end) = word_span(&lines, 5, CellPos { row: 6, col: 6 });
        assert_eq!(selected_text(&[&last], start, end), "🙂");
        assert_eq!((start.col, end.col), (5, 7));
    }

    #[test]
    fn grid_drags_reverse_over_wraps_and_rehit_after_scrolling() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        crate::app::App::register_main_module(&mut cx);
        crate::app::live_design(&mut cx);
        cx.live_expand();
        let mut session = crate::features::logs::session::open("h", "t", 100).unwrap();
        session
            .screen
            .replace("\x1b[?7hfirst\r\nabc defgh ij\r\nlast", Some((6, 8)), None)
            .unwrap();
        let mut selection = GridSelection::new(&mut cx, GridKind::Log);
        let mut input = GridInput {
            owner: Area::Empty,
            cell: Some((10.0, 20.0)),
            session: Some(&mut session),
            scroll: &mut ScrollBars::new(&mut cx),
            follow: &mut true,
        };
        let copy = |selection: &GridSelection, input: &mut GridInput| {
            let (a, b) = selection.ordered().unwrap();
            let lines = input
                .session
                .as_deref_mut()
                .unwrap()
                .read(a.row, b.row - a.row + 1);
            selected_text(&lines, a, b)
        };
        // The final pixel of the first visual row still belongs to "defgh".
        selection.begin(
            &mut cx,
            &mut input,
            dvec2(79.0, 30.0),
            TextSelectionUnit::Word,
            false,
        );
        assert_eq!(copy(&selection, &mut input), "defgh");
        let point = dvec2(2.0, 10.0);
        selection.extend(&mut cx, &mut input, point, None);
        assert_eq!(copy(&selection, &mut input), "first\nabc defgh");
        input.scroll.set_scroll_y(&mut cx, 60.0);
        selection.extend(&mut cx, &mut input, point, None);
        assert_eq!(copy(&selection, &mut input), "defgh ij\nlast");
        selection.drag.finish(&mut cx);

        input.scroll.set_scroll_y(&mut cx, 40.0);
        selection.begin(
            &mut cx,
            &mut input,
            point,
            TextSelectionUnit::Paragraph,
            false,
        );
        assert_eq!(copy(&selection, &mut input), "abc defgh ij\n");
        input.scroll.set_scroll_y(&mut cx, 0.0);
        selection.extend(&mut cx, &mut input, point, None);
        assert_eq!(copy(&selection, &mut input), "first\nabc defgh ij\n");
        selection.drag.finish(&mut cx);

        // A reversed range keeps its original anchor for Shift+click.
        selection.begin(
            &mut cx,
            &mut input,
            dvec2(20.0, 70.0),
            TextSelectionUnit::Character,
            true,
        );
        assert_eq!(copy(&selection, &mut input), "la");
        input
            .session
            .as_deref_mut()
            .unwrap()
            .screen
            .replace("new", None, None)
            .unwrap();
        selection.begin_frame(&mut cx, input.owner, input.session.as_deref());
        assert!(!selection.has_text());
        assert!(!selection.drag.is_active());
    }

    #[test]
    fn held_word_owns_sub_slop_moves_and_cancellation_never_becomes_a_tap() {
        use makepad_widgets::{
            CxRectArea, RectArea,
            event::{LongPressEvent, TouchPoint, TouchState, TouchUpdateEvent},
        };

        let mut cx = Cx::new(Box::new(|_, _| {}));
        crate::app::App::register_main_module(&mut cx);
        crate::app::live_design(&mut cx);
        cx.live_expand();
        let list = cx.draw_lists.alloc();
        let rect = Rect {
            pos: DVec2::default(),
            size: dvec2(120.0, 80.0),
        };
        cx.draw_lists[list.id()].rect_areas.push(CxRectArea {
            rect,
            draw_clip: (rect.pos, rect.size),
        });
        let owner = Area::Rect(RectArea {
            draw_list_id: list.id(),
            rect_id: 0,
            redraw_id: cx.draw_lists[list.id()].redraw_id,
        });
        let mut session = crate::features::logs::session::open("h", "t", 100).unwrap();
        session.screen.write(b"one two");
        session.publish();
        let mut scroll = ScrollBars::new(&mut cx);
        let mut selection = GridSelection::new(&mut cx, GridKind::Terminal);
        let mut follow = true;
        let mut route = |selection: &mut GridSelection, event: &Event| {
            selection.handle_event(
                &mut cx,
                event,
                &mut Scope::empty(),
                GridInput {
                    owner,
                    cell: Some((10.0, 20.0)),
                    session: Some(&mut session),
                    scroll: &mut scroll,
                    follow: &mut follow,
                },
            )
        };
        let touch = |state, x, time, cancelled| {
            Event::TouchUpdate(TouchUpdateEvent {
                window_id: WindowId(0, 0),
                time,
                cancelled,
                modifiers: KeyModifiers::default(),
                touches: vec![TouchPoint {
                    state,
                    abs: dvec2(x, 10.0),
                    uid: 7,
                    time,
                    rotation_angle: 0.0,
                    force: 0.0,
                    radius: DVec2::default(),
                    handled: Default::default(),
                    sweep_lock: Default::default(),
                }],
            })
        };
        route(&mut selection, &touch(TouchState::Start, 29.0, 0.0, false));
        let hold = |uid| {
            Event::LongPress(LongPressEvent {
                window_id: WindowId(0, 0),
                abs: dvec2(29.0, 10.0),
                uid,
                time: 0.5,
            })
        };
        route(&mut selection, &hold(0));
        assert!(selection.can_pan());
        assert!(!selection.has_text());
        route(&mut selection, &hold(7));
        assert_eq!(selection.span(0, 7), Some((0, 3)));
        let moved = touch(TouchState::Move, 31.0, 0.6, false);
        route(&mut selection, &moved);
        let Event::TouchUpdate(update) = moved else {
            unreachable!()
        };
        assert_eq!(update.touches[0].handled.get(), owner);
        assert_eq!(selection.span(0, 7), Some((0, 3)));
        let release = route(&mut selection, &touch(TouchState::Stop, 31.0, 0.7, true));
        assert!(!matches!(release, Hit::FingerUp(_)));
        assert!(!selection.has_text());
        assert!(!selection.drag.is_active());
    }

    #[test]
    fn colors_follow_bold_brightening_inverse_and_dim() {
        let palette = theme::current_palette();
        let paint = GridPaint::new(&palette);
        let bold = CellStyle {
            fg: Color::Indexed(1),
            bold: true,
            ..CellStyle::default()
        };
        assert_eq!(paint.colors(&bold).0, paint.ansi[9]);
        let inverse = CellStyle {
            inverse: true,
            ..CellStyle::default()
        };
        assert_eq!(
            paint.colors(&inverse),
            (palette.surface0, Some(palette.foreground))
        );
        let dim = CellStyle {
            fg: Color::Rgb(255, 0, 0),
            dim: true,
            ..CellStyle::default()
        };
        assert_eq!(paint.colors(&dim).0.w, 0.5);
    }
}
