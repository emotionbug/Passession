use {
    crate::{
        id_pool::*,
        cx::Cx,
        makepad_math::*,
        os::CxOsTexture,
    },
    std::rc::Rc,
};


#[derive(Debug, Clone, PartialEq)]
pub struct Texture(Rc<PoolId>);

#[derive(Clone, Debug, Eq, PartialEq, Copy, Hash)]
pub struct TextureId(pub (crate) usize, u64);

impl Texture {
    pub fn texture_id(&self) -> TextureId {TextureId(self.0.id, self.0.generation)}

    /// Whether no other owner (including retained draw calls) references this texture.
    pub fn is_unique(&self) -> bool { Rc::strong_count(&self.0) == 1 }
}

#[derive(Default)]
pub struct CxTexturePool(
    pub(crate) IdPool<CxTexture>,
    #[cfg(any(target_os = "linux", target_os = "android"))] pub(crate) Vec<CxOsTexture>,
    #[cfg(target_arch = "wasm32")] Vec<usize>,
);

impl CxTexturePool {
    // A slot can change hands several times before the next render. Move the
    // old allocation out *before* reuse, even if the next owner never uploads.
    fn release_unused(&mut self) {
        self.0.for_each_newly_freed_slot(|_index, texture| {
            if !(texture.format.is_vec() || texture.format.is_render() || texture.format.is_depth()) {
                return;
            }
            #[cfg(any(target_os = "linux", target_os = "android"))]
            if texture.os.gl_texture.is_some() || texture.os.gl_renderbuffer.is_some() {
                self.1.push(std::mem::take(&mut texture.os));
            }
            #[cfg(target_arch = "wasm32")]
            if texture.alloc.is_some() {
                self.1.push(_index);
            }
            *texture = CxTexture::default();
        });
    }

    pub fn alloc(&mut self, format: TextureFormat) -> Texture {
        self.release_unused();
        let video = format.is_video();
        let shared = format.is_shared();
        let (id, _previous) = self.0.alloc_with_reuse_filter(
            |item| item.format.is_video() == video && item.format.is_shared() == shared,
            CxTexture {
                format,
                visual_revision: crate::damage::next_resource_revision(),
                ..Default::default()
            },
        );
        // External textures have a separate producer lifecycle. Only that
        // producer's setup path can reuse or replace its GL wrapper.
        #[cfg(any(target_os = "linux", target_os = "android"))]
        if let Some(old) = _previous.filter(|_| video || shared) {
            self.0.pool[id.id].previous_platform_resource = old.previous_platform_resource.or(Some(old.os));
        }
        Texture(Rc::new(id))
    }
}

impl Cx {
    pub(crate) fn release_idle_textures(&mut self) {
        // Drop the pass's strong references first. Draw calls and other passes
        // that still sample the same image keep it out of the free list.
        self.passes.release_unused();
        self.textures.release_unused();
        #[cfg(target_arch = "wasm32")]
        self.flush_retired_web_textures();
    }

    #[cfg(target_arch = "wasm32")]
    pub(crate) fn flush_retired_web_textures(&mut self) {
        for index in self.textures.1.drain(..) {
            self.os.release_web_texture(index);
        }
    }
}

impl std::ops::Index<TextureId> for CxTexturePool {
    type Output = CxTexture;
    fn index(&self, index: TextureId) -> &Self::Output {
        let d = &self.0.pool[index.0];
        if d.generation != index.1 {
            error!("Texture id generation wrong {} {} {}", index.0, d.generation, index.1)
        }
        &d.item
    }
}

impl std::ops::IndexMut<TextureId> for CxTexturePool {
    fn index_mut(&mut self, index: TextureId) -> &mut Self::Output {
        let d = &mut self.0.pool[index.0];
        if d.generation != index.1 {
            error!("Texture id generation wrong {} {} {}", index.0, d.generation, index.1)
        }
        &mut d.item
    }
}


#[derive(Clone, Debug)]
pub enum TextureSize {
    Auto,
    Fixed{width: usize, height: usize}
}

impl TextureSize{
    fn width_height(&self, w:usize, h:usize)->(usize,usize){
        match self{
            TextureSize::Auto=>(w,h),
            TextureSize::Fixed{width, height}=>(*width,*height)
        }
    }
}


