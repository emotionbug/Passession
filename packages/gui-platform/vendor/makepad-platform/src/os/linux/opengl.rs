use {
    self::super::gl_sys, 
    gl_sys::LibGl,
    crate::{
        cx::{Cx, OsType}, 
        draw_list::DrawListId,
        draw_shader::{CxDrawShaderMapping, DrawShaderTextureInput},
        draw_vars::DRAW_CALL_TEXTURE_SLOTS,
        event::{Event, TextureHandleReadyEvent}, 
        makepad_live_id::*, 
        damage::{DamageFrame, DamageRect},
        makepad_math::{DVec2, Vec4}, 
        makepad_shader_compiler::{generate_glsl, ShaderTy},
        pass::{PassClearColor, PassClearDepth, PassId}, 
        texture::{CxTexture, Texture, TextureFormat, TexturePixel}
    }, 
    std::{
        ffi::{c_char, CStr}, fs::{remove_file, File}, io::prelude::*, mem, ptr
    }
};

// One traversal, including its sublists. None means unknown, not GL name zero.
#[derive(Default)]
struct GlDrawState {
    program: Option<u32>,
    vao: Option<u32>,
    draw_list: Option<DrawListId>,
    active_texture: Option<usize>,
    textures: [Option<(gl_sys::GLenum, u32)>; DRAW_CALL_TEXTURE_SLOTS],
    #[cfg(use_gles_3)]
    pass_includes_time: Option<bool>,
    #[cfg(use_gles_3)]
    uniform_buffers: [Option<u32>; 5], // pass, list, draw, user, live; indexed by GL binding point
}

impl GlDrawState {
    fn switch_program(&mut self, program: u32) -> bool {
        if self.program == Some(program) {
            return false;
        }
        self.program = Some(program);
        #[cfg(not(use_gles_3))]
        { self.draw_list = None; }
        true
    }

    fn switch_list(&mut self, id: DrawListId) -> bool {
        self.draw_list.replace(id) != Some(id)
    }

    fn bind_vao(&mut self, gl: &LibGl, vao: u32) {
        if self.vao != Some(vao) {
            unsafe { (gl.glBindVertexArray)(vao); }
            self.vao = Some(vao);
        }
    }

    fn invalidate_textures(&mut self) {
        self.active_texture = None;
        self.textures.fill(None);
    }

    fn switch_texture(&mut self, unit: usize, target: gl_sys::GLenum, name: u32) -> bool {
        let binding = Some((target, name));
        if self.textures[unit] == binding {
            return false;
        }
        self.textures[unit] = binding;
        true
    }

    #[cfg(use_gles_3)]
    fn bind_uniform(&mut self, gl: &LibGl, binding: &OpenglUniformBlockBinding, buffer: &OpenglBuffer) {
        if let (Some(index), Some(name)) = (binding.index, buffer.gl_buffer) {
            // Block indices can denote different blocks in different programs.
            if let Some(bound) = self.uniform_buffers.get_mut(index as usize) {
                if *bound == Some(name) {
                    return;
                }
                *bound = Some(name);
            }
            unsafe { (gl.glBindBufferBase)(gl_sys::UNIFORM_BUFFER, index, name); }
        }
    }

    fn finish(&mut self, gl: &LibGl) {
        if self.vao.is_some() {
            self.bind_vao(gl, 0);
        }
        if self.program.is_some() {
            unsafe { (gl.glUseProgram)(0); }
        }
        *self = Self::default();
    }
}

impl Cx {
    /// Invalidate GL names without deleting them: the old context already owns
    /// their destruction and the new context may reuse the same numeric names.
    #[cfg(target_os = "android")]
    pub(crate) fn invalidate_gl_resources(&mut self) {
        for texture in &mut self.textures.0.pool {
            texture.os = Default::default();
            texture.previous_platform_resource = None;
            texture.alloc = None;
            if texture.format.is_vec() {
                texture.set_updated(crate::texture::TextureUpdated::Full);
            }
        }
        for geometry in &mut self.geometries.0.pool {
            geometry.os = Default::default();
        }
        self.draw_lists.invalidate_gl_resources();
        for shader in &mut self.draw_shaders.os_shaders {
            shader.gl_shader = Default::default();
            shader.live_uniforms = Default::default();
        }
        for pass in &mut self.passes.0.pool {
            let variant = pass.os.shader_variant;
            pass.os = CxOsPass { shader_variant: variant, ..Default::default() };
            pass.paint_dirty |= pass.main_draw_list_id.is_some();
        }
        // Redraw widgets as well so active layer captures can be regenerated.
        self.redraw_all();
    }

    
    pub (crate) fn render_view(
        &mut self,
        pass_id: PassId,
        draw_list_id: DrawListId,
        zbias: &mut f32,
        zbias_step: f32,
    ) {
        let mut state = GlDrawState::default();
        self.render_view_inner(pass_id, draw_list_id, zbias, zbias_step, &mut None, &mut state);
        state.finish(self.os.gl());
    }

