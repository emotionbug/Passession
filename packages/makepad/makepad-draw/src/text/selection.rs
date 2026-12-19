#[derive(Clone, Copy, Debug, Default)]
pub struct Selection {
    pub cursor: Cursor,
    pub anchor: Cursor,
}

impl Selection {
    pub fn start(self) -> Cursor {
        self.cursor.min(self.anchor)
    }

    pub fn end(self) -> Cursor {
        self.cursor.max(self.anchor)
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, Ord, PartialEq, PartialOrd)]
pub struct Cursor {
    pub index: usize,
    /// Prefer the next row at a soft wrap. Inside a grapheme this same
    /// affinity selects its leading edge; the opposite selects its trailing edge.
    pub prefer_next_row: bool,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct CursorPosition {
    pub row_index: usize,
    pub x_in_lpxs: f32,
}