#[derive(Clone)]
pub enum TextureFormat {
    Unknown,
    VecBGRAu8_32{width:usize, height:usize, data:Option<Vec<u32>>, updated: TextureUpdated},
    VecMipBGRAu8_32{width:usize, height:usize, data:Option<Vec<u32>>, max_level:Option<usize>, updated: TextureUpdated},
    VecRGBAf32{width:usize, height:usize, data:Option<Vec<f32>>, updated: TextureUpdated},
    VecRu8{width:usize, height:usize, data:Option<Vec<u8>>, unpack_row_length:Option<usize>, updated: TextureUpdated},
    VecRGu8{width:usize, height:usize, data:Option<Vec<u8>>, unpack_row_length:Option<usize>, updated: TextureUpdated},
    VecRf32{width:usize, height:usize, data:Option<Vec<f32>>, updated: TextureUpdated},
    DepthD32{size:TextureSize, initial: bool},
    RenderBGRAu8{size:TextureSize, initial: bool},
    RenderRGBAf16{size:TextureSize, initial: bool},
    RenderRGBAf32{size:TextureSize, initial: bool},
    
    SharedBGRAu8{width:usize, height:usize, id:crate::cx_stdin::PresentableImageId, initial: bool},
    #[cfg(any(target_os = "android", target_os = "linux"))]
    VideoRGB,
}

impl std::fmt::Debug for TextureFormat{
    fn fmt(&self, f: &mut std::fmt::Formatter) -> Result<(), std::fmt::Error>{
        match self{
            TextureFormat::Unknown=>write!(f, "TextureFormat::Unknown"),
            TextureFormat::VecBGRAu8_32{width, height,..}=>write!(f, "TextureFormat::VecBGRAu8_32(width:{width},height:{height})"),
            TextureFormat::VecMipBGRAu8_32{width, height,..}=>write!(f, "TextureFormat::VecMipBGRAu8_32(width:{width},height:{height})"),
            TextureFormat::VecRGBAf32{width, height,..}=>write!(f, "TextureFormat::VecRGBAf32(width:{width},height:{height})"),
            TextureFormat::VecRu8{width, height,..}=>write!(f, "TextureFormat::VecRu8(width:{width},height:{height})"),
            TextureFormat::VecRGu8{width, height,..}=>write!(f, "TextureFormat::VecRGu8(width:{width},height:{height})"),
            TextureFormat::VecRf32{width, height,..}=>write!(f, "TextureFormat::VecRf32(width:{width},height:{height})"),
            TextureFormat::DepthD32{size,..}=>write!(f, "TextureFormat::DepthD32(size:{:?})", size),
            TextureFormat::RenderBGRAu8{size,..}=>write!(f, "TextureFormat::RenderBGRAu8(size:{:?})", size),
            TextureFormat::RenderRGBAf16{size,..}=>write!(f, "TextureFormat::RenderRGBAf16(size:{:?})", size),
            TextureFormat::RenderRGBAf32{size,..}=>write!(f, "TextureFormat::RenderRGBAf32(size:{:?})", size),
            TextureFormat::SharedBGRAu8{width,height,..}=>write!(f, "TextureFormat::SharedBGRAu8(width:{width},height:{height})"),
            #[cfg(any(target_os = "android", target_os = "linux"))]
            TextureFormat::VideoRGB=>write!(f, "TextureFormat::VideoRGB"),
        }
    }
}