    fn render_view_inner(
        &mut self,
        pass_id: PassId,
        draw_list_id: DrawListId,
        zbias: &mut f32,
        zbias_step: f32,
        damage: &mut Option<(&DamageFrame, DamageRect, usize)>,
        state: &mut GlDrawState,
    ) {
        if let Some((frame, rect, ordinal)) = damage {
            if frame.skip_list(draw_list_id, *rect, ordinal, zbias) {
                return;
            }
        }
        let Some(draw_list) = self.draw_lists.checked_index(draw_list_id) else { return };
        let draw_items_len = draw_list.draw_items.len();
        let mut to_dispatch = Vec::new();
        
        for draw_item_id in 0..draw_items_len {
            if let Some(sub_list_id) = self.draw_lists[draw_list_id].draw_items[draw_item_id].kind.sub_list() {
                self.render_view_inner(
                    pass_id,
                    sub_list_id,
                    zbias,
                    zbias_step,
                    damage,
                    state,
                );
            }
            else {
                let gl = self.os.gl();
                
                let draw_list = &mut self.draw_lists[draw_list_id];
                let draw_item = &mut draw_list.draw_items[draw_item_id];
                
                let draw_call = if let Some(draw_call) = draw_item.kind.draw_call_mut() {
                    draw_call
                }else {
                    continue;
                };
                
                let cull = damage.as_mut().is_some_and(|(frame, rect, ordinal)| {
                    let cull = frame.should_cull(*ordinal, *rect);
                    *ordinal += 1;
                    cull
                });
                let sh = &self.draw_shaders.shaders[draw_call.draw_shader.draw_shader_id];
                if sh.os_shader_id.is_none() { // shader didnt compile somehow
                    continue;
                }
                if sh.mapping.uses_time {
                    self.demo_time_repaint = true;
                }
                let shp = &mut self.draw_shaders.os_shaders[sh.os_shader_id.unwrap()];
                if cull {
                    // Bias depends on traversal order, not the subset submitted.
                    *zbias += zbias_step;
                    continue;
                }
                
                draw_call.draw_call_uniforms.set_zbias(*zbias);
                *zbias += zbias_step;
                let instance_data = draw_item.instances.as_ref().unwrap();
                let instances = (instance_data.len() / sh.mapping.instances.total_slots) as u64;
                if instances == 0 {
                    continue;
                }
                let Some(geometry_id) = draw_call.geometry_id else { continue };

                let shader_variant = self.passes[pass_id].os.shader_variant;
                                 
                if shp.gl_shader[shader_variant].is_none(){
                    shp.gl_shader[shader_variant] = Some(GlShader::new(
                        self.os.gl(),
                        &shp.vertex[shader_variant],
                        &shp.pixel[shader_variant],
                        &sh.mapping,
                        &self.os_type,
                    ));
                    // Linking initializes program-local uniforms and unbinds the program.
                    state.program = None;
                }
                let shgl = shp.gl_shader[shader_variant].as_ref().unwrap();
                
                if draw_call.instance_dirty || draw_item.os.inst_vb.gl_buffer.is_none(){
                    draw_call.instance_dirty = false;
                    draw_item.os.inst_vb.update_array_buffer(gl, instance_data);
                }
                                
                let geometry = &mut self.geometries[geometry_id];
                if geometry.dirty || geometry.os.vb.gl_buffer.is_none() || geometry.os.ib.gl_buffer.is_none() {
                    geometry.os.vb.update_array_buffer(gl,&geometry.vertices);
                    // ELEMENT_ARRAY_BUFFER belongs to the current VAO, even during uploads.
                    state.bind_vao(gl, 0);
                    geometry.os.ib.update_index_buffer(gl,&geometry.indices);
                    geometry.dirty = false;
                }      
                
                let indices = geometry.indices.len();
                
                let vao = draw_item.os.vao.get_or_insert_with(Default::default);
                if vao.inst_vb != draw_item.os.inst_vb.gl_buffer
                    || vao.geom_vb != geometry.os.vb.gl_buffer
                    || vao.geom_ib != geometry.os.ib.gl_buffer
                    || vao.program != Some(shgl.program) {

                    if let Some(vao) = vao.vao.take(){
                        // Deleting the bound VAO unbinds it; GL can recycle its name immediately.
                        state.vao = None;
                        unsafe{(gl.glDeleteVertexArrays)(1, &vao)};
                    }
                        
                    vao.vao = Some(unsafe {
                        let mut vao = 0u32;
                        (gl.glGenVertexArrays)(1, &mut vao);
                        vao
                    });    
                    
                    vao.program = Some(shgl.program);
                    vao.inst_vb = draw_item.os.inst_vb.gl_buffer;
                    vao.geom_vb = geometry.os.vb.gl_buffer;
                    vao.geom_ib = geometry.os.ib.gl_buffer;
                    unsafe {
                        state.bind_vao(gl, vao.vao.unwrap());
                        // bind the vertex and indexbuffers
                        (gl.glBindBuffer)(gl_sys::ARRAY_BUFFER, vao.geom_vb.unwrap());
                        for attr in &shgl.geometries {
                            if let Some(loc) = attr.loc{
                                (gl.glVertexAttribPointer)(loc, attr.size, gl_sys::FLOAT, 0, attr.stride, attr.offset as *const () as *const _);
                                (gl.glEnableVertexAttribArray)(loc);
                            }
                        }
                        (gl.glBindBuffer)(gl_sys::ARRAY_BUFFER, vao.inst_vb.unwrap());
                        for attr in &shgl.instances {
                            if let Some(loc) = attr.loc{
                                (gl.glVertexAttribPointer)(loc, attr.size, gl_sys::FLOAT, 0, attr.stride, attr.offset as *const () as *const _);
                                (gl.glEnableVertexAttribArray)(loc);
                                (gl.glVertexAttribDivisor)(loc, 1 as gl_sys::GLuint);
                            }
                        }
                        
                        // bind the indexbuffer
                        (gl.glBindBuffer)(gl_sys::ELEMENT_ARRAY_BUFFER, vao.geom_ib.unwrap());
                        (gl.glBindBuffer)(gl_sys::ARRAY_BUFFER, 0);
                    }
                } else {
                    state.bind_vao(gl, vao.vao.unwrap());
                }
                unsafe {
                    let program_changed = state.switch_program(shgl.program);
                    if program_changed {
                        (gl.glUseProgram)(shgl.program);
                    }
                    let uniforms = &shgl.uniforms;
                    #[cfg(use_gles_3)] {
                        if uniforms.pass_uniforms_binding.index.is_some() {
                            let pass = &mut self.passes[pass_id];
                            if state.pass_includes_time.is_none() || (sh.mapping.uses_time && state.pass_includes_time == Some(false)) {
                                state.pass_includes_time = Some(pass.os.pass_uniforms.update_pass(gl, &pass.pass_uniforms, sh.mapping.uses_time));
                            }
                            state.bind_uniform(gl, &uniforms.pass_uniforms_binding, &pass.os.pass_uniforms.buffer);
                        }
                        if uniforms.draw_list_uniforms_binding.index.is_some() {
                            if state.switch_list(draw_list_id) {
                                draw_list.os.draw_list_uniforms.update_uniform_buffer(gl, draw_list.draw_list_uniforms.as_slice());
                            }
                            state.bind_uniform(gl, &uniforms.draw_list_uniforms_binding, &draw_list.os.draw_list_uniforms.buffer);
                        }
                        if uniforms.draw_call_uniforms_binding.index.is_some() {
                            let bias = draw_call.draw_call_uniforms.draw_zbias.to_bits();
                            if draw_item.os.uploaded_bias != Some(bias) {
                                draw_item.os.draw_call_uniforms.update_uniform_buffer(gl, draw_call.draw_call_uniforms.as_slice());
                                draw_item.os.uploaded_bias = Some(bias);
                            }
                            state.bind_uniform(gl, &uniforms.draw_call_uniforms_binding, &draw_item.os.draw_call_uniforms);
                        }
                        let slots = sh.mapping.user_uniforms.total_slots;
                        if slots != 0 && uniforms.user_uniforms_binding.index.is_some() {
                            let user = &mut draw_item.os.user_uniforms;
                            if draw_call.uniforms_dirty || user.buffer.gl_buffer.is_none() {
                                user.update_uniform_buffer(gl, &draw_call.user_uniforms[..slots]);
                                draw_call.uniforms_dirty = false;
                            }
                            state.bind_uniform(gl, &uniforms.user_uniforms_binding, &user.buffer);
                        }
                        state.bind_uniform(gl, &uniforms.live_uniforms_binding, &uniforms.live_uniforms);
                    }
                    #[cfg(not(use_gles_3))] {
                        // GLES2 tables are tightly packed: uploading the CPU padding
                        // can reject the entire update (notably draw_zbias).
                        if program_changed {
                            let pass = self.passes[pass_id].pass_uniforms.as_slice();
                            GlShader::set_uniform_array(gl, &uniforms.pass_uniforms, &pass[..sh.mapping.pass_uniforms.total_slots]);
                        }
                        if state.switch_list(draw_list_id) {
                            let list = draw_list.draw_list_uniforms.as_slice();
                            GlShader::set_uniform_array(gl, &uniforms.draw_list_uniforms, &list[..sh.mapping.draw_list_uniforms.total_slots]);
                        }
                        let call = draw_call.draw_call_uniforms.as_slice();
                        GlShader::set_uniform_array(gl, &uniforms.draw_call_uniforms, &call[..sh.mapping.draw_call_uniforms.total_slots]);
                        GlShader::set_uniform_array(gl, &uniforms.user_uniforms, &draw_call.user_uniforms[..sh.mapping.user_uniforms.total_slots]);
                        draw_call.uniforms_dirty = false;
                    }
                    
                    // give openXR a chance to set its depth texture
                    #[cfg(target_os="android")]
                    if self.os.in_xr_mode {
                        self.os.openxr.depth_texture_hook(gl, shgl, &sh.mapping);
                        state.invalidate_textures();
                    }
                    
                    for i in 0..sh.mapping.textures.len() {
                        let texture_id = if let Some(texture) = &draw_call.texture_slots[i] {
                            texture.texture_id()
                        }else {
                            continue;
                        };
                        let cxtexture = &mut self.textures[texture_id];

                        if cxtexture.format.is_vec(){
                            if cxtexture.update_vec_texture(gl, self.frame_trace.as_deref()) {
                                state.invalidate_textures();
                            }
                        } else if cxtexture.format.is_video() {
                            let is_initial_setup = cxtexture.setup_video_texture(gl);
                            if is_initial_setup {
                                state.invalidate_textures();
                                let e = Event::TextureHandleReady(
                                    TextureHandleReadyEvent {
                                        texture_id,
                                        handle: cxtexture.os.gl_texture.unwrap()
                                    }
                                );
                                to_dispatch.push(e);
                            }
                        }
                    }
                    for (i, slot) in sh.mapping.textures.iter().enumerate() {
                        if shgl.textures[i].loc.is_none() {
                            continue;
                        }
                        let target = match slot.ty {
                            ShaderTy::TextureOES => gl_sys::TEXTURE_EXTERNAL_OES,
                            _ => gl_sys::TEXTURE_2D,
                        };
                        let texture = draw_call.texture_slots[i].as_ref()
                            .and_then(|texture| self.textures[texture.texture_id()].os.gl_texture)
                            .unwrap_or(0);
                        if state.switch_texture(i, target, texture) {
                            if state.active_texture != Some(i) {
                                (gl.glActiveTexture)(gl_sys::TEXTURE0 + i as u32);
                                state.active_texture = Some(i);
                            }
                            (gl.glBindTexture)(target, texture);
                        }
                    }

                    if let Some(trace) = &self.frame_trace {
                        trace.draw_call(instances as usize);
                    }
                    (gl.glDrawElementsInstanced)(
                        gl_sys::TRIANGLES,
                        indices as i32,
                        gl_sys::UNSIGNED_INT,
                        ptr::null(),
                        instances as i32
                    );
                }
                
            }
        }
        if !to_dispatch.is_empty() {
            state.finish(self.os.gl());
            for event in &to_dispatch {
                self.call_event_handler(event);
            }
        }
    }
    
    pub fn set_default_depth_and_blend_mode(gl: &LibGl) {
        unsafe {
            (gl.glEnable)(gl_sys::DEPTH_TEST);
            (gl.glDepthFunc)(gl_sys::LEQUAL);
            (gl.glBlendEquationSeparate)(gl_sys::FUNC_ADD, gl_sys::FUNC_ADD);
            (gl.glBlendFuncSeparate)(gl_sys::ONE, gl_sys::ONE_MINUS_SRC_ALPHA, gl_sys::ONE, gl_sys::ONE_MINUS_SRC_ALPHA);
            (gl.glEnable)(gl_sys::BLEND);
        }
    }
    
    pub fn setup_render_pass(&mut self, pass_id: PassId,) -> Option<(DVec2,f64)> {
        self.release_idle_textures();
        let dpi_factor = self.passes[pass_id].dpi_factor.unwrap();
        let pass_rect = self.get_pass_rect(pass_id, dpi_factor).unwrap();
        let pass = &mut self.passes[pass_id];
        pass.paint_dirty = false;
        
        if pass_rect.size.x <0.5 || pass_rect.size.y < 0.5 {
            return None
        }
        
        pass.set_ortho_matrix(pass_rect.pos, pass_rect.size);
        pass.set_dpi_factor(dpi_factor);
        
        Some((pass_rect.size, dpi_factor))
    }

    pub(crate) fn gl_window_clear(&self, pass_id: PassId) -> (Vec4, f32) {
        let pass = &self.passes[pass_id];
        let color = match pass.color_textures.first().map(|target| &target.clear_color) {
            Some(PassClearColor::InitWith(color) | PassClearColor::ClearWith(color)) => *color,
            None => pass.clear_color,
        };
        let depth = match pass.clear_depth {
            PassClearDepth::InitWith(depth) | PassClearDepth::ClearWith(depth) => depth,
        };
        (color, depth)
    }

    pub(crate) fn render_gl_window(
        &mut self,
        pass_id: PassId,
        size: [i32; 2],
        (color, depth): (Vec4, f32),
        repair: Option<(&DamageFrame, DamageRect)>,
    ) {
        let pass = &self.passes[pass_id];
        let root = pass.main_draw_list_id.unwrap();
        let zbias_step = pass.zbias_step;
        let gl = self.os.gl();
        unsafe {
            (gl.glBindFramebuffer)(gl_sys::FRAMEBUFFER, 0);
            (gl.glViewport)(0, 0, size[0], size[1]);
            if let Some((_, rect)) = repair {
                let [x, y, w, h] = rect.egl();
                (gl.glScissor)(x, y, w, h);
                (gl.glEnable)(gl_sys::SCISSOR_TEST);
            }
            if !pass.dont_clear {
                (gl.glClearDepthf)(depth);
                (gl.glClearColor)(color.x, color.y, color.z, color.w);
                (gl.glClear)(gl_sys::COLOR_BUFFER_BIT | gl_sys::DEPTH_BUFFER_BIT);
            }
        }
        Self::set_default_depth_and_blend_mode(gl);
        let mut state = GlDrawState::default();
        self.render_view_inner(pass_id, root, &mut 0.0, zbias_step, &mut repair.map(|(frame, rect)| (frame, rect, 0)), &mut state);
        state.finish(self.os.gl());
        if repair.is_some() {
            unsafe { (self.os.gl().glDisable)(gl_sys::SCISSOR_TEST); }
        }
    }

    pub fn draw_pass_to_texture(
        &mut self,
        pass_id: PassId,
        override_pass_texture: Option<&Texture>,
    ) {
        let draw_list_id = self.passes[pass_id].main_draw_list_id.unwrap();
        
        let (pass_size, dpi_factor) = if let Some(pz) = self.setup_render_pass(pass_id) {
            pz
        }
        else {
            return
        };
        
        let mut clear_color = Vec4::default();
        let mut clear_depth = 1.0;
        let mut clear_flags = 0;
        let gl = self.os.gl();
        // make a framebuffer
        if self.passes[pass_id].os.gl_framebuffer.is_none() {
            unsafe {
                let mut gl_framebuffer = std::mem::MaybeUninit::uninit();
                (gl.glGenFramebuffers)(1, gl_framebuffer.as_mut_ptr());
                self.passes[pass_id].os.gl_framebuffer = Some(gl_framebuffer.assume_init());
            }
        }
        
        // bind the framebuffer
        unsafe {
            (gl.glBindFramebuffer)(gl_sys::FRAMEBUFFER, self.passes[pass_id].os.gl_framebuffer.unwrap());
        }

        let color_textures_from_fb_texture = override_pass_texture.map(|texture| {
            [crate::pass::CxPassColorTexture {
                clear_color: PassClearColor::ClearWith(self.passes[pass_id].clear_color),
                texture: texture.clone(),
            }]
        });
        let color_textures = color_textures_from_fb_texture
            .as_ref().map_or(&self.passes[pass_id].color_textures[..], |xs| &xs[..]);

        for (index, color_texture) in color_textures.iter().enumerate() {
            match color_texture.clear_color {
                PassClearColor::InitWith(_clear_color) => {
                    let cxtexture = &mut self.textures[color_texture.texture.texture_id()];
                    let size = dpi_factor * pass_size;
                    cxtexture.update_render_target(gl, size.x as usize, size.y as usize);
                    if cxtexture.take_initial(){
                       clear_color = _clear_color;
                       clear_flags |= gl_sys::COLOR_BUFFER_BIT;
                    }
                },
                PassClearColor::ClearWith(_clear_color) => {
                    let cxtexture = &mut self.textures[color_texture.texture.texture_id()];
                    let size = dpi_factor * pass_size;
                    cxtexture.update_render_target(gl, size.x as usize, size.y as usize);
                    clear_color = _clear_color;
                    clear_flags |= gl_sys::COLOR_BUFFER_BIT;
                }
            }
            self.textures[color_texture.texture.texture_id()].mark_content_changed();
            if let Some(gl_texture) = self.textures[color_texture.texture.texture_id()].os.gl_texture {
                unsafe {
                    (gl.glFramebufferTexture2D)(gl_sys::FRAMEBUFFER, gl_sys::COLOR_ATTACHMENT0 + index as u32, gl_sys::TEXTURE_2D, gl_texture, 0);
                }
            }
        }
        
        // attach/clear depth buffers, if any
        if let Some(depth_texture) = &self.passes[pass_id].depth_texture {
            match self.passes[pass_id].clear_depth {
                PassClearDepth::InitWith(_clear_depth) => {
                    let cxtexture = &mut self.textures[depth_texture.texture_id()];
                    let size = dpi_factor * pass_size;
                    cxtexture.update_depth_stencil(gl, size.x as usize, size.y as usize);
                    if cxtexture.take_initial(){
                        clear_depth = _clear_depth;
                        clear_flags |= gl_sys::DEPTH_BUFFER_BIT;
                    }
                },
                PassClearDepth::ClearWith(_clear_depth) => {
                    let cxtexture = &mut self.textures[depth_texture.texture_id()];
                    let size = dpi_factor * pass_size;
                    cxtexture.update_depth_stencil(gl, size.x as usize, size.y as usize);
                    clear_depth = _clear_depth;
                    clear_flags |= gl_sys::DEPTH_BUFFER_BIT;
                }
            }
        }
        else {
            /* unsafe { // BUGFIX. we have to create a depthbuffer for rtt without depthbuffer use otherwise it fails if there is another pass with depth
                if self.passes[pass_id].os.gl_bugfix_depthbuffer.is_none() {
                    let mut gl_renderbuf = std::mem::MaybeUninit::uninit();
                    (gl.glGenRenderbuffers)(1, gl_renderbuf.as_mut_ptr());
                    let gl_renderbuffer = gl_renderbuf.assume_init();
                    (gl.glBindRenderbuffer)(gl_sys::RENDERBUFFER, gl_renderbuffer);
                    (gl.glRenderbufferStorage)(
                        gl_sys::RENDERBUFFER,
                        gl_sys::DEPTH_COMPONENT16,
                        (pass_size.x * dpi_factor) as i32,
                        (pass_size.y * dpi_factor) as i32
                    );
                    (gl.glBindRenderbuffer)(gl_sys::RENDERBUFFER, 0);
                    self.passes[pass_id].os.gl_bugfix_depthbuffer = Some(gl_renderbuffer);
                }
                clear_depth = 1.0;
                clear_flags |= gl_sys::DEPTH_BUFFER_BIT;
                (gl.glDisable)(gl_sys::DEPTH_TEST);
                (gl.glFramebufferRenderbuffer)(gl_sys::FRAMEBUFFER, gl_sys::DEPTH_ATTACHMENT, gl_sys::RENDERBUFFER, self.passes[pass_id].os.gl_bugfix_depthbuffer.unwrap());
            }*/
        }

        // HACK(eddyb) drain error queue, so that we can check erors below.
        //while unsafe { (gl.glGetError)() } != 0 {}

        unsafe {
            let (x, mut y) = (0, 0);
            let width = (pass_size.x * dpi_factor) as u32;
            let height = (pass_size.y * dpi_factor) as u32;

            // HACK(eddyb) to try and match DirectX and Metal conventions, we
            // need the viewport to be placed on the other end of the Y axis.
            if let [color_texture] = color_textures {
                let cxtexture = &mut self.textures[color_texture.texture.texture_id()];
                if cxtexture.os.gl_texture.is_some() {
                    let alloc_height = cxtexture.alloc.as_ref().unwrap().height as u32;
                    if alloc_height > height {
                        y = alloc_height - height;
                    }
                }
            }

            (gl.glViewport)(x as i32, y as i32, width as i32, height as i32);
            
           //assert_eq!((gl.glGetError)(), 0, "glViewport({x}, {y}, {width}, {height}) failed");
        }

        if clear_flags != 0 {
            unsafe {
                if clear_flags & gl_sys::DEPTH_BUFFER_BIT != 0 {
                    (gl.glClearDepthf)(clear_depth);
                }
                (gl.glClearColor)(clear_color.x, clear_color.y, clear_color.z, clear_color.w);
                (gl.glClear)(clear_flags);
            }
        }
        Self::set_default_depth_and_blend_mode(self.os.gl());
        
        let mut zbias = 0.0;
        let zbias_step = self.passes[pass_id].zbias_step;
        
        self.render_view(
            pass_id,
            draw_list_id,
            &mut zbias,
            zbias_step,
        );
        
        unsafe {
            (self.os.gl().glBindFramebuffer)(gl_sys::FRAMEBUFFER, 0);
            //(gl.glFinish)();
        }
    }
    
    pub fn opengl_compile_shaders(&mut self) {
        //let p = profile_start();
        for draw_shader_ptr in &self.draw_shaders.compile_set {
            if let Some(item) = self.draw_shaders.ptr_to_item.get(&draw_shader_ptr) {
                let cx_shader = &mut self.draw_shaders.shaders[item.draw_shader_id];
                let draw_shader_def = self.shader_registry.draw_shader_defs.get(&draw_shader_ptr);
                
                #[cfg(use_gles_3)]
                let glsl_options = generate_glsl::GlslOptions{
                    use_ovr_multiview: self.os_type.has_xr_mode(),
                    use_uniform_buffers: true,
                    use_inout: true,
                };
                #[cfg(not(use_gles_3))]
                let glsl_options = generate_glsl::GlslOptions{
                    use_ovr_multiview: false,
                    use_uniform_buffers: false,
                    use_inout: false,
                };
                                
                let vertex = generate_glsl::generate_vertex_shader(
                    draw_shader_def.as_ref().unwrap(),
                    &cx_shader.mapping.const_table,
                    &self.shader_registry,
                    glsl_options
                );
                
                let pixel = generate_glsl::generate_pixel_shader(
                    draw_shader_def.as_ref().unwrap(),
                    &cx_shader.mapping.const_table,
                    &self.shader_registry,
                   glsl_options
                );
                
                if cx_shader.mapping.flags.debug {
                    crate::log!("{}\n{}", vertex, pixel);
                }
                
                // lets see if we have the shader already
                for (index, ds) in self.draw_shaders.os_shaders.iter().enumerate() {
                    if ds.vertex[0] == vertex && ds.pixel[0] == pixel {
                        cx_shader.os_shader_id = Some(index);
                        break;
                    }
                }
                
                if cx_shader.os_shader_id.is_none() {
                    let shp = CxOsDrawShader::new(self.os.gl(), &vertex, &pixel, &self.os_type);
                    cx_shader.os_shader_id = Some(self.draw_shaders.os_shaders.len());
                    self.draw_shaders.os_shaders.push(shp);
                }
            }
        }
        self.draw_shaders.compile_set.clear();
    }
