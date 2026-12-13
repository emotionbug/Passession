use super::*;
use crate::features::files::DrawFilesImage;
use base64::{Engine, engine::general_purpose::STANDARD};
use makepad_widgets::image_cache::ImageBuffer;

// Previews are bounded raw RGBA8, not host-supplied compressed streams. Only
// the host decodes untrusted PNGs; the UI uploads each preview exactly once.
fn buffer(value: &Value) -> Option<ImageBuffer> {
    let width = usize::try_from(value["width"].as_u64()?).ok()?;
    let height = usize::try_from(value["height"].as_u64()?).ok()?;
    if !(1..=560).contains(&width) || !(1..=560).contains(&height) {
        return None;
    }
    let len = width * height * 4;
    let encoded = value["rgba"].as_str()?;
    if encoded.len() != len.div_ceil(3) * 4 {
        return None;
    }
    let bytes = STANDARD.decode(encoded).ok()?;
    if bytes.len() != len {
        return None;
    }
    ImageBuffer::new(&bytes, width, height).ok()
}

struct Preview {
    texture: Texture,
    width: f64,
    height: f64,
}
impl Preview {
    fn read(cx: &mut Cx, value: &Value) -> Option<Self> {
        let buffer = buffer(value)?;
        Some(Self {
            width: buffer.width as f64,
            height: buffer.height as f64,
            texture: buffer.into_new_texture(cx),
        })
    }
    fn draw(&self, painter: &mut DrawFilesImage, body: &mut Body, x: f64, w: f64) -> f64 {
        let factor = (w.max(1.0) / self.width).min(540.0 / self.height).min(2.0);
        let (width, height) = (self.width * factor, self.height * factor);
        let bounds = rect(x + (w - width) * 0.5, body.y + 4.0, width, height);
        painter.draw_texture(body.cx, bounds, &self.texture, 0.0, 1.0);
        height + 8.0
    }
}

fn bounds(value: &Value) -> String {
    format!(
        "({}, {}) · {} × {} px",
        value["x"], value["y"], value["width"], value["height"]
    )
}

fn layout(body: &mut Body, stats: &Value, frames: &[Value; 2]) {
    body.divider();
    body.note(&label("layout"), false);
    if frames.iter().any(|f| f["background"] != true) {
        body.note(&label("uncertain"), false);
        return;
    }
    for (side, frame) in frames.iter().enumerate() {
        let content = &frame["content"];
        let area = if content.is_object() {
            bounds(content)
        } else {
            label("noContent")
        };
        body.note(&format!("{} · {area}", label(SIDES[side])), false);
    }
    let edges = j::array(stats, "clipping")
        .iter()
        .filter_map(Value::as_str)
        .map(label)
        .collect::<Vec<_>>();
    if !edges.is_empty() {
        body.note(
            &tr_args("visual.clipping", &[("edges", &edges.join(", "))]),
            true,
        );
    }
    if stats["joins"].is_object() {
        body.note(
            &tr_args(
                "visual.overlap",
                &[
                    ("rows", &stats["joinedRows"].to_string()),
                    ("columns", &stats["joinedColumns"].to_string()),
                    ("bounds", &bounds(&stats["joins"])),
                ],
            ),
            true,
        );
    }
    if frames.iter().all(|f| f["content"].is_object()) {
        let shift =
            |key| j::int(&frames[1]["content"], key, 0) - j::int(&frames[0]["content"], key, 0);
        let (dx, dy) = (shift("x"), shift("y"));
        if dx != 0 || dy != 0 {
            body.note(
                &tr_args(
                    "visual.shift",
                    &[("x", &format!("{dx:+}")), ("y", &format!("{dy:+}"))],
                ),
                false,
            );
        }
    }
}

