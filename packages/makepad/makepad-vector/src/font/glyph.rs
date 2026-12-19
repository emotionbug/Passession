use crate::font::HorizontalMetrics;
use crate::geometry::Rectangle;
use crate::path::PathCommand;
use std::rc::Rc;
use usvg::Tree;

/// A glyph in a font.
#[derive(Clone, Debug)]
pub struct Glyph {
    pub horizontal_metrics: HorizontalMetrics,
    pub bounds: Rectangle,
    pub outline: Vec<PathCommand>,
    pub svg_image: Option<Rc<Tree>>,
}