#[derive(Debug, Default, Clone)] 
pub struct TextureAnimation {
    pub width: usize,
    pub height: usize,
    pub num_frames: usize
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct TextureAlloc{
    pub category: TextureCategory,
    pub pixel: TexturePixel,
    pub width: usize,
    pub height: usize,
}

#[allow(unused)]    
#[derive(Clone, Debug)]
pub enum TextureCategory{
    Vec,
    Render,
    DepthBuffer,
    Shared,
    Video,
}

impl PartialEq for TextureCategory{
    fn eq(&self, other: &TextureCategory) -> bool{
        match self{
            Self::Vec{..} => if let Self::Vec{..} = other{true} else {false},
            Self::Render{..} => if let Self::Render{..} = other{true} else {false},
            Self::Shared{..} => if let Self::Shared{..} = other{true} else {false},
            Self::DepthBuffer{..} => if let Self::DepthBuffer{..} = other{true} else {false},           
            Self::Video{..} => if let Self::Video{..} = other{true} else {false},           
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub enum TextureUpdated {
    Empty,
    Partial(RectUsize),
    Full,
}

impl TextureUpdated {
    pub fn is_empty(&self) -> bool {
        match self {
            TextureUpdated::Empty => true,
            _ => false,
        }
    }

    pub fn update(self, dirty_rect: Option<RectUsize>) -> Self {
        match dirty_rect {
            Some(rect) if rect.size.width == 0 || rect.size.height == 0 => self,
            Some(dirty_rect) => match self {
                TextureUpdated::Empty => TextureUpdated::Partial(dirty_rect),
                TextureUpdated::Partial(rect) => 
                    TextureUpdated::Partial(rect.union(dirty_rect)),
                TextureUpdated::Full => TextureUpdated::Full,
            },
            None => TextureUpdated::Full,
        }
    }
}

/// A borrowed rectangle from a CPU-backed texture, with the original row pitch.
/// `bytes` starts at the first dirty pixel and ends at the last one.
pub(crate) struct VecTextureUpload<'a> {
    pub rect: RectUsize,
    pub bytes: &'a [u8],
    pub bytes_per_pixel: usize,
    #[cfg(any(target_os = "android", target_os = "linux"))]
    pub row_length: usize,
    pub row_stride: usize,
}

impl TextureFormat {
    pub(crate) fn vec_upload(&self, updated: TextureUpdated, reallocate: bool) -> Option<VecTextureUpload<'_>> {
        // Only called with slices of initialized primitive pixels (u8, u32 or f32).
        unsafe fn bytes<T>(pixels: &[T]) -> &[u8] {
            unsafe { std::slice::from_raw_parts(pixels.as_ptr().cast(), std::mem::size_of_val(pixels)) }
        }

        let (width, height) = self.vec_width_height().unwrap();
        let (bytes, bytes_per_pixel, row_length) = match self {
            Self::VecBGRAu8_32 { data, .. } | Self::VecMipBGRAu8_32 { data, .. } =>
                (unsafe { bytes(data.as_deref()?) }, 4, width),
            Self::VecRGBAf32 { data, .. } => (unsafe { bytes(data.as_deref()?) }, 16, width),
            Self::VecRf32 { data, .. } => (unsafe { bytes(data.as_deref()?) }, 4, width),
            Self::VecRu8 { data, unpack_row_length, .. } =>
                (data.as_deref()?, 1, unpack_row_length.unwrap_or(width)),
            Self::VecRGu8 { data, unpack_row_length, .. } =>
                (data.as_deref()?, 2, unpack_row_length.unwrap_or(width)),
            _ => unreachable!(),
        };
        assert!(row_length >= width, "texture row length is smaller than its width");

        let rect = match updated {
            TextureUpdated::Empty => return None,
            TextureUpdated::Partial(rect) if !reallocate => rect,
            _ => RectUsize::new(PointUsize::new(0, 0), SizeUsize::new(width, height)),
        };
        let PointUsize { x, y } = rect.origin;
        let SizeUsize { width: w, height: h } = rect.size;
        assert!(x <= width && w <= width - x && y <= height && h <= height - y,
            "texture upload rectangle is out of bounds");
        if w == 0 || h == 0 {
            return None;
        }

        // Validate the range before handing a pointer and stride to a driver.
        let row_stride = row_length.checked_mul(bytes_per_pixel).expect("texture row too wide");
        let end = (y + h - 1).checked_mul(row_stride)
            .and_then(|last_row| last_row.checked_add((x + w) * bytes_per_pixel))
            .expect("texture too large");
        let start = y * row_stride + x * bytes_per_pixel;
        Some(VecTextureUpload {
            rect,
            bytes: &bytes[start..end],
            bytes_per_pixel,
            #[cfg(any(target_os = "android", target_os = "linux"))]
            row_length,
            row_stride,
        })
    }
}

#[allow(unused)]    
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum TexturePixel{
    BGRAu8,
    RGBAf16,
    RGBAf32,
    Ru8,
    RGu8,
    Rf32,
    D32,
    #[cfg(any(target_os = "android", target_os = "linux"))]
    VideoRGB
}

impl CxTexture{
    pub(crate) fn updated(&self) -> TextureUpdated {
        match self.format {
            TextureFormat::VecBGRAu8_32 { updated, .. } => updated,
            TextureFormat::VecMipBGRAu8_32{ updated, .. } => updated,
            TextureFormat::VecRGBAf32 { updated, .. } => updated,
            TextureFormat::VecRu8 { updated, .. } => updated,
            TextureFormat::VecRGu8 { updated, .. } => updated,
            TextureFormat::VecRf32 { updated, .. } => updated,
            _ => panic!(),
        }
    }
    
    #[allow(unused)]
    pub(crate) fn initial(&mut self) -> bool {
        match self.format {
            TextureFormat::DepthD32{ initial, .. } => initial,
            TextureFormat::RenderBGRAu8{ initial, .. } => initial,
            TextureFormat::RenderRGBAf16{ initial, .. } => initial,
            TextureFormat::RenderRGBAf32{ initial, .. } => initial,
            TextureFormat::SharedBGRAu8{ initial, .. } => initial,
            _ => panic!()
        }
    }

