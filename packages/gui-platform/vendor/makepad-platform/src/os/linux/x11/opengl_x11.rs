use {
    std::{
        mem,
        os::raw::{c_long, c_void},
        ffi::CString,
        os::{self, fd::{AsRawFd as _, FromRawFd as _, OwnedFd}},
    },
    self::super::{
        linux_x11::EglRetry,
        x11_sys,
        xlib_window::XlibWindow,
    },
    self::super::super::{
        dma_buf,
        egl_damage::{EglWindowDamage, Surface},
        egl_sys::{self, LibEgl},
        gl_sys,
        gl_sys::LibGl,
    },
    crate::{
        cx::Cx,
        window::WindowId,
        makepad_math::DVec2,
        pass::PassId,
        event::*,
        texture::{CxTexture, Texture},
    },
};

impl Cx {
    
    pub fn draw_pass_to_window(
        &mut self,
        pass_id: PassId,
        opengl_window: &mut OpenglWindow,
    ) -> Result<bool, egl_sys::EGLint> {
        let geom = &opengl_window.window_geom;
        let size = [
            (geom.inner_size.x * geom.dpi_factor).floor() as i32,
            (geom.inner_size.y * geom.dpi_factor).floor() as i32,
        ];
        self.draw_egl_pass(pass_id, &mut opengl_window.surface, size, || {})
    }

    pub(in crate::os::linux) fn draw_egl_pass(
        &mut self,
        pass_id: PassId,
        target: &mut WindowSurface,
        size: [i32; 2],
        before_swap: impl FnOnce(),
    ) -> Result<bool, egl_sys::EGLint> {
        if target.retry.parked() {
            // The surface owns the pending paint until a native recovery event.
            self.passes[pass_id].paint_dirty = false;
            return Ok(false);
        }
        let gl = self.os.opengl_cx.as_ref().unwrap();
        if let Err(error) = target.bind(gl) {
            target.damage.invalidate();
            return target.failed(self, pass_id, error);
        }
        if self.setup_render_pass(pass_id).is_none() {
            target.damage.invalidate();
            return Ok(false);
        }
        let clear = self.gl_window_clear(pass_id);
        let surface = self.os.opengl_cx.as_ref().unwrap().surface(target.handle);
        let mut frame = target.damage.prepare(&surface, self, pass_id, size, clear);
        target.damage.render(self, pass_id, clear, &mut frame);
        before_swap();
        let gl = self.os.opengl_cx.as_ref().unwrap();
        if !target.damage.present(&gl.surface(target.handle), frame) {
            let error = gl.error();
            return target.failed(self, pass_id, error);
        }
        target.retry.reset();
        Ok(true)
    }