/*
    pub fn maybe_warn_hardware_support(&self) {
        // Temporary warning for Adreno failing at compiling shaders that use samplerExternalOES.
        
    }*/
}

const NUM_SHADER_VARIANTS:usize = 2;

pub struct CxOsDrawShader {
    pub gl_shader: [Option<GlShader>;NUM_SHADER_VARIANTS],
    pub in_vertex: String,
    pub in_pixel: String,
    pub vertex: [String;NUM_SHADER_VARIANTS],
    pub pixel: [String;NUM_SHADER_VARIANTS],
    //pub const_table_uniforms: OpenglBuffer,
    pub live_uniforms: OpenglBuffer
}

#[cfg(not(use_gles_3))]
pub struct GlShaderUniforms{
    pub pass_uniforms: OpenglUniform,
    pub draw_list_uniforms: OpenglUniform,
    pub draw_call_uniforms: OpenglUniform,
    pub user_uniforms: OpenglUniform,
    pub live_uniforms: OpenglUniform,
    pub const_table_uniform: OpenglUniform,
}
#[cfg(not(use_gles_3))]
impl GlShaderUniforms{
    fn new(gl:&LibGl, program:u32, _mapping:&CxDrawShaderMapping)->Self{
        Self{
            pass_uniforms: GlShader::opengl_get_uniform(gl, program, "pass_table"),
            draw_list_uniforms: GlShader::opengl_get_uniform(gl, program, "draw_list_table"),
            draw_call_uniforms: GlShader::opengl_get_uniform(gl, program, "draw_call_table"),
            user_uniforms: GlShader::opengl_get_uniform(gl, program, "user_table"),
            live_uniforms: GlShader::opengl_get_uniform(gl, program, "live_table"),
            const_table_uniform: GlShader::opengl_get_uniform(gl, program, "const_table"),
        }
    }
}