    pub(crate) fn set_updated(&mut self, updated: TextureUpdated) {
        *match &mut self.format {
            TextureFormat::VecBGRAu8_32 { updated, .. } => updated,
            TextureFormat::VecMipBGRAu8_32{ updated, .. } => updated,
            TextureFormat::VecRGBAf32 { updated, .. } => updated,
            TextureFormat::VecRu8 { updated, .. } => updated,
            TextureFormat::VecRGu8 { updated, .. } => updated,
            TextureFormat::VecRf32 { updated, .. } => updated,
            _ => panic!(),
        } = updated;
    }

    pub fn set_initial(&mut self, initial: bool) {
        *match &mut self.format {
            TextureFormat::DepthD32{ initial, .. } => initial,
            TextureFormat::RenderBGRAu8{ initial, .. } => initial,
            TextureFormat::RenderRGBAf16{ initial, .. } => initial,
            TextureFormat::RenderRGBAf32{ initial, .. } => initial,
            TextureFormat::SharedBGRAu8{ initial, .. } => initial,
            _ => panic!()
        } = initial;
    }

    pub(crate) fn take_updated(&mut self) -> TextureUpdated {
        let updated = self.updated();
        self.set_updated(TextureUpdated::Empty);
        updated
    }
    #[allow(unused)]
    pub(crate) fn take_initial(&mut self) -> bool {
        let initial = self.initial();
        self.set_initial(false);
        initial
    }
        
    #[allow(unused)]
    pub(crate) fn alloc_shared(&mut self)->bool{
        if let Some(alloc) = self.format.as_shared_alloc(){
            if self.alloc.is_none() || self.alloc.as_ref().unwrap() != &alloc{
                #[cfg(any(target_os = "linux", target_os = "android"))]
                if let Some(wrapper) = self.previous_platform_resource.take() {
                    self.os = wrapper;
                }
                self.alloc = Some(alloc);
                return true;
            }
        }
        false
    }
    
    fn alloc_attachment(&mut self, alloc: Option<TextureAlloc>) -> bool {
        let Some(alloc) = alloc else { return false };
        if self.alloc.as_ref() == Some(&alloc) {
            return false;
        }
        self.alloc = Some(alloc);
        // InitWith applies to the backing store, not the lifetime of its slot.
        self.set_initial(true);
        true
    }

    pub(crate) fn alloc_render(&mut self, width: usize, height: usize) -> bool {
        self.alloc_attachment(self.format.as_render_alloc(width, height))
    }

    pub(crate) fn alloc_depth(&mut self, width: usize, height: usize) -> bool {
        self.alloc_attachment(self.format.as_depth_alloc(width, height))
    }

    #[cfg(any(target_os = "android", target_os = "linux"))]
    #[allow(unused)]
    pub(crate) fn alloc_video(&mut self)->bool{
        if let Some(alloc) = self.format.as_video_alloc(){
            if self.alloc.is_none() || self.alloc.as_ref().unwrap() != &alloc{
                self.alloc = Some(alloc);
                return true;
            }
        }
        false
    }
}

impl TextureFormat{
    pub fn is_shared(&self)->bool{
         match self{
             Self::SharedBGRAu8{..}=>true,
             _=>false
         }
    }
    pub fn is_vec(&self)->bool{
        match self{
            Self::VecBGRAu8_32{..}=>true,
            Self::VecMipBGRAu8_32{..}=>true,
            Self::VecRGBAf32{..}=>true,
            Self::VecRu8{..}=>true,
            Self::VecRGu8{..}=>true,
            Self::VecRf32{..}=>true,
            _=>false
        }
    }
    
    pub fn is_render(&self)->bool{
        match self{
            Self::RenderBGRAu8{..}=>true,
            Self::RenderRGBAf16{..}=>true,
            Self::RenderRGBAf32{..}=>true,
            _=>false
        }
    }
        
    pub fn is_depth(&self)->bool{
        match self{
            Self::DepthD32{..}=>true,
            _=>false
        }
    }

    pub fn is_video(&self) -> bool {
        #[cfg(any(target_os = "android", target_os = "linux"))]
        if let Self::VideoRGB = self {
            return true;
        }
        false
    }
    
    pub fn vec_width_height(&self)->Option<(usize,usize)>{
        match self{
            Self::VecBGRAu8_32{width, height, .. }=>Some((*width,*height)),
            Self::VecMipBGRAu8_32{width, height, ..}=>Some((*width,*height)),
            Self::VecRGBAf32{width, height, ..}=>Some((*width,*height)),
            Self::VecRu8{width, height, ..}=>Some((*width,*height)),
            Self::VecRGu8{width, height, ..}=>Some((*width,*height)),
            Self::VecRf32{width, height,..}=>Some((*width,*height)),
            _=>None
        }
    }
    