    pub fn share_texture_for_presentable_image(
        &mut self,
        texture: &Texture,
    ) -> dma_buf::Image<OwnedFd> {
        let cxtexture = &mut self.textures[texture.texture_id()];
        cxtexture.update_shared_texture(self.os.gl());

        let opengl_cx = self.os.opengl_cx.as_ref().unwrap();
        unsafe {
            let egl_image = (opengl_cx.libegl.eglCreateImageKHR.unwrap())(
                opengl_cx.egl_display,
                opengl_cx.egl_context,
                egl_sys::EGL_GL_TEXTURE_2D_KHR,
                cxtexture.os.gl_texture.unwrap() as egl_sys::EGLClientBuffer,
                std::ptr::null(),
            );
            assert!(!egl_image.is_null(), "eglCreateImageKHR failed");

            let (mut fourcc, mut num_planes) = (0, 0);
            assert!(
                (
                    opengl_cx.libegl.eglExportDMABUFImageQueryMESA
                        .expect("eglExportDMABUFImageQueryMESA unsupported")
                )(
                    opengl_cx.egl_display,
                    egl_image,
                    &mut fourcc as *mut u32 as *mut i32,
                    &mut num_planes,
                    std::ptr::null_mut(),
                ) != 0,
                "eglExportDMABUFImageQueryMESA failed",
            );
            assert!(
                num_planes == 1,
                "planar DRM format {:?} ({fourcc:#x}) unsupported (num_planes={num_planes})",
                std::str::from_utf8(&u32::to_le_bytes(fourcc))
            );

            // HACK(eddyb) `modifiers` are reported per-plane, so to avoid UB,
            // a second query call is used *after* the `num_planes == 1` check.
            let mut modifiers = 0;
            assert!(
                (opengl_cx.libegl.eglExportDMABUFImageQueryMESA.unwrap())(
                    opengl_cx.egl_display,
                    egl_image,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    &mut modifiers,
                ) != 0,
                "eglExportDMABUFImageQueryMESA failed",
            );

            let (mut dma_buf_fd, mut offset, mut stride) = (0, 0, 0);
            assert!(
                (opengl_cx.libegl.eglExportDMABUFImageMESA.unwrap())(
                    opengl_cx.egl_display,
                    egl_image,
                    &mut dma_buf_fd,
                    &mut stride as *mut u32 as *mut i32,
                    &mut offset as *mut u32 as *mut i32,
                ) != 0,
                "eglExportDMABUFImageMESA failed",
            );

            assert!(
                (opengl_cx.libegl.eglDestroyImageKHR.unwrap())(
                    opengl_cx.egl_display,
                    egl_image,
                ) != 0,
                "eglDestroyImageKHR failed",
            );

            dma_buf::Image {
                drm_format: dma_buf::DrmFormat {
                    fourcc,
                    modifiers,
                },
                planes: dma_buf::ImagePlane {
                    dma_buf_fd: os::fd::OwnedFd::from_raw_fd(dma_buf_fd),
                    offset,
                    stride,
                },
            }
        }
    }
}


impl CxTexture {
    fn update_shared_texture(&mut self, gl:&LibGl) {
        if !self.alloc_shared(){
            return
        }
        let alloc = self.alloc.as_ref().unwrap();
        
        // HACK(eddyb) drain error queue, so that we can check erors below.
        while unsafe { (gl.glGetError)() } != 0 {}

        unsafe {
            if self.os.gl_texture.is_none() {
                let mut gl_texture = std::mem::MaybeUninit::uninit();
                (gl.glGenTextures)(1, gl_texture.as_mut_ptr());
                self.os.gl_texture = Some(gl_texture.assume_init());
            }

            (gl.glBindTexture)(gl_sys::TEXTURE_2D, self.os.gl_texture.unwrap());

            (gl.glTexParameteri)(gl_sys::TEXTURE_2D, gl_sys::TEXTURE_MIN_FILTER, gl_sys::NEAREST as i32);
            (gl.glTexParameteri)(gl_sys::TEXTURE_2D, gl_sys::TEXTURE_MAG_FILTER, gl_sys::NEAREST as i32);
            (gl.glTexImage2D)(
                gl_sys::TEXTURE_2D,
                0,
                gl_sys::RGBA as i32,
                alloc.width as i32,
                alloc.height as i32,
                0,
                gl_sys::RGBA,
                gl_sys::UNSIGNED_BYTE,
                std::ptr::null()
            );
            assert_eq!((gl.glGetError)(), 0, "glTexImage2D({}, {}) failed", alloc.width, alloc.height);
            (gl.glBindTexture)(gl_sys::TEXTURE_2D, 0);
        }
    }