#[cfg(use_gles_3)]
pub struct GlShaderUniforms{
    pub pass_uniforms_binding: OpenglUniformBlockBinding,
    pub draw_list_uniforms_binding: OpenglUniformBlockBinding,
    pub draw_call_uniforms_binding: OpenglUniformBlockBinding,
    pub user_uniforms_binding: OpenglUniformBlockBinding,
    pub live_uniforms_binding: OpenglUniformBlockBinding,
    pub const_table_uniform: OpenglUniform,
    pub live_uniforms: OpenglBuffer,
}
#[cfg(use_gles_3)]
impl GlShaderUniforms{
    fn new(gl:&LibGl, program:u32, mapping:&CxDrawShaderMapping)->Self{
        let live_uniforms_binding = GlShader::opengl_get_uniform_block_binding(gl, program, "liveUniforms");
        let mut live_uniforms = OpenglBuffer::default();
        if live_uniforms_binding.index.is_some() && !mapping.live_uniforms_buf.is_empty() {
            live_uniforms.update_uniform_buffer(gl, &mapping.live_uniforms_buf);
        }
        
        Self{
            pass_uniforms_binding: GlShader::opengl_get_uniform_block_binding(gl, program, "passUniforms"),
            draw_list_uniforms_binding: GlShader::opengl_get_uniform_block_binding(gl, program, "draw_listUniforms"),
            draw_call_uniforms_binding: GlShader::opengl_get_uniform_block_binding(gl, program, "draw_callUniforms"),
            user_uniforms_binding: GlShader::opengl_get_uniform_block_binding(gl, program, "userUniforms"),
            live_uniforms_binding,
            const_table_uniform: GlShader::opengl_get_uniform(gl, program, "const_table"),
            live_uniforms,
        }
    }
}

pub struct GlShader {
    pub program: u32,
    pub geometries: Vec<OpenglAttribute>,
    pub instances: Vec<OpenglAttribute>,
    pub textures: Vec<OpenglUniform>,
    pub xr_depth_texture: OpenglUniform, 
    // all these things need to be uniform buffers
    pub uniforms: GlShaderUniforms
        
}

impl GlShader{
    pub fn new(gl: &LibGl, vertex: &str, pixel: &str, mapping: &CxDrawShaderMapping, os_type: &OsType)->Self{
        // On OpenHarmony, re-using cached shaders doesn't work properly yet.
        #[cfg(ohos_sim)]
        unsafe fn read_cache(_gl: &LibOpenGl, _vertex: &str, _pixel: &str, _os_type: &OsType) -> Option<gl_sys::GLuint> {
            None
        }
                
        #[cfg(not(ohos_sim))]
        unsafe fn read_cache(gl: &LibGl, vertex: &str, pixel: &str, os_type: &OsType) -> Option<gl_sys::GLuint> {
            if let Some(cache_dir) = os_type.get_cache_dir() {
                let shader_hash = live_id!(shader).str_append(&vertex).str_append(&pixel);
                let mut base_filename = format!("{}/shader_{:08x}", cache_dir, shader_hash.0);

                match os_type {
                    OsType::Android(params) => {
                        base_filename = format!("{}_av{}_bn{}_kv{}", base_filename, params.android_version, params.build_number, params.kernel_version);
                    },
                    _ => (),
                };

                let filename = format!("{}.bin", base_filename);

                if let Ok(mut cache_file) = File::open(&filename) {
                    let mut binary = Vec::new();
                    let mut format_bytes = [0u8; 4];
                    match cache_file.read(&mut format_bytes) {
                        Ok(_bytes_read) => {
                            let binary_format = u32::from_be_bytes(format_bytes);
                            match cache_file.read_to_end(&mut binary) {
                                Ok(_full_bytes) => {
                                    let mut version_consistency_conflict = false;
                                    // On Android, invalidate the cached file if there have been significant system updates
                                    match os_type {
                                        OsType::Android(params) => {
                                            let current_filename = format!("{}/shader_{:08x}_av{}_bn{}_kv{}.bin", cache_dir, shader_hash.0, params.android_version, params.build_number, params.kernel_version);
                                            version_consistency_conflict = filename != current_filename;
                                        },
                                        _ => (),
                                    };
                    
                                    if !version_consistency_conflict {
                                        let program = (gl.glCreateProgram)();
                                        (gl.glProgramBinary)(program, binary_format, binary.as_ptr() as *const _, binary.len() as i32);
                                        if let Some(error) = GlShader::opengl_has_shader_error(gl, false, program as usize, "") {
                                            crate::error!("ERROR::SHADER::CACHE::PROGRAM_BINARY_FAILED\n{}", error);
                                            (gl.glDeleteProgram)(program);
                                            return None;
                                        }
                                        return Some(program);
                                    } else {
                                        // Version mismatch, delete the old cache file
                                        let _ = remove_file(&filename);
                                    }
                                }
                                Err(e) => {
                                    crate::warning!("Failed to read the full shader cache file {filename}, error: {e}");
                                }
                            }
                        }
                        Err(e) => {
                            crate::warning!("Failed to read format bytes from shader cache file {filename}, error: {e}");
                        }
                    }
                } else {
                    // crate::debug!("File was not in shader cache: {filename}");
                }
            } else {
                //crate::warning!("No cache directory available for shader cache");
            }
            None
        }
        
        unsafe {
            let program = if let Some(program) = read_cache(gl, &vertex,&pixel,os_type){
                program
            }
            else{ 
                let vs = (gl.glCreateShader)(gl_sys::VERTEX_SHADER);
                (gl.glShaderSource)(vs, 1, [vertex.as_ptr() as *const _].as_ptr(), ptr::null());
                (gl.glCompileShader)(vs);
                //println!("{}", Self::opengl_get_info_log(true, vs as usize, &vertex));
                if let Some(error) = Self::opengl_has_shader_error(gl, true, vs as usize, &vertex) {
                    panic!("ERROR::SHADER::VERTEX::COMPILATION_FAILED\n{}", error);
                }
                let fs = (gl.glCreateShader)(gl_sys::FRAGMENT_SHADER);
                (gl.glShaderSource)(fs, 1, [pixel.as_ptr() as *const _].as_ptr(), ptr::null());
                (gl.glCompileShader)(fs);
                //println!("{}", Self::opengl_get_info_log(true, fs as usize, &fragment));
                if let Some(error) = Self::opengl_has_shader_error(gl, true, fs as usize, &pixel) {
                    panic!("ERROR::SHADER::FRAGMENT::COMPILATION_FAILED\n{}", error);
                }
                
                let program = (gl.glCreateProgram)();
                (gl.glAttachShader)(program, vs);
                (gl.glAttachShader)(program, fs);
                (gl.glLinkProgram)(program);
                if let Some(error) = Self::opengl_has_shader_error(gl, false, program as usize, "") {
                    panic!("ERROR::SHADER::LINK::COMPILATION_FAILED\n{}", error);
                }
                (gl.glDeleteShader)(vs);
                (gl.glDeleteShader)(fs);
            
                #[cfg(not(ohos_sim))] // caching doesn't work properly on OpenHarmony
                if let Some(cache_dir) = os_type.get_cache_dir() {
                    let mut binary = Vec::new();
                    let mut binary_len = 0;
                    (gl.glGetProgramiv)(program, gl_sys::PROGRAM_BINARY_LENGTH, &mut binary_len);
                    if binary_len != 0 {
                        binary.resize(binary_len as usize, 0u8);
                        let mut return_size = 0i32;
                        let mut binary_format = 0u32;
                        (gl.glGetProgramBinary)(program, binary.len() as i32, &mut return_size as *mut _, &mut binary_format as *mut _, binary.as_mut_ptr() as *mut _);
                        if return_size != 0 {
                            // crate::log!("GOT FORMAT {}", format);
                            let shader_hash = live_id!(shader).str_append(&vertex).str_append(&pixel);
                            let mut filename = format!("{}/shader_{:08x}", cache_dir, shader_hash.0);

                            match os_type {
                                OsType::Android(params) => {
                                    filename = format!("{}_av{}_bn{}_kv{}", filename, params.android_version, params.build_number, params.kernel_version);
                                },
                                _ => (),
                            };

                            filename = format!("{}.bin", filename);

                            binary.resize(return_size as usize, 0u8);
                            match File::create(&filename) {
                                Ok(mut cache)  => {
                                    let _res1 = cache.write_all(&binary_format.to_be_bytes());
                                    let _res2 = cache.write_all(&binary);
                                    if _res1.is_err() || _res2.is_err() {
                                        crate::error!("Failed to write shader binary to shader cache {filename}");
                                    }
                                }
                                Err(e) => {
                                    crate::error!("Failed to write shader cache to {filename}, error: {e}");
                                }
                            }
                        }
                    }
                }
                program
            };
            
            (gl.glUseProgram)(program);
            
            let uniforms = GlShaderUniforms::new(gl, program, mapping);
            
            // Sampler-to-unit assignments belong to the linked program, not the bound textures.
            let textures = Self::opengl_get_texture_slots(gl, program, &mapping.textures);
            for (unit, sampler) in textures.iter().enumerate() {
                if let Some(loc) = sampler.loc {
                    (gl.glUniform1i)(loc, unit as i32);
                }
            }
            
            #[cfg(not(use_gles_3))]
            GlShader::set_uniform_array(gl, &uniforms.live_uniforms, &mapping.live_uniforms_buf);

            let ct = &mapping.const_table.table;
            if ct.len()>0 {
                GlShader::set_uniform_array(gl, &uniforms.const_table_uniform, ct);
            }
            
            (gl.glUseProgram)(0);              
                        
            let t = Self{
                program,
                geometries:Self::opengl_get_attributes(gl, program, "packed_geometry_", mapping.geometries.total_slots),
                instances: Self::opengl_get_attributes(gl, program, "packed_instance_", mapping.instances.total_slots),
                textures,
                xr_depth_texture: Self::opengl_get_uniform(gl, program, "xr_depth_texture"),
                uniforms
            };
            t
        }
    }

    
    pub fn set_uniform_array(gl: &LibGl, loc: &OpenglUniform, array: &[f32]) {
        if let Some(loc) = loc.loc{
            unsafe {
                (gl.glUniform1fv)(loc, array.len() as i32, array.as_ptr());
            }
        }
    }
    