    pub(crate) fn as_vec_alloc(&self)->Option<TextureAlloc>{
        match self{
            Self::VecBGRAu8_32{width,height,..}=>Some(TextureAlloc{
                width:*width,
                height:*height,
                pixel:TexturePixel::BGRAu8,
                category: TextureCategory::Vec,
            }),
            Self::VecMipBGRAu8_32{width,height,..}=>Some(TextureAlloc{
                width:*width,
                height:*height,
                pixel:TexturePixel::BGRAu8,
                category: TextureCategory::Vec,
            }),
            Self::VecRGBAf32{width,height,..}=>Some(TextureAlloc{
                width:*width,
                height:*height,
                pixel:TexturePixel::RGBAf32,
                category: TextureCategory::Vec,
            }),
            Self::VecRu8{width,height,..}=>Some(TextureAlloc{
                width:*width,
                height:*height,
                pixel:TexturePixel::Ru8,
                category: TextureCategory::Vec,
            }),
            Self::VecRGu8{width,height,..}=>Some(TextureAlloc{
                width:*width,
                height:*height,
                pixel:TexturePixel::RGu8,
                category: TextureCategory::Vec,
            }),
            Self::VecRf32{width,height,..}=>Some(TextureAlloc{
                width:*width,
                height:*height,
                pixel:TexturePixel::Rf32,
                category: TextureCategory::Vec,
            }),
            _=>None
        }
    }
    #[allow(unused)]    
    pub(crate) fn as_render_alloc(&self, width:usize, height:usize)->Option<TextureAlloc>{
        match self{
            Self::RenderBGRAu8{size,..}=>{
                let (width,height) = size.width_height(width, height);
                Some(TextureAlloc{
                    width,
                    height,
                    pixel:TexturePixel::BGRAu8,
                    category: TextureCategory::Render,
                })
            }
            Self::RenderRGBAf16{size,..}=>{
                let (width,height) = size.width_height(width, height);
                Some(TextureAlloc{
                    width,
                    height,
                    pixel:TexturePixel::RGBAf16,
                    category: TextureCategory::Render,
                })
            }
            Self::RenderRGBAf32{size,..}=>{
                let (width,height) = size.width_height(width, height);
                Some(TextureAlloc{
                    width,
                    height,
                    pixel:TexturePixel::RGBAf32,
                    category: TextureCategory::Render,
                })
            }
            _=>None
        }
    }
        
    pub(crate) fn as_depth_alloc(&self, width:usize, height:usize)->Option<TextureAlloc>{
        match self{
            Self::DepthD32{size,..}=>{
                let (width,height) = size.width_height(width, height);
                Some(TextureAlloc{
                    width,
                    height,
                    pixel:TexturePixel::D32,
                    category: TextureCategory::DepthBuffer,
                })
            },
            _=>None
        }
    }

    #[cfg(any(target_os = "android", target_os = "linux"))]
    #[allow(unused)]
    pub(crate) fn as_video_alloc(&self)->Option<TextureAlloc>{
        match self{
            Self::VideoRGB => {
                Some(TextureAlloc{
                    width: 0,
                    height: 0,
                    pixel:TexturePixel::VideoRGB,
                    category: TextureCategory::Video,
                })
            },
            _ => None
        }
    }
    
    #[allow(unused)]
    pub(crate) fn as_shared_alloc(&self)->Option<TextureAlloc>{
        match self{
            Self::SharedBGRAu8{width, height, ..}=>{
                Some(TextureAlloc{
                    width:*width,
                    height:*height,
                    pixel:TexturePixel::BGRAu8,
                    category: TextureCategory::Shared,
                })
            }
            _=>None
        }
    }

}

impl Default for TextureFormat {
    fn default() -> Self {
        TextureFormat::Unknown
    }
}

impl Texture {
    pub fn new(cx: &mut Cx) -> Self {
        cx.null_texture()
    }

    pub fn new_with_format(cx: &mut Cx, format: TextureFormat) -> Self {
        let texture = cx.textures.alloc(format);
        texture
    }
    
    pub fn set_animation(&self, cx: &mut Cx, animation: Option<TextureAnimation>) {
        cx.textures[self.texture_id()].animation = animation;
    }
        
    pub fn animation<'a>(&self,cx: &'a mut Cx) -> &'a Option<TextureAnimation> {
        &cx.textures[self.texture_id()].animation
    }
        