    pub fn update_from_shared_dma_buf_image(
        &mut self,
        gl:&LibGl,
        opengl_cx: &OpenglCx,
        dma_buf_image: &dma_buf::Image<os::fd::OwnedFd>,
    ) {
        if !self.alloc_shared(){
            return
        }
        let alloc = self.alloc.as_ref().unwrap();

        // HACK(eddyb) drain error queue, so that we can check erors below.
        while unsafe { (gl.glGetError)() } != 0 {}
        if !opengl_cx.make_current() {
            self.alloc = None;
            return;
        }
        while unsafe { (gl.glGetError)() } != 0 {}

        let dma_buf::Image { drm_format, planes: ref plane0 } = *dma_buf_image;

        let image_attribs = [
            egl_sys::EGL_LINUX_DRM_FOURCC_EXT,
            drm_format.fourcc,
            egl_sys::EGL_WIDTH,
            alloc.width as u32,
            egl_sys::EGL_HEIGHT,
            alloc.height as u32,
            egl_sys::EGL_DMA_BUF_PLANE0_FD_EXT,
            plane0.dma_buf_fd.as_raw_fd() as u32,
            egl_sys::EGL_DMA_BUF_PLANE0_OFFSET_EXT,
            plane0.offset,
            egl_sys::EGL_DMA_BUF_PLANE0_PITCH_EXT,
            plane0.stride,
            egl_sys::EGL_DMA_BUF_PLANE0_MODIFIER_LO_EXT,
            drm_format.modifiers as u32,
            egl_sys::EGL_DMA_BUF_PLANE0_MODIFIER_HI_EXT,
            (drm_format.modifiers >> 32) as u32,
            egl_sys::EGL_NONE,
        ];
        let egl_image = unsafe { (opengl_cx.libegl.eglCreateImageKHR.unwrap())(
            opengl_cx.egl_display,
            std::ptr::null_mut(),
            egl_sys::EGL_LINUX_DMA_BUF_EXT,
            std::ptr::null_mut(),
            image_attribs.as_ptr() as _,
        ) };
        assert!(!egl_image.is_null(), "eglCreateImageKHR failed");

        unsafe {
            let gl_texture = *self.os.gl_texture.get_or_insert_with(|| {
                let mut gl_texture = std::mem::MaybeUninit::uninit();
                (gl.glGenTextures)(1, gl_texture.as_mut_ptr());
                assert_eq!((gl.glGetError)(), 0, "glGenTextures failed");
                gl_texture.assume_init()
            });

            (gl.glBindTexture)(gl_sys::TEXTURE_2D, gl_texture);
            assert_eq!((gl.glGetError)(), 0, "glBindTexture({gl_texture}) failed");

            (opengl_cx.libegl.glEGLImageTargetTexture2DOES.unwrap())(gl_sys::TEXTURE_2D, egl_image);
            assert_eq!((gl.glGetError)(), 0, "glEGLImageTargetTexture2DOES failed");

            (gl.glBindTexture)(gl_sys::TEXTURE_2D, 0);
        }
    }
}

// FIXME(eddyb) move this out of `linux::x11`, since it's mostly generic EGL.
pub struct OpenglCx {
    libegl: LibEgl,
    pub libgl: LibGl,
    egl_display: egl_sys::EGLDisplay,
    egl_config: egl_sys::EGLConfig,
    egl_context: egl_sys::EGLContext,

    egl_platform: egl_sys::EGLenum,
    egl_platform_display: *mut c_void,
}