    pub fn opengl_get_uniform(gl: &LibGl, program: u32, name: &str) -> OpenglUniform {
        unsafe {
            let loc = (gl.glGetUniformLocation)(program, std::ffi::CString::new(name).unwrap().as_ptr());
            OpenglUniform {
                loc: if loc < 0{None} else {Some(loc)},
            }
        }
    }
    
    pub fn opengl_get_uniform_block_binding(gl: &LibGl, program: u32, name: &str) -> OpenglUniformBlockBinding{
        unsafe {
            let index = (gl.glGetUniformBlockIndex)(program, std::ffi::CString::new(name).unwrap().as_ptr()) as i32;
            if index < 0{
                return OpenglUniformBlockBinding {
                    index: None,
                }
            }
            // make the binding the same as the index for ease of use
            (gl.glUniformBlockBinding)(program, index as u32, index as u32);
            
            OpenglUniformBlockBinding {
                index: Some(index as u32),
            }
        }
    }
    
    pub fn opengl_get_info_log(gl: &LibGl, compile: bool, shader: usize, source: &str) -> String {
        unsafe {
            let mut length = 0;
            if compile {
                (gl.glGetShaderiv)(shader as u32, gl_sys::INFO_LOG_LENGTH, &mut length);
            } else {
                (gl.glGetProgramiv)(shader as u32, gl_sys::INFO_LOG_LENGTH, &mut length);
            }
            // A rejected program binary may have no diagnostic at all. The
            // reported/written lengths bound the bytes; no C string scan is safe
            // for an empty log or a driver that omits the trailing terminator.
            let mut log = vec![0u8; length.max(0) as usize];
            if !log.is_empty() {
                let mut written = 0;
                if compile {
                    (gl.glGetShaderInfoLog)(shader as u32, length, &mut written, log.as_mut_ptr().cast());
                } else {
                    (gl.glGetProgramInfoLog)(shader as u32, length, &mut written, log.as_mut_ptr().cast());
                }
                log.truncate(written.max(0) as usize);
            }
            let mut r = String::from_utf8_lossy(&log).into_owned();
            r.push_str("\n");
            let split = source.split("\n");
            for (line, chunk) in split.enumerate() {
                r.push_str(&(line + 1).to_string());
                r.push_str(":");
                r.push_str(chunk);
                r.push_str("\n");
            }
            r
        }
    }
    
    pub fn opengl_has_shader_error(gl: &LibGl, compile: bool, shader: usize, source: &str) -> Option<String> {
        //None
        unsafe {
            
            let mut success = gl_sys::TRUE as i32;
            
            if compile {
                (gl.glGetShaderiv)(shader as u32, gl_sys::COMPILE_STATUS, &mut success);
            }
            else {
                (gl.glGetProgramiv)(shader as u32, gl_sys::LINK_STATUS, &mut success);
            };
            
            if success != gl_sys::TRUE as i32 {
                Some(Self::opengl_get_info_log(gl, compile, shader, source))
            }
            else {
                None
            }
        }
    }
    
    pub fn opengl_get_attributes(gl: &LibGl, program: u32, prefix: &str, slots: usize) -> Vec<OpenglAttribute> {
        let mut attribs = Vec::new();
        
        fn ceil_div4(base: usize) -> usize {
            let r = base >> 2;
            if base & 3 != 0 {
                return r + 1
            }
            r
        }
        
        let stride = (slots * mem::size_of::<f32>()) as i32;
        let num_attr = ceil_div4(slots);
        for i in 0..num_attr {
            let mut name0 = prefix.to_string();
            name0.push_str(&i.to_string());
            name0.push_str("\0");
            
            let mut size = ((slots - i * 4)) as i32;
            if size > 4 {
                size = 4;
            }
            unsafe {
                attribs.push(
                    OpenglAttribute {
                        name: name0.to_string(),
                        loc: {
                            let loc = (gl.glGetAttribLocation)(program, name0.as_ptr() as *const _);
                            if loc < 0{None}else{Some(loc as u32)}
                            
                        },
                        offset: (i * 4 * mem::size_of::<f32>()) as usize,
                        size: size,
                        stride: stride
                    }
                )
            }
        }
        attribs
    }
    
    
    pub fn opengl_get_texture_slots(gl: &LibGl, program: u32, texture_slots: &Vec<DrawShaderTextureInput>) -> Vec<OpenglUniform> {
        let mut gl_texture_slots = Vec::new();
        
        for slot in texture_slots {
            let mut name0 = "ds_".to_string();
            name0.push_str(&slot.id.to_string());
            name0.push_str("\0");
            unsafe {
                let loc = (gl.glGetUniformLocation)(program, name0.as_ptr().cast());
                // crate::warning!("opengl_get_texture_slots(): texture slot: ({:?}, {:?}), name0: {:X?}, loc: {loc:#X}", slot.id, slot.ty, name0.as_bytes());
                gl_texture_slots.push(OpenglUniform { loc: if loc<0{None}else{Some(loc)} });
            }
        }
        gl_texture_slots
    }

    pub fn free_resources(self, gl: &LibGl){
        #[cfg(use_gles_3)]
        {
            let mut live = self.uniforms.live_uniforms;
            live.free_resources(gl);
        }
        unsafe{
            (gl.glDeleteProgram)(self.program);
        }
    }
}