    pub fn get_format<'a>(&self, cx: &'a Cx) -> &'a TextureFormat {
        &cx.textures[self.texture_id()].format
    }

    /// Only for a font page whose allocator never overwrites live UVs.
    /// New draws referencing new glyphs carry their own paint revisions.
    /// Recycling a page requires a new Texture, not this operation.
    #[doc(hidden)]
    pub fn append_atlas_u32(&self, cx: &mut Cx, pixels: Vec<u32>, dirty: RectUsize) {
        let TextureFormat::VecBGRAu8_32 { data, updated, .. } = &mut cx.textures[self.texture_id()].format else {
            panic!("expected BGRA atlas");
        };
        assert!(data.is_none());
        *data = Some(pixels);
        *updated = updated.update(Some(dirty));
    }

    /// Grayscale counterpart to `append_atlas_u32`.
    #[doc(hidden)]
    pub fn append_atlas_u8(&self, cx: &mut Cx, pixels: Vec<u8>, dirty: RectUsize) {
        let TextureFormat::VecRu8 { data, updated, .. } = &mut cx.textures[self.texture_id()].format else {
            panic!("expected grayscale atlas");
        };
        assert!(data.is_none());
        *data = Some(pixels);
        *updated = updated.update(Some(dirty));
    }

    pub fn take_vec_u32(&self, cx: &mut Cx) -> Vec<u32> {
        let cx_texture = &mut cx.textures[self.texture_id()];
        let data = match &mut cx_texture.format {
            TextureFormat::VecBGRAu8_32 { data, .. } => data,
            _ => panic!("incorrect texture format for u32 image data"),
        };
        data.take().expect("image data already taken")
    }
    
    pub fn swap_vec_u32(&self, cx: &mut Cx, vec: &mut Vec<u32>) {
        let cx_texture = &mut cx.textures[self.texture_id()];
        let (data, updated) = match &mut cx_texture.format {
            TextureFormat::VecBGRAu8_32 { data, updated, .. } => (data, updated),
            _ => panic!("incorrect texture format for u32 image data"),
        };
        if data.is_none(){
            *data = Some(vec![]);
        }
        if let Some(data) = data{
            std::mem::swap(data, vec)
        }
        *updated = updated.update(None);
        cx_texture.mark_content_changed();
    }

    pub fn put_back_vec_u32(&self, cx: &mut Cx, new_data: Vec<u32>, dirty_rect: Option<RectUsize>) {
        let cx_texture = &mut cx.textures[self.texture_id()];
        let (data, updated) = match &mut cx_texture.format {
            TextureFormat::VecBGRAu8_32 { data, updated, .. } => (data, updated),
            _ => panic!("incorrect texture format for u32 image data"),
        };
        //assert!(data.is_none(), "image data not taken or already put back");
        *data = Some(new_data);
        *updated = updated.update(dirty_rect);
        if dirty_rect.is_none_or(|rect| rect.size.width != 0 && rect.size.height != 0) {
            cx_texture.mark_content_changed();
        }
    }

    pub fn take_vec_u8(&self, cx: &mut Cx) -> Vec<u8> {
        let cx_texture = &mut cx.textures[self.texture_id()];
        let data = match &mut cx_texture.format {
            TextureFormat::VecRu8 { data, .. } => data,
            TextureFormat::VecRGu8 { data, .. } => data,
            _ => panic!("incorrect texture format for u32 image data"),
        };
        data.take().expect("image data already taken")
    }

    pub fn put_back_vec_u8(&self, cx: &mut Cx, new_data: Vec<u8>, dirty_rect: Option<RectUsize>) {
        let cx_texture = &mut cx.textures[self.texture_id()];
        let (data, updated) = match &mut cx_texture.format {
            TextureFormat::VecRu8 { data, updated, .. } => (data, updated),
            TextureFormat::VecRGu8 { data,updated, .. } => (data, updated),
            _ => panic!("incorrect texture format for u8 image data"),
        };
        assert!(data.is_none(), "image data not taken or already put back");
        *data = Some(new_data);
        *updated = updated.update(dirty_rect);
        if dirty_rect.is_none_or(|rect| rect.size.width != 0 && rect.size.height != 0) {
            cx_texture.mark_content_changed();
        }
    }
            
    pub fn take_vec_f32(&self, cx: &mut Cx) -> Vec<f32> {
        let cx_texture = &mut cx.textures[self.texture_id()];
        let data = match &mut cx_texture.format{
            TextureFormat::VecRf32 { data, .. } => data,
            TextureFormat::VecRGBAf32{data, .. } => data,
            _ => panic!("Not the correct texture desc for f32 image data"),
        };
        data.take().expect("image data already taken")
    }

    pub fn put_back_vec_f32(&self, cx: &mut Cx, new_data: Vec<f32>, dirty_rect: Option<RectUsize>) {
        let cx_texture = &mut cx.textures[self.texture_id()];
        let (data, updated) = match &mut cx_texture.format {
            TextureFormat::VecRf32 { data, updated, .. } => (data, updated),
            TextureFormat::VecRGBAf32 { data, updated, .. } => (data, updated),
            _ => panic!("incorrect texture format for f32 image data"),
        };
        assert!(data.is_none(), "image data not taken or already put back");
        *data = Some(new_data);
        *updated = updated.update(dirty_rect);
        if dirty_rect.is_none_or(|rect| rect.size.width != 0 && rect.size.height != 0) {
            cx_texture.mark_content_changed();
        }
    }
}