impl OpenglCx {
    fn surface(&self, surface: egl_sys::EGLSurface) -> Surface<'_> {
        Surface { egl: &self.libegl, display: self.egl_display, surface }
    }

    pub unsafe fn from_egl_platform_display<T>(
        egl_platform: egl_sys::EGLenum,
        egl_platform_display: *mut T,
    ) -> Result<OpenglCx, &'static str> {
        let egl_platform_display = egl_platform_display as *mut c_void;
        let libegl = LibEgl::try_load().ok_or("libEGL unavailable")?;

        let mut major = 0;
        let mut minor = 0;

        let egl_display = (libegl.eglGetPlatformDisplayEXT.ok_or("EGL platform displays unavailable")?)(
            egl_platform,
            egl_platform_display,
            std::ptr::null(),
        );
        if egl_display.is_null() || (libegl.eglInitialize.unwrap())(egl_display, &mut major, &mut minor) == 0 {
            return Err("can't initialize EGL display");
        }

        let result = Self::create_context(&libegl, egl_display);
        if result.is_err() {
            (libegl.eglTerminate.unwrap())(egl_display);
        }
        let (libgl, egl_config, egl_context) = result?;
        Ok(OpenglCx { libegl, libgl, egl_display, egl_config, egl_context, egl_platform, egl_platform_display })
    }

    unsafe fn create_context(
        libegl: &LibEgl,
        egl_display: egl_sys::EGLDisplay,
    ) -> Result<(LibGl, egl_sys::EGLConfig, egl_sys::EGLContext), &'static str> {
        if (libegl.eglBindAPI.unwrap())(egl_sys::EGL_OPENGL_ES_API) == 0 {
            return Err("can't bind EGL_OPENGL_ES_API");
        }

        // Choose framebuffer configuration.
        let cfg_attribs = [
            egl_sys::EGL_RED_SIZE,
            8,
            egl_sys::EGL_GREEN_SIZE,
            8,
            egl_sys::EGL_BLUE_SIZE,
            8,
            egl_sys::EGL_ALPHA_SIZE,
            8,
            // egl_sys::EGL_DEPTH_SIZE,
            // 24,
            // egl_sys::EGL_STENCIL_SIZE,
            // 8,
            egl_sys::EGL_RENDERABLE_TYPE,
            egl_sys::EGL_OPENGL_ES2_BIT,
            egl_sys::EGL_NONE
        ];

        let mut egl_config = 0 as egl_sys::EGLConfig;
        let mut matched_egl_configs = 0;
        if (libegl.eglChooseConfig.unwrap())(
            egl_display,
            cfg_attribs.as_ptr() as _,
            &mut egl_config,
            1,
            &mut matched_egl_configs
        ) == 0 || matched_egl_configs != 1 {
            return Err("eglChooseConfig failed");
        }

        let egl_context = Self::new_context(libegl, egl_display, egl_config);
        if egl_context.is_null() {
            return Err("eglCreateContext failed");
        }
        
        let libgl = LibGl::try_load(| s | {
            for s in s{
                let s = CString::new(*s).unwrap();
                let p = unsafe{libegl.eglGetProcAddress.unwrap()(s.as_ptr())};
                if !p.is_null(){
                    return p
                }
            }
            0 as * const _
        }).map_err(|_| "can't load OpenGL functions")?;
        Ok((libgl, egl_config, egl_context))
    }

    unsafe fn new_context(egl: &LibEgl, display: egl_sys::EGLDisplay, config: egl_sys::EGLConfig) -> egl_sys::EGLContext {
        let attrs = [
            egl_sys::EGL_CONTEXT_MAJOR_VERSION,
            if cfg!(use_gles_3) { 3 } else { 2 },
            egl_sys::EGL_NONE,
        ];
        (egl.eglCreateContext.unwrap())(display, config, egl_sys::EGL_NO_CONTEXT, attrs.as_ptr() as _)
    }

    fn error(&self) -> egl_sys::EGLint {
        unsafe { (self.libegl.eglGetError.unwrap())() }
    }

    pub(super) fn begin_frame(&mut self) -> Result<(), egl_sys::EGLint> {
        if self.egl_context.is_null() {
            self.egl_context = unsafe { Self::new_context(&self.libegl, self.egl_display, self.egl_config) };
        }
        if self.make_current() { Ok(()) } else { Err(self.error()) }
    }

    pub(super) fn destroy_context(&mut self) {
        if self.egl_context.is_null() { return; }
        unsafe {
            (self.libegl.eglMakeCurrent.unwrap())(
                self.egl_display, egl_sys::EGL_NO_SURFACE, egl_sys::EGL_NO_SURFACE, egl_sys::EGL_NO_CONTEXT,
            );
            (self.libegl.eglDestroyContext.unwrap())(self.egl_display, self.egl_context);
        }
        self.egl_context = egl_sys::EGL_NO_CONTEXT;
    }

    pub(in crate::os::linux) fn terminate(mut self) {
        self.destroy_context();
        unsafe { (self.libegl.eglTerminate.unwrap())(self.egl_display); }
    }

    pub(crate) fn record_renderer(&self, info: &mut crate::gpu_info::GpuInfo) {
        super::super::opengl::record_gl_renderer(info, &self.libgl, &self.libegl, self.egl_display);
    }

    pub fn make_current(&self) -> bool {
        if self.egl_context.is_null() { return false; }
        unsafe {
            (self.libegl.eglMakeCurrent.unwrap())(
                self.egl_display,
                egl_sys::EGL_NO_SURFACE,
                egl_sys::EGL_NO_SURFACE,
                self.egl_context,
            ) != 0
        }
    }
}