pub(super) struct Report {
    painter: DrawFilesImage,
    images: [Preview; 2],
    heat: Preview,
    frames: [Value; 2],
    stats: Value,
}
impl Report {
    pub(super) fn read(cx: &mut Cx, data: &Value) -> Option<Self> {
        let area = data["area"].as_u64()?;
        let changed = data["changed"].as_u64()?;
        if area == 0 || changed > area || data["tolerance"].as_u64()? > 255 {
            return None;
        }
        let frames = SIDES.map(|side| {
            let f = &data[side];
            json!({"width":f["width"],"height":f["height"],"content":f["content"],"background":f["background"],"sha256":f["sha256"]})
        });
        let mut stats = json!({});
        for key in [
            "area",
            "changed",
            "peak",
            "tolerance",
            "added",
            "removed",
            "bounds",
            "groups",
            "regions",
            "clipping",
            "joins",
            "joinedRows",
            "joinedColumns",
        ] {
            stats[key] = data[key].clone();
        }
        let images = [
            Preview::read(cx, &data["before"]["preview"])?,
            Preview::read(cx, &data["after"]["preview"])?,
        ];
        let heat = Preview::read(cx, &data["heat"])?;
        Some(Self {
            painter: DrawFilesImage::new_local(cx),
            images,
            heat,
            frames,
            stats,
        })
    }

    pub(super) fn draw(&mut self, body: &mut Body, sources: &[Source; 2]) {
        let stats = &self.stats;
        let area = j::int(stats, "area", 0);
        let changed = j::int(stats, "changed", 0);
        let percent = format!("{:.4}", changed as f64 * 100.0 / area as f64);
        body.note(
            &tr_args(
                "visual.summary",
                &[
                    ("count", &changed.to_string()),
                    ("area", &area.to_string()),
                    ("percent", &percent),
                    ("tolerance", &stats["tolerance"].to_string()),
                    ("peak", &stats["peak"].to_string()),
                ],
            ),
            false,
        );
        for (i, f) in self.frames.iter().enumerate() {
            body.note(
                &format!("{} · {} × {} px", label(SIDES[i]), f["width"], f["height"]),
                false,
            );
        }
        if stats["removed"] != 0 || stats["added"] != 0 {
            body.note(
                &tr_args(
                    "visual.resize",
                    &[
                        ("removed", &stats["removed"].to_string()),
                        ("added", &stats["added"].to_string()),
                    ],
                ),
                true,
            );
        }
        if changed > 0 {
            body.note(
                &tr_args("visual.bounds", &[("bounds", &bounds(&stats["bounds"]))]),
                false,
            );
        } else {
            body.note(&label("match"), false);
        }
        body.note(&label("heat"), false);
        let (x, w) = (body.x, body.w);
        body.y += self.heat.draw(&mut self.painter, body, x, w);
        if w >= 580.0 {
            body.note(&label("pair"), false);
            let half = (w - 12.0) * 0.5;
            let a = self.images[0].draw(&mut self.painter, body, x, half);
            let b = self.images[1].draw(&mut self.painter, body, x + half + 12.0, half);
            body.y += a.max(b);
        } else {
            for (i, image) in self.images.iter().enumerate() {
                body.note(&label(SIDES[i]), false);
                body.y += image.draw(&mut self.painter, body, x, w);
            }
        }
        layout(body, stats, &self.frames);
        if changed > 0 {
            body.divider();
            let regions = j::array(stats, "regions");
            body.note(
                &tr_args(
                    "visual.regions",
                    &[
                        ("shown", &regions.len().to_string()),
                        ("total", &stats["groups"].to_string()),
                    ],
                ),
                false,
            );
            for region in regions.iter().take(12) {
                body.note(
                    &tr_args(
                        "visual.region",
                        &[
                            ("bounds", &bounds(region)),
                            ("count", &region["count"].to_string()),
                            ("peak", &region["peak"].to_string()),
                        ],
                    ),
                    false,
                );
            }
        }
        body.divider();
        for (i, source) in sources.iter().enumerate() {
            body.note(
                &format!(
                    "{} · {}\nSHA-256: {}",
                    label(SIDES[i]),
                    source.description(),
                    j::text(&self.frames[i], "sha256")
                ),
                false,
            );
        }
        body.action("edit", "chevron-left", &label("edit"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn malformed_or_oversize_preview_cannot_allocate_a_texture() {
        let mut value = json!({"width":1,"height":1,"rgba":STANDARD.encode([1,2,3,4])});
        assert_eq!(buffer(&value).unwrap().data, [0x04010203]);
        value["height"] = json!(561);
        assert!(buffer(&value).is_none());
        value["height"] = json!(1);
        value["rgba"] = json!(STANDARD.encode([1, 2, 3, 4, 5]));
        assert!(buffer(&value).is_none());
    }
}