#[derive(Default)]
pub struct CxTexture {
    pub (crate) format: TextureFormat,
    pub (crate) alloc: Option<TextureAlloc>,
    pub (crate) animation: Option<TextureAnimation>,
    pub(crate) visual_revision: u64,
    pub os: CxOsTexture,
    pub previous_platform_resource: Option<CxOsTexture>,
}

impl CxTexture {
    pub(crate) fn mark_content_changed(&mut self) {
        self.visual_revision = crate::damage::next_resource_revision();
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod attachment_tests {
    use super::*;
    use crate::pass::{Pass, PassClearColor, PassClearDepth};

    fn color() -> TextureFormat {
        TextureFormat::RenderBGRAu8 { size: TextureSize::Auto, initial: true }
    }

    fn depth() -> TextureFormat {
        TextureFormat::DepthD32 { size: TextureSize::Auto, initial: true }
    }

    #[test]
    fn dropped_pass_releases_only_its_last_references_even_without_another_draw() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let pass = Pass::new_with_name(&mut cx, "temporary");
        let target = cx.textures.alloc(color());
        let z = cx.textures.alloc(depth());
        let (id, depth_id) = (target.texture_id(), z.texture_id());
        pass.set_color_texture(&mut cx, &target, PassClearColor::default());
        pass.set_depth_texture(&mut cx, &z, PassClearDepth::ClearWith(1.0));
        cx.textures[id].alloc_render(8, 4);
        cx.textures[depth_id].alloc_depth(8, 4);
        drop(z);
        cx.release_idle_textures();
        assert!(cx.textures[depth_id].alloc.is_some());
        assert!(!target.is_unique());

        cx.passes[pass.pass_id()].paint_dirty = true;
        drop(pass);
        let mut repaint = Vec::new();
        cx.compute_pass_repaint_order(&mut repaint);
        assert!(repaint.is_empty());
        assert!(cx.textures[depth_id].alloc.is_none());
        assert!(target.is_unique());
        assert!(cx.textures[id].alloc.is_some());
        drop(target);
        cx.release_idle_textures();
        assert!(cx.textures[id].alloc.is_none());
    }

    #[test]
    fn recycled_pass_does_not_inherit_attachments_or_repaint_state() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let pass = Pass::new_with_name(&mut cx, "old");
        let id = pass.pass_id();
        let target = cx.textures.alloc(color());
        let z = cx.textures.alloc(depth());
        pass.set_color_texture(&mut cx, &target, PassClearColor::default());
        pass.set_depth_texture(&mut cx, &z, PassClearDepth::ClearWith(1.0));
        pass.set_as_xr_pass(&mut cx);
        cx.passes[id].paint_dirty = true;
        #[cfg(any(target_os = "linux", target_os = "android"))]
        { cx.passes[id].os.gl_framebuffer = Some(37); }
        drop(pass);
        let next = Pass::new_with_name(&mut cx, "new");
        assert_eq!(next.pass_id(), id);
        assert!(target.is_unique() && z.is_unique());
        assert!(!cx.passes[id].paint_dirty);
        assert!(matches!(cx.passes[id].parent, crate::pass::CxPassParent::None));
        #[cfg(any(target_os = "linux", target_os = "android"))]
        {
            assert!(cx.passes[id].os.gl_framebuffer.is_none());
            assert_eq!(cx.passes.1[0].gl_framebuffer, Some(37));
        }
    }