/// The native XID / wl_egl_window outlives this EGL surface. Bind lazily so
/// initial map, ordinary presentation and recreation share the same retry path.
pub(in crate::os::linux) struct WindowSurface {
    native: egl_sys::EGLNativeWindowType,
    handle: egl_sys::EGLSurface,
    pub(super) swap_interval: Option<bool>,
    pub(in crate::os::linux) damage: EglWindowDamage,
    pub(in crate::os::linux) retry: EglRetry,
}

impl WindowSurface {
    pub(in crate::os::linux) fn new(native: egl_sys::EGLNativeWindowType) -> Self {
        Self {
            native,
            handle: egl_sys::EGL_NO_SURFACE,
            swap_interval: None,
            damage: Default::default(),
            retry: Default::default(),
        }
    }

    fn bind(&mut self, gl: &OpenglCx) -> Result<(), egl_sys::EGLint> {
        unsafe {
            if self.handle.is_null() {
                self.handle = (gl.libegl.eglCreateWindowSurface.unwrap())(
                    gl.egl_display, gl.egl_config, self.native, std::ptr::null(),
                );
                if self.handle.is_null() { return Err(gl.error()); }
            }
            if (gl.libegl.eglMakeCurrent.unwrap())(gl.egl_display, self.handle, self.handle, gl.egl_context) == 0 {
                return Err(gl.error());
            }
            if self.swap_interval.is_none() {
                self.swap_interval = Some(if gl.egl_platform == egl_sys::EGL_PLATFORM_X11_EXT {
                    egl_sys::set_window_swap_interval(&gl.libegl, gl.egl_display)
                } else {
                    // Winit paces via wl_surface.frame. Blocking on a second
                    // clock here can stall all windows behind an occluded one.
                    (gl.libegl.eglSwapInterval.unwrap())(gl.egl_display, 0) != 0
                });
            }
        }
        Ok(())
    }

    fn failed(&mut self, cx: &mut Cx, pass: PassId, error: egl_sys::EGLint) -> Result<bool, egl_sys::EGLint> {
        if error == egl_sys::EGL_BAD_SURFACE {
            self.destroy(cx.os.opengl_cx.as_ref().unwrap());
        }
        // setup_render_pass consumes paint_dirty before the swap. Only a
        // successful swap retires the repaint; context loss is display-wide.
        if error != egl_sys::EGL_CONTEXT_LOST {
            self.retry.window_failed(cx, pass, std::time::Instant::now());
        }
        Err(error)
    }

    pub(in crate::os::linux) fn context_failed(&mut self, error: egl_sys::EGLint) {
        if error == egl_sys::EGL_CONTEXT_LOST {
            // Oracle FBOs belong to the lost GL namespace.
            self.damage = Default::default();
            self.swap_interval = None;
            self.retry.reset();
        } else {
            self.damage.invalidate();
        }
    }

