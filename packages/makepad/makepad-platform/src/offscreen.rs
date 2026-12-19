//! An offscreen target has a single preserved backing store, unlike a swap chain.
//! Only reuse a committed frame while the exact store we painted is still current.
use crate::{
    cx::Cx,
    damage::{DamageFrame, DamageRect},
    pass::{PassClearColor, PassId},
    texture::{TextureFormat, TextureId, TextureSize},
};

#[derive(Clone)]
pub(crate) struct TextureHistory {
    target: TextureId,
    revision: u64,
    frame: DamageFrame,
}

#[derive(Default)]
pub(crate) struct TextureRepair {
    candidate: Option<Box<TextureHistory>>,
    rect: Option<DamageRect>,
}

impl Cx {
    /// Call after setting the projection and before allocating or writing any attachment.
    /// Taking the history here makes an abandoned or unsupported pass invalidate it.
    /// None means the existing target is already correct: do not bind or write it.
    pub(crate) fn begin_texture_repair(
        &mut self,
        id: PassId,
        size: [i32; 2],
        supported: bool,
    ) -> Option<TextureRepair> {
        let pass = &mut self.passes[id];
        let previous = pass.texture_history.take();
        let [color] = &pass.color_textures[..] else {
            return Some(TextureRepair::default());
        };
        let PassClearColor::ClearWith(clear) = color.clear_color else {
            return Some(TextureRepair::default());
        };
        if !supported
            || pass.dont_clear
            || pass.depth_texture.is_some()
            || DamageRect::full(size).is_empty()
        {
            return Some(TextureRepair::default());
        }
        #[cfg(any(
            target_os = "linux",
            target_os = "android",
            target_os = "windows",
            target_os = "macos",
            target_os = "ios"
        ))]
        if crate::damage::force_full_redraw() {
            return Some(TextureRepair::default());
        }
        let target = color.texture.texture_id();
        let texture = &self.textures[target];
        let TextureFormat::RenderBGRAu8 {
            size: TextureSize::Auto,
            initial,
        } = texture.format
        else {
            return Some(TextureRepair::default());
        };
        let Some(root) = pass.main_draw_list_id else {
            return Some(TextureRepair::default());
        };
        let mut history = previous.unwrap_or_else(|| {
            Box::new(TextureHistory {
                target,
                revision: 0,
                frame: DamageFrame::default(),
            })
        });
        if initial
            || history.target != target
            || history.revision != texture.visual_revision
            || !texture
                .alloc
                .as_ref()
                .is_some_and(|a| [a.width as i32, a.height as i32] == size)
        {
            history.frame.invalidate();
            history.target = target;
        }
        let signature = [
            clear.x.to_bits(),
            clear.y.to_bits(),
            clear.z.to_bits(),
            clear.w.to_bits(),
            0,
        ];
        let bounds = history
            .frame
            .collect(self, id, root, size, signature)
            .bounds();
        if bounds.is_empty() {
            history.frame.commit_unchanged(self);
            self.passes[id].texture_history = Some(history);
            return None;
        }
        Some(TextureRepair {
            candidate: Some(history),
            rect: (bounds != DamageRect::full(size)).then_some(bounds),
        })
    }
}

impl TextureRepair {
    pub(crate) fn partial(&self) -> Option<(&DamageFrame, DamageRect)> {
        Some((&self.candidate.as_ref()?.frame, self.rect?))
    }

    pub(crate) fn finish(self, cx: &mut Cx, pass: PassId) {
        if let Some(mut history) = self.candidate {
            history.frame.commit();
            history.revision = cx.textures[history.target].visual_revision;
            cx.passes[pass].texture_history = Some(history);
        }
    }
}