impl CxOsDrawShader {
    pub fn new(gl:&LibGl, in_vertex: &str, in_pixel: &str, os_type: &OsType) -> Self {
        // Check if GL_OES_EGL_image_external extension is available in the current device, otherwise do not attempt to use in the shaders.
        let available_extensions = get_gl_string(gl, gl_sys::EXTENSIONS);
        let is_external_texture_supported = available_extensions.split_whitespace().any(|ext| ext == "GL_OES_EGL_image_external");

        // GL_OES_EGL_image_external is not well supported on Android emulators with macOS hosts.
        // Because there's no bullet-proof way to check the emualtor host at runtime, we're currently disabling external texture support on all emulators.
        let is_emulator = match os_type {
            OsType::Android(params) => params.is_emulator,
            OsType::OpenHarmony(_) => true, // TODO FIXME: detect whether we're running on an OHOS emulator
            _ => false,
        };

        // Some Android devices running Adreno GPUs suddenly stopped compiling shaders when passing the samplerExternalOES sampler to texture2D functions. 
        // This seems like a driver bug (no confirmation from Qualcomm yet).
        // Therefore we're disabling the external texture support for Adreno until this is fixed.
        let is_vendor_adreno = get_gl_string(gl, gl_sys::RENDERER).contains("Adreno"); 
        
        let (tex_ext_import, tex_ext_sampler) = if is_external_texture_supported && !is_vendor_adreno && !is_emulator {(
            "#extension GL_OES_EGL_image_external : require\n",
            "vec4 sample2dOES(samplerExternalOES sampler, vec2 pos){ return texture2D(sampler, vec2(pos.x, pos.y));}"
        )}
        else{
            ("","")
        };
        
        // Currently, these shaders are only compatible with `#version 100` through `#version 300 es`.
        // Version 310 and later have removed/deprecated some features that we currently use:
        // * error C7616: global function texture2D is removed after version 310
        // * error C1121: transpose: function (builtin) redefinition/overload not allowed
        // * error C5514: 'attribute' is deprecated and removed from this profile, use 'in/out' instead
        // * error C7614: GLSL ES doesn't allow use of reserved word attribute
        // * error C7614: GLSL ES doesn't allow use of reserved word varying
        
        // check if we are running in XR or not
        
        //#extension GL_OVR_multiview2 : require
       // layout(num_views=2) in;
        let depth_clip = "
            uniform sampler2DArray xr_depth_texture;
            vec4 depth_clip(vec4 world, vec4 color, float clip){
                vec4 cube_depth_camera_position = pass.depth_projection[VIEW_ID] * pass.depth_view[VIEW_ID] * world;
                
                vec3 cube_depth_camera_position_hc = cube_depth_camera_position.xyz / cube_depth_camera_position.w;
                cube_depth_camera_position_hc = cube_depth_camera_position_hc*0.5f + 0.5f;
                
                vec3 depth_view_coord = vec3(cube_depth_camera_position_hc.xy, VIEW_ID);
                
                gl_FragDepth = cube_depth_camera_position_hc.z;
                
                float depth_view_eye_z = texture(xr_depth_texture, depth_view_coord).r;
                if(clip  < 0.5 || depth_view_eye_z >= cube_depth_camera_position_hc.z){
                    return color;
                }
                return vec4(0.0,0.0,0.0,0.0);
            }
        ";
        #[cfg(use_gles_3)]
        let nop_depth_clip="
            vec4 depth_clip(vec4 w, vec4 c, float clip){return c;}
        ";
        #[cfg(not(use_gles_3))]
        let nop_depth_clip="";
                
        #[cfg(use_gles_3)]
        let (version, vertex_exts, pixel_exts, vertex_defs, pixel_defs, sampler) = if os_type.has_xr_mode(){(
            "#version 300 es",
            // Vertex shader
            "
            #define VIEW_ID 0
            #extension GL_OVR_multiview2 : require
            layout(num_views=2) in;
            ",
            // Pixel shader
            "
            #define VIEW_ID 0
            #extension GL_OVR_multiview2 : require
            ",
            "",
            "out vec4 fragColor;",
            "
            vec4 depth_clip(vec4 w, vec4 c, float clip);
            vec4 sample2d(sampler2D sampler, vec2 pos){{return texture(sampler, vec2(pos.x, pos.y));}} 
            vec4 sample2d_rt(sampler2D sampler, vec2 pos){{return texture(sampler, vec2(pos.x, 1.0 - pos.y));}} 
            " 
        )}
        else{(
            "#version 300 es",
            "",
            "",
            "",
            "out vec4 fragColor;",
            "
            vec4 depth_clip(vec4 w, vec4 c, float clip);
            vec4 sample2d(sampler2D sampler, vec2 pos){{return texture(sampler, vec2(pos.x, pos.y));}} 
            vec4 sample2d_rt(sampler2D sampler, vec2 pos){{return texture(sampler, vec2(pos.x, 1.0 - pos.y));}} 
            " 
        )};
        
        #[cfg(not(use_gles_3))]
        let (version, vertex_exts, pixel_exts, vertex_defs, pixel_defs, sampler) = (
            "#version 100",
            "",
            "",
            "",
            "",
            "
            vec4 depth_clip(vec4 w, vec4 c, float clip){return c;}
            vec4 sample2d(sampler2D sampler, vec2 pos){{return texture2D(sampler, vec2(pos.x, pos.y));}} 
            vec4 sample2d_rt(sampler2D sampler, vec2 pos){{return texture2D(sampler, vec2(pos.x, 1.0 - pos.y));}} 
            " 
        );
        
        /*
        let transpose_impl = "
        mat4 transpose(mat4 m){{return mat4(m[0][0],m[1][0],m[2][0],m[3][0],m[0][1],m[1][1],m[2][1],m[3][1],m[0][2],m[1][2],m[2][2],m[3][3], m[3][0], m[3][1], m[3][2], m[3][3]);}}
        mat3 transpose(mat3 m){{return mat3(m[0][0],m[1][0],m[2][0],m[0][1],m[1][1],m[2][1],m[0][2],m[1][2],m[2][2]);}}
        mat2 transpose(mat2 m){{return mat2(m[0][0],m[1][0],m[0][1],m[1][1]);}}
        ";
        */
        let vertex = format!("{version}
            {vertex_exts}
            {tex_ext_import}
            precision highp float;
            precision highp int;
            {sampler}
            {tex_ext_sampler}
            {vertex_defs}
            {in_vertex}\0",
        );
        //crate::log!("{}", vertex.replace("int mvo = 0;","int mvo = gl_ViewID_OVR==0?0:16;"));
        let pixel = format!("{version}
            {pixel_exts}
            {tex_ext_import}
            #extension GL_OES_standard_derivatives : enable
            precision highp float;
            precision highp int;
            {sampler}
            {tex_ext_sampler}
            {pixel_defs}
            {in_pixel}
            {nop_depth_clip}
            \0",
        );
        // lets fetch the uniform positions for our uniforms
        CxOsDrawShader {
            in_vertex: in_vertex.to_string(),
            in_pixel: in_pixel.to_string(),
            vertex: [
                vertex.clone(), 
                vertex.replace("#define VIEW_ID 0","#define VIEW_ID gl_ViewID_OVR")
            ],
            pixel: [
                pixel.clone(),
                pixel
                .replace("#define VIEW_ID 0","#define VIEW_ID gl_ViewID_OVR")
                .replace(nop_depth_clip, depth_clip),
            ],
            gl_shader: [None,None],
            //const_table_uniforms: Default::default(),
            live_uniforms: Default::default(),
        }
    }

    pub fn free_resources(&mut self, gl: &LibGl){
        for gl_shader in &mut self.gl_shader{
            if let Some(gl_shader) = gl_shader.take(){
                gl_shader.free_resources(gl);
            }
        }
    }
}


fn get_gl_string(gl: &LibGl, key: gl_sys::GLenum) -> String {
    unsafe {
        let string_ptr = (gl.glGetString)(key) as *const c_char;
        if string_ptr == ptr::null(){
            return String::new()
        }
        CStr::from_ptr(string_ptr).to_string_lossy().into_owned()
    }
}

/// Read implementation strings only after this thread has made its GL context current.
pub(crate) fn record_gl_renderer(
    info: &mut crate::gpu_info::GpuInfo,
    gl: &LibGl,
    egl: &super::egl_sys::LibEgl,
    display: super::egl_sys::EGLDisplay,
) {
    if info.native_renderer.is_some() {
        return;
    }
    let egl_vendor = unsafe {
        let ptr = (egl.eglQueryString.unwrap())(display, super::egl_sys::EGL_VENDOR);
        (!ptr.is_null()).then(|| CStr::from_ptr(ptr).to_string_lossy().into_owned())
    };
    let version = get_gl_string(gl, gl_sys::VERSION);
    if version.is_empty() {
        return; // No current context.
    }
    info.record_native_renderer(crate::gpu_info::GpuRenderer {
        api: "OpenGL ES",
        renderer: get_gl_string(gl, gl_sys::RENDERER),
        vendor: Some(get_gl_string(gl, gl_sys::VENDOR)),
        version: Some(version),
        shading_language_version: Some(get_gl_string(gl, gl_sys::SHADING_LANGUAGE_VERSION)),
        egl_vendor,
        ..Default::default()
    });
}

#[derive(Default, Clone, Debug)]
pub struct OpenglAttribute {
    pub name:String,
    pub loc: Option<u32>,
    pub size: i32,
    pub offset: usize,
    pub stride: i32
}

#[derive(Debug, Default, Clone)]
pub struct OpenglUniform {
    pub loc: Option<i32>,
    //pub name: String,
}


#[derive(Debug, Default, Clone)]
pub struct OpenglUniformBlockBinding {
    pub index: Option<u32>,
}

// The snapshot follows the buffer, not the draw call: a list slot may be
// recycled, re-drawn with identical data, or replayed for another damage rect.
#[cfg(use_gles_3)]
#[derive(Clone, Default)]
pub struct GlUniformBuffer {
    buffer: OpenglBuffer,
    uploaded: Vec<f32>,
}

#[cfg(use_gles_3)]
impl GlUniformBuffer {
    fn matches(&self, data: &[f32], slots: usize) -> bool {
        self.buffer.gl_buffer.is_some() && self.uploaded.len() == data.len()
            && self.uploaded[..slots].iter().zip(data).all(|(a, b)| a.to_bits() == b.to_bits())
    }

    fn upload(&mut self, gl: &LibGl, data: &[f32]) {
        self.buffer.update_uniform_buffer(gl, data);
        self.uploaded.clear();
        self.uploaded.extend_from_slice(data);
    }

    pub(crate) fn update_uniform_buffer(&mut self, gl: &LibGl, data: &[f32]) {
        if !self.matches(data, data.len()) {
            self.upload(gl, data);
        }
    }

    fn update_pass(&mut self, gl: &LibGl, pass: &crate::pass::PassUniforms, uses_time: bool) -> bool {
        const TIME: usize = mem::offset_of!(crate::pass::PassUniforms, time) / mem::size_of::<f32>();
        let data = pass.as_slice();
        // Time changes every frame. Defer a time-only update until the first
        // shader that actually reads it; the last field after time is padding.
        if self.matches(data, TIME) {
            if self.uploaded[TIME].to_bits() == data[TIME].to_bits() {
                return true;
            }
            if !uses_time {
                return false;
            }
        }
        self.upload(gl, data);
        true
    }
}

#[derive(Clone, Default)]
pub struct CxOsGeometry {
    pub vb: OpenglBuffer,
    pub ib: OpenglBuffer,
}

impl CxOsGeometry{
    pub fn free_resources(&mut self, gl:&LibGl){
        self.vb.free_resources(gl);
        self.ib.free_resources(gl);
    }
}
    

/*
#[derive(Default, Clone)]
pub struct OpenglTextureSlot {
    pub loc: isize,
    pub name: String
}
*/
#[derive(Clone, Default)]
pub struct CxOsDrawList {
    #[cfg(use_gles_3)]
    draw_list_uniforms: GlUniformBuffer,
}

#[derive(Default, Clone)]
pub struct CxOsDrawCallVao {
    pub vao: Option<u32>,
    pub program: Option<u32>,
    pub inst_vb: Option<u32>,
    pub geom_vb: Option<u32>,
    pub geom_ib: Option<u32>,
}

impl CxOsDrawCallVao {
    pub fn free(self, gl: &LibGl){
        if let Some(vao) = self.vao{
            unsafe{(gl.glDeleteVertexArrays)(1, &vao)};
        }
    }    
}

#[derive(Default, Clone)]
pub struct CxOsDrawCall {
    #[cfg(use_gles_3)]
    pub draw_call_uniforms: OpenglBuffer,
    #[cfg(use_gles_3)]
    uploaded_bias: Option<u32>,
    #[cfg(use_gles_3)]
    pub user_uniforms: GlUniformBuffer,
    pub inst_vb: OpenglBuffer,
    pub vao: Option<CxOsDrawCallVao>,
}

impl CxOsDrawCall {
    pub fn free_resources(&mut self, gl:&LibGl){
        self.inst_vb.free_resources(gl);
        #[cfg(use_gles_3)]
        {
            self.draw_call_uniforms.free_resources(gl);
            self.uploaded_bias = None;
            self.user_uniforms.buffer.free_resources(gl);
        }
        if let Some(vao) = self.vao.take(){
            vao.free(gl);
        }
    }    
}