    fn destroy(&mut self, gl: &OpenglCx) {
        if !self.handle.is_null() {
            unsafe { (gl.libegl.eglDestroySurface.unwrap())(gl.egl_display, self.handle); }
            self.handle = egl_sys::EGL_NO_SURFACE;
            self.swap_interval = None;
        }
    }

    pub(in crate::os::linux) fn release(&mut self, cx: &Cx) {
        let gl = cx.os.opengl_cx.as_ref().unwrap();
        if gl.make_current() {
            self.damage.release_oracle(&gl.libgl);
        }
        self.destroy(gl);
    }
}

pub struct OpenglWindow {
    pub first_draw: bool,
    pub window_id: WindowId,
    pub window_geom: WindowGeom,
    pub opening_repaint_count: u32,
    pub cal_size: DVec2,
    pub xlib_window: Box<XlibWindow>,
    pub(super) surface: WindowSurface,
    pub(super) hidden: bool,
}

impl OpenglWindow {
    pub fn new(
        window_id: WindowId,
        opengl_cx: &OpenglCx,
        inner_size: DVec2,
        position: Option<DVec2>,
        title: &str
    ) -> OpenglWindow {
        // Checked "downcast" of the EGL platform display to a X11 display.
        assert_eq!(opengl_cx.egl_platform, egl_sys::EGL_PLATFORM_X11_EXT);
        let display = opengl_cx. egl_platform_display as *mut x11_sys::Display;

        let mut xlib_window = Box::new(XlibWindow::new(window_id));

        // Get X11 visual from EGL configuration.
        let visual_info = unsafe {
            let mut native_visual_id = 0;
            assert!(
                (opengl_cx.libegl.eglGetConfigAttrib.unwrap())(
                    opengl_cx.egl_display,
                    opengl_cx.egl_config,
                    egl_sys::EGL_NATIVE_VISUAL_ID as _,
                    &mut native_visual_id,
                ) != 0,
                "eglGetConfigAttrib(EGL_NATIVE_VISUAL_ID) failed",
            );

            let mut visual_template = mem::zeroed::<x11_sys::XVisualInfo>();
            visual_template.visualid = native_visual_id as _;

            let mut count = 0;
            let visual_info_ptr = x11_sys::XGetVisualInfo(
                display,
                x11_sys::VisualIDMask as c_long,
                &mut visual_template,
                &mut count,
            );
            assert!(
                !visual_info_ptr.is_null() && count == 1,
                "can't get visual from EGL configuration with XGetVisualInfo",
            );

            let visual_info = *visual_info_ptr;
            x11_sys::XFree(visual_info_ptr as *mut c_void);
            visual_info
        };

        let custom_window_chrome = false;
        xlib_window.init(title, inner_size, position, visual_info, custom_window_chrome);

        let surface = WindowSurface::new(xlib_window.window.unwrap());

        OpenglWindow {
            first_draw: true,
            window_id,
            opening_repaint_count: 0,
            cal_size: DVec2::default(),
            window_geom: xlib_window.get_window_geom(),
            xlib_window,
            surface,
            hidden: false,
        }
    }
    
    pub(super) fn expose(&mut self, cx: &mut Cx) {
        self.surface.retry.resume(cx, self.window_id);
        self.surface.damage.invalidate();
        if let Some(pass) = cx.windows[self.window_id].main_pass_id.and_then(|p| cx.passes.checked_index_mut(p)) {
            pass.paint_dirty |= pass.main_draw_list_id.is_some();
        }
    }

    pub fn resize_buffers(&mut self) -> bool {
        let cal_size = DVec2 {
            x: self.window_geom.inner_size.x * self.window_geom.dpi_factor,
            y: self.window_geom.inner_size.y * self.window_geom.dpi_factor
        };
        if self.cal_size != cal_size {
            self.cal_size = cal_size;
            // resize the framebuffer
            true
        }
        else {
            false
        }
    }
    
}