    #[test]
    fn init_with_tracks_backing_store_not_viewport_or_handle() {
        let mut texture = CxTexture { format: color(), ..Default::default() };
        assert!(texture.alloc_render(8, 4));
        assert!(texture.take_initial());
        assert!(!texture.alloc_render(8, 4));
        assert!(!texture.take_initial());
        assert!(texture.alloc_render(8, 5));
        assert!(texture.take_initial());
        texture.format = TextureFormat::RenderRGBAf16 { size: TextureSize::Auto, initial: false };
        assert!(texture.alloc_render(8, 5));
        assert!(texture.take_initial());
        texture.format = TextureFormat::DepthD32 {
            size: TextureSize::Fixed { width: 8, height: 5 }, initial: false,
        };
        assert!(texture.alloc_depth(2, 3));
        assert!(texture.take_initial());
        assert!(!texture.alloc_depth(5, 4));
        assert!(!texture.take_initial());
        let alloc = texture.alloc.as_ref().unwrap();
        assert_eq!((alloc.width, alloc.height), (8, 5));
        texture.alloc = None;
        assert!(texture.alloc_depth(5, 4));
        assert!(texture.take_initial());
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn private_gl_names_retire_once_across_reuse_before_render_without_touching_external_names() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let target = cx.textures.alloc(color());
        let slot = target.texture_id();
        cx.textures[slot].os.gl_texture = Some(11);
        drop(target);
        let z = cx.textures.alloc(depth());
        assert_eq!(z.texture_id().0, slot.0);
        assert_ne!(z.texture_id(), slot);
        assert!(cx.textures[z.texture_id()].os.gl_texture.is_none());
        cx.textures[z.texture_id()].os.gl_renderbuffer = Some(12);
        drop(z);
        let shared = cx.textures.alloc(TextureFormat::SharedBGRAu8 {
            id: crate::cx_stdin::PresentableImageId::alloc(), width: 4, height: 4, initial: true,
        });
        let video = cx.textures.alloc(TextureFormat::VideoRGB);
        let (shared_id, video_id) = (shared.texture_id(), video.texture_id());
        cx.textures[shared_id].os.gl_texture = Some(13);
        cx.textures[video_id].os.gl_texture = Some(14);
        drop((shared, video));
        let next = cx.textures.alloc(color());
        assert_eq!(next.texture_id().0, slot.0);
        cx.textures[next.texture_id()].os.gl_texture = Some(15);
        cx.release_idle_textures();
        cx.release_idle_textures();
        assert_eq!(cx.textures.1.len(), 2);
        assert_eq!(cx.textures.1[0].gl_texture, Some(11));
        assert_eq!(cx.textures.1[1].gl_renderbuffer, Some(12));
        assert_eq!(cx.textures[shared_id].os.gl_texture, Some(13));
        assert_eq!(cx.textures[video_id].os.gl_texture, Some(14));
        assert_eq!(cx.textures[next.texture_id()].os.gl_texture, Some(15));
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod upload_tests {
    use super::*;

    #[test]
    fn texture_upload_uses_strided_rg_rows_and_full_bytes_on_reallocation() {
        let dirty = TextureUpdated::Partial(RectUsize::new(
            PointUsize::new(2, 1),
            SizeUsize::new(3, 2),
        ));
        let format = TextureFormat::VecRGu8 {
            width: 5,
            height: 3,
            data: Some((0..34).collect()),
            unpack_row_length: Some(6),
            updated: dirty,
        };
        let partial = format.vec_upload(dirty, false).unwrap();
        assert_eq!(partial.row_stride, 12);
        assert_eq!(partial.bytes_per_pixel, 2);
        assert_eq!(partial.bytes, (16..34).collect::<Vec<_>>());
        let full = format.vec_upload(dirty, true).unwrap();
        assert_eq!(full.rect.size, SizeUsize::new(5, 3));
        assert_eq!(full.bytes, (0..34).collect::<Vec<_>>());
    }

    #[test]
    fn atlas_appends_upload_without_invalidating_previous_uvs_but_overwrites_do() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let page = cx.textures.alloc(TextureFormat::VecRu8 {
            width: 2, height: 1, data: None, unpack_row_length: None, updated: TextureUpdated::Empty,
        });
        let id = page.texture_id();
        let original = cx.textures[id].visual_revision;
        let dirty = RectUsize::new(PointUsize::new(1, 0), SizeUsize::new(1, 1));
        page.append_atlas_u8(&mut cx, vec![2, 5], dirty);
        assert_eq!(cx.textures[id].visual_revision, original);
        let pending = cx.textures[id].take_updated();
        assert_eq!(cx.textures[id].format.vec_upload(pending, false).unwrap().bytes, &[5]);
        let mut data = page.take_vec_u8(&mut cx);
        data[1] = 6;
        page.put_back_vec_u8(&mut cx, data, Some(dirty));
        assert_ne!(cx.textures[id].visual_revision, original);
    }

    #[test]
    fn texture_upload_empty_rectangle_does_not_expand_pending_dirty_bounds() {
        let rect = RectUsize::new(PointUsize::new(2, 3), SizeUsize::new(1, 2));
        let zero = RectUsize::new(PointUsize::new(0, 0), SizeUsize::new(0, 4));
        let TextureUpdated::Partial(updated) = TextureUpdated::Empty.update(Some(rect)).update(Some(zero)) else {
            panic!("a pending upload was lost");
        };
        assert_eq!((updated.origin.x, updated.origin.y), (2, 3));
        assert_eq!(updated.size, rect.size);
    }
}