#[derive(Clone, Default)]
pub struct CxOsTexture {
    pub gl_texture: Option<u32>,
    pub gl_renderbuffer: Option<u32>,
    vec_mip_level: Option<Option<usize>>,
}

impl CxOsTexture {
    pub(crate) fn release_idle(&mut self, gl: &LibGl) {
        if let Some(texture) = self.gl_texture.take() {
            unsafe { (gl.glDeleteTextures)(1, &texture); }
        }
        if let Some(renderbuffer) = self.gl_renderbuffer.take() {
            unsafe { (gl.glDeleteRenderbuffers)(1, &renderbuffer); }
        }
        self.vec_mip_level = None;
    }
}

impl CxTexture {

    fn update_vec_texture(&mut self, gl: &LibGl, trace: Option<&crate::frame_trace::FrameTrace>) -> bool {
        let updated = self.updated();
        if updated.is_empty() {
            return false;
        }

        let alloc = self.format.as_vec_alloc().unwrap();
        let mip_level = match &self.format {
            TextureFormat::VecMipBGRAu8_32 { max_level, .. } => Some(*max_level),
            _ => None,
        };
        let reallocate = self.alloc.as_ref() != Some(&alloc)
            || self.os.gl_texture.is_none()
            || self.os.vec_mip_level.is_some() != mip_level.is_some();
        let Some(upload) = self.format.vec_upload(updated, reallocate) else { return false };
        let rect = upload.rect;
        let supports_row_length = *gl.version_supports_row_length.get_or_init(|| {
            let version = unsafe { (gl.glGetString)(gl_sys::VERSION) }.cast::<c_char>();
            if version.is_null() {
                return false;
            }
            let version = unsafe { CStr::from_ptr(version) }.to_bytes();
            // EGL can return a newer context than requested, and symbols may be
            // exported even when the current context doesn't support their enums.
            !version.starts_with(b"OpenGL ES 2.")
                && !version.starts_with(b"OpenGL ES-CM ") && !version.starts_with(b"OpenGL ES-CL ")
        });
        let swap_bgra = cfg!(ohos_sim) && alloc.pixel == TexturePixel::BGRAu8;
        let (internal_format, format, data_type) = match alloc.pixel {
            TexturePixel::BGRAu8 if swap_bgra => (gl_sys::RGBA, gl_sys::RGBA, gl_sys::UNSIGNED_BYTE),
            TexturePixel::BGRAu8 => (gl_sys::BGRA, gl_sys::BGRA, gl_sys::UNSIGNED_BYTE),
            TexturePixel::RGBAf32 => (gl_sys::RGBA, gl_sys::RGBA, gl_sys::FLOAT),
            TexturePixel::Ru8 => (
                if supports_row_length { gl_sys::R8 } else { gl_sys::RED },
                gl_sys::RED, gl_sys::UNSIGNED_BYTE,
            ),
            TexturePixel::RGu8 => (gl_sys::RG, gl_sys::RG, gl_sys::UNSIGNED_BYTE),
            TexturePixel::Rf32 => (gl_sys::RED, gl_sys::RED, gl_sys::FLOAT),
            _ => unreachable!(),
        };

        let row_bytes = rect.size.width * upload.bytes_per_pixel;
        let has_row_padding = rect.size.height > 1 && upload.row_stride != row_bytes;
        // GLES2 has no core UNPACK_ROW_LENGTH. The OHOS simulator also needs
        // BGRA converted to RGBA without ever mutating the retained CPU atlas.
        let use_row_length = has_row_padding && supports_row_length && !swap_bgra;
        let mut scratch;
        let bytes = if swap_bgra || (has_row_padding && !use_row_length) {
            scratch = gl.upload_scratch.borrow_mut();
            scratch.clear();
            scratch.reserve(row_bytes * rect.size.height);
            for row in upload.bytes.chunks(upload.row_stride) {
                scratch.extend_from_slice(&row[..row_bytes]);
            }
            if swap_bgra {
                for pixel in scratch.chunks_exact_mut(4) {
                    pixel.swap(0, 2);
                }
            }
            scratch.as_slice()
        } else {
            upload.bytes
        };

        unsafe {
            if self.os.gl_texture.is_none() {
                if let Some(previous) = self.previous_platform_resource.take() {
                    self.os = previous;
                }
                if self.os.gl_texture.is_none() {
                    let mut texture = 0;
                    (gl.glGenTextures)(1, &mut texture);
                    self.os.gl_texture = Some(texture);
                }
            }
            (gl.glBindTexture)(gl_sys::TEXTURE_2D, self.os.gl_texture.unwrap());

            let unaligned = upload.bytes_per_pixel < 4;
            if unaligned {
                (gl.glPixelStorei)(gl_sys::UNPACK_ALIGNMENT, 1);
            }
            if use_row_length {
                let row_length = i32::try_from(upload.row_length).expect("GL texture row too wide");
                (gl.glPixelStorei)(gl_sys::UNPACK_ROW_LENGTH, row_length);
            }

            if reallocate {
                (gl.glTexImage2D)(
                    gl_sys::TEXTURE_2D, 0, internal_format as i32,
                    rect.size.width as i32, rect.size.height as i32,
                    0, format, data_type, bytes.as_ptr().cast(),
                );
            } else {
                (gl.glTexSubImage2D)(
                    gl_sys::TEXTURE_2D, 0, rect.origin.x as i32, rect.origin.y as i32,
                    rect.size.width as i32, rect.size.height as i32,
                    format, data_type, bytes.as_ptr().cast(),
                );
            }

            if use_row_length {
                (gl.glPixelStorei)(gl_sys::UNPACK_ROW_LENGTH, 0);
            }
            if unaligned {
                (gl.glPixelStorei)(gl_sys::UNPACK_ALIGNMENT, 4);
            }

            if reallocate {
                (gl.glTexParameteri)(gl_sys::TEXTURE_2D, gl_sys::TEXTURE_WRAP_S, gl_sys::CLAMP_TO_EDGE as i32);
                (gl.glTexParameteri)(gl_sys::TEXTURE_2D, gl_sys::TEXTURE_WRAP_T, gl_sys::CLAMP_TO_EDGE as i32);
                let min_filter = if mip_level.is_some() { gl_sys::LINEAR_MIPMAP_LINEAR } else { gl_sys::LINEAR };
                (gl.glTexParameteri)(gl_sys::TEXTURE_2D, gl_sys::TEXTURE_MIN_FILTER, min_filter as i32);
                (gl.glTexParameteri)(gl_sys::TEXTURE_2D, gl_sys::TEXTURE_MAG_FILTER, gl_sys::LINEAR as i32);
            }
            if let Some(max_level) = mip_level {
                if supports_row_length && (reallocate || self.os.vec_mip_level != mip_level) {
                    (gl.glTexParameteri)(gl_sys::TEXTURE_2D, gl_sys::TEXTURE_BASE_LEVEL, 0);
                    (gl.glTexParameteri)(gl_sys::TEXTURE_2D, gl_sys::TEXTURE_MAX_LEVEL, max_level.unwrap_or(1000) as i32);
                }
                (gl.glGenerateMipmap)(gl_sys::TEXTURE_2D);
            }
            (gl.glBindTexture)(gl_sys::TEXTURE_2D, 0);
        }
        if let Some(trace) = trace {
            trace.texture_upload(rect.size.width, rect.size.height, upload.bytes_per_pixel);
        }

        self.os.vec_mip_level = mip_level;
        self.alloc = Some(alloc);
        self.take_updated();
        true
    }
    
    pub fn setup_video_texture(&mut self, gl: &LibGl) -> bool {
        while unsafe { (gl.glGetError)() } != 0 {}

        if self.alloc_video() {
            self.free_previous_resources(gl);
            if self.os.gl_texture.is_none() { 
                unsafe {
                    let mut gl_texture = std::mem::MaybeUninit::uninit();
                    (gl.glGenTextures)(1, gl_texture.as_mut_ptr());
                    self.os.gl_texture = Some(gl_texture.assume_init());
                }
            }
        }
        if self.take_initial() {
            unsafe{
                                
                let gpu_renderer = get_gl_string(gl, gl_sys::RENDERER);
                if gpu_renderer.contains("Adreno") {
                    crate::warning!("WARNING: This device is using {gpu_renderer} renderer.
                    OpenGL external textures (GL_OES_EGL_image_external extension) are currently not working on makepad for most Adreno GPUs.
                    This is likely due to a driver bug. External texture support is being disabled, which means you won't be able to use the Video widget on this device.");
                }
                
                (gl.glBindTexture)(gl_sys::TEXTURE_EXTERNAL_OES, self.os.gl_texture.unwrap());
        
                (gl.glTexParameteri)(gl_sys::TEXTURE_EXTERNAL_OES, gl_sys::TEXTURE_WRAP_S, gl_sys::CLAMP_TO_EDGE as i32);
                (gl.glTexParameteri)(gl_sys::TEXTURE_EXTERNAL_OES, gl_sys::TEXTURE_WRAP_T, gl_sys::CLAMP_TO_EDGE as i32);

                (gl.glTexParameteri)(gl_sys::TEXTURE_EXTERNAL_OES, gl_sys::TEXTURE_MIN_FILTER, gl_sys::LINEAR as i32);
                (gl.glTexParameteri)(gl_sys::TEXTURE_EXTERNAL_OES, gl_sys::TEXTURE_MAG_FILTER, gl_sys::LINEAR as i32);
        
                (gl.glBindTexture)(gl_sys::TEXTURE_EXTERNAL_OES, 0);

                assert_eq!((gl.glGetError)(), 0, "UPDATE VIDEO TEXTURE ERROR {}", self.os.gl_texture.unwrap());
            }
            return true;
        }
        false
    }
    
    pub fn update_render_target(&mut self, gl: &LibGl, width: usize, height: usize) {
        if self.alloc_render(width, height){
            self.free_previous_resources(gl);
            let alloc = self.alloc.as_ref().unwrap();
            if self.os.gl_texture.is_none() {
                let mut gl_texture = std::mem::MaybeUninit::uninit();
                unsafe{
                    (gl.glGenTextures)(1, gl_texture.as_mut_ptr());
                    self.os.gl_texture = Some(gl_texture.assume_init());
                }
            }
            unsafe{(gl.glBindTexture)(gl_sys::TEXTURE_2D, self.os.gl_texture.unwrap())};
            match &alloc.pixel {
                TexturePixel::BGRAu8 => unsafe{
                    (gl.glTexParameteri)(gl_sys::TEXTURE_2D, gl_sys::TEXTURE_MIN_FILTER, gl_sys::NEAREST as i32);
                    (gl.glTexParameteri)(gl_sys::TEXTURE_2D, gl_sys::TEXTURE_MAG_FILTER, gl_sys::NEAREST as i32);
                    (gl.glTexImage2D)(
                        gl_sys::TEXTURE_2D,
                        0,
                        gl_sys::RGBA as i32,
                        width as i32,
                        height as i32,
                        0,
                        gl_sys::RGBA,
                        gl_sys::UNSIGNED_BYTE,
                        ptr::null()
                    );
                },
                TexturePixel::RGBAf16 => unsafe{
                    (gl.glTexParameteri)(gl_sys::TEXTURE_2D, gl_sys::TEXTURE_MIN_FILTER, gl_sys::NEAREST as i32);
                    (gl.glTexParameteri)(gl_sys::TEXTURE_2D, gl_sys::TEXTURE_MAG_FILTER, gl_sys::NEAREST as i32);
                    (gl.glTexImage2D)(
                        gl_sys::TEXTURE_2D,
                        0,
                        gl_sys::RGBA as i32,
                        width as i32,
                        height as i32,
                        0,
                        gl_sys::RGBA,
                        gl_sys::HALF_FLOAT,
                        ptr::null()
                    );
                }
                TexturePixel::RGBAf32 => unsafe{
                    (gl.glTexParameteri)(gl_sys::TEXTURE_2D, gl_sys::TEXTURE_MIN_FILTER, gl_sys::NEAREST as i32);
                    (gl.glTexParameteri)(gl_sys::TEXTURE_2D, gl_sys::TEXTURE_MAG_FILTER, gl_sys::NEAREST as i32);
                    (gl.glTexImage2D)(
                        gl_sys::TEXTURE_2D,
                        0,
                        gl_sys::RGBA as i32,
                        width as i32,
                        height as i32,
                        0,
                        gl_sys::RGBA,
                        gl_sys::FLOAT,
                        ptr::null()
                    );
                }
                _ => panic!()
            }
            unsafe{
                (gl.glBindTexture)(gl_sys::TEXTURE_2D, 0);
            }
        }
    }
    
    fn update_depth_stencil(
        &mut self,
        gl: &LibGl,
        width: usize,
        height: usize
    ) {
        if self.alloc_depth(width, height){
            self.free_previous_resources(gl);
            let alloc = self.alloc.as_ref().unwrap();
            match &alloc.pixel {
                TexturePixel::D32 => unsafe{
                    if self.os.gl_renderbuffer.is_none() {
                        let mut gl_renderbuf = std::mem::MaybeUninit::uninit();
                        (gl.glGenRenderbuffers)(1, gl_renderbuf.as_mut_ptr());
                        let gl_renderbuffer = gl_renderbuf.assume_init();
                        self.os.gl_renderbuffer = Some(gl_renderbuffer);
                    }
                        
                    (gl.glBindRenderbuffer)(gl_sys::RENDERBUFFER, self.os.gl_renderbuffer.unwrap());
                    (gl.glRenderbufferStorage)(
                        gl_sys::RENDERBUFFER,
                        gl_sys::DEPTH_COMPONENT32F,
                        width as i32,
                        height as i32
                    );
                    (gl.glBindRenderbuffer)(gl_sys::RENDERBUFFER, 0);
                },
                _ => {
                    println!("update_platform_render_targete unsupported texture format");
                }
            }
        }
    }
    
    pub fn free_previous_resources(&mut self, gl: &LibGl){
        if let Some(mut old_os) = self.previous_platform_resource.take(){
            old_os.release_idle(gl);
        }
    }
}

#[derive(Default, Clone)]
pub struct CxOsPass {
    pub shader_variant: usize,
    #[cfg(use_gles_3)]
    pub pass_uniforms: GlUniformBuffer,
    pub gl_framebuffer: Option<u32>,
}

impl CxOsPass{
    
    pub fn free_resources(&mut self, gl: &LibGl){
        #[cfg(use_gles_3)]
        self.pass_uniforms.buffer.free_resources(gl);
        if let Some(gl_framebuffer) = self.gl_framebuffer.take(){
            unsafe{(gl.glDeleteFramebuffers)(1, &gl_framebuffer)};
        }
    }    
}

#[derive(Default, Clone)]
pub struct OpenglBuffer {
    pub gl_buffer: Option<u32>
}

impl OpenglBuffer {
    
    pub fn alloc_gl_buffer(&mut self, gl: &LibGl) {
        unsafe {
            let mut gl_buffer = 0;
            (gl.glGenBuffers)(1, &mut gl_buffer);
            self.gl_buffer = Some(gl_buffer);
        }
    }
    
    pub fn update_array_buffer(&mut self, gl: &LibGl, data: &[f32]) {
        if self.gl_buffer.is_none() {
            self.alloc_gl_buffer(gl);
        }
        unsafe {
            (gl.glBindBuffer)(gl_sys::ARRAY_BUFFER, self.gl_buffer.unwrap());
            (gl.glBufferData)(
                gl_sys::ARRAY_BUFFER,
                (data.len() * mem::size_of::<f32>()) as gl_sys::GLsizeiptr,
                data.as_ptr() as *const _,
                gl_sys::STATIC_DRAW
            );
            (gl.glBindBuffer)(gl_sys::ARRAY_BUFFER, 0);
        }
    }
    
    pub fn update_uniform_buffer(&mut self, gl: &LibGl, data: &[f32]) {
        if self.gl_buffer.is_none() {
            self.alloc_gl_buffer(gl);
        }
        unsafe {
            (gl.glBindBuffer)(gl_sys::UNIFORM_BUFFER, self.gl_buffer.unwrap());
            (gl.glBufferData)(
                gl_sys::UNIFORM_BUFFER,
                (data.len() * mem::size_of::<f32>()) as gl_sys::GLsizeiptr,
                data.as_ptr() as *const _,
                gl_sys::STATIC_DRAW
            );
            (gl.glBindBuffer)(gl_sys::UNIFORM_BUFFER, 0);
            crate::gl_log_error!(gl);
        }
    }
    
    pub fn update_index_buffer(&mut self, gl: &LibGl, data: &[u32]) {
        if self.gl_buffer.is_none() {
            self.alloc_gl_buffer(gl);
        }
        unsafe {
            (gl.glBindBuffer)(gl_sys::ELEMENT_ARRAY_BUFFER, self.gl_buffer.unwrap());
            (gl.glBufferData)(
                gl_sys::ELEMENT_ARRAY_BUFFER,
                (data.len() * mem::size_of::<u32>()) as gl_sys::GLsizeiptr,
                data.as_ptr() as *const _,
                gl_sys::STATIC_DRAW
            );
            (gl.glBindBuffer)(gl_sys::ELEMENT_ARRAY_BUFFER, 0);
        }
    }
    
    pub fn free_resources(&mut self, gl: &LibGl){
        if let Some(gl_buffer) = self.gl_buffer.take(){
            unsafe{(gl.glDeleteBuffers)(1, &gl_buffer)};
        }
    }

}

#[cfg(test)]
mod gl_draw_state_tests {
    use super::*;

    #[test]
    fn upload_invalidates_all_texture_units_including_empty_bindings() {
        let mut state = GlDrawState::default();
        assert!(state.switch_texture(0, gl_sys::TEXTURE_2D, 7));
        assert!(state.switch_texture(1, gl_sys::TEXTURE_2D, 7));
        assert!(!state.switch_texture(0, gl_sys::TEXTURE_2D, 7));
        assert!(state.switch_texture(1, gl_sys::TEXTURE_2D, 0));
        assert!(state.switch_texture(1, gl_sys::TEXTURE_EXTERNAL_OES, 0));
        state.active_texture = Some(1);
        state.invalidate_textures();
        assert_eq!(state.active_texture, None);
        assert!(state.switch_texture(0, gl_sys::TEXTURE_2D, 7));
        assert!(state.switch_texture(1, gl_sys::TEXTURE_EXTERNAL_OES, 0));
    }

    #[test]
    fn parent_uniforms_restored_after_sublist_and_program_switch() {
        let mut lists = crate::draw_list::CxDrawListPool::default();
        let parent = lists.alloc();
        let child = lists.alloc();
        let mut state = GlDrawState::default();
        assert!(state.switch_program(1));
        assert!(state.switch_list(parent.id()));
        assert!(!state.switch_program(1));
        assert!(!state.switch_list(parent.id()));
        assert!(state.switch_list(child.id()));
        assert!(state.switch_list(parent.id()));
        assert!(state.switch_program(2));
        // A GLES3 list UBO survives a program switch; GLES2 tables do not.
        assert_eq!(state.switch_list(parent.id()), !cfg!(use_gles_3));
    }

    #[cfg(use_gles_3)]
    #[test]
    fn uniform_reuse_requires_live_storage_and_identical_active_bits() {
        let mut buffer = GlUniformBuffer {
            buffer: OpenglBuffer { gl_buffer: Some(1) },
            uploaded: vec![f32::NAN, 0.0, 1.0, 0.0],
        };
        let changed_time = [f32::NAN, 0.0, 2.0, 0.0];
        assert!(buffer.matches(&changed_time, 2));
        assert!(!buffer.matches(&changed_time, 3));
        assert!(!buffer.matches(&[f32::NAN, -0.0, 1.0, 0.0], 2));
        assert!(!buffer.matches(&changed_time[..2], 2));
        buffer.buffer.gl_buffer = None;
        assert!(!buffer.matches(&changed_time, 2));
    }
}
