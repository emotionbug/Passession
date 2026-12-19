use {
    crate::{
        makepad_shader_compiler::{
            generate_glsl,
        },
        makepad_wasm_bridge::*,
        makepad_math::*,
        os::{
            web::{
                from_wasm::*,
                CxOs,
            }
        },
        draw_vars::DRAW_CALL_TEXTURE_SLOTS,
        cx::Cx,
        draw_list::DrawListId,
        damage::DamageCursor,
        texture::{CxTexture, TextureFormat, TexturePixel},
        pass::{PassId, PassClearColor, PassClearDepth},
    },
};

impl Cx {

    pub fn render_view(
        &mut self,
        pass_id: PassId,
        draw_list_id: DrawListId,
        zbias: &mut f32,
        zbias_step: f32
    ) {
        self.render_web_region(pass_id, draw_list_id, zbias, zbias_step, &mut None);
    }

    fn render_web_region(
        &mut self,
        pass_id: PassId,
        draw_list_id: DrawListId,
        zbias: &mut f32,
        zbias_step: f32,
        damage: &mut Option<DamageCursor<'_>>,
    ) {
        if damage.as_mut().is_some_and(|d| d.skip_list(draw_list_id, zbias)) { return; }
        // tad ugly otherwise the borrow checker locks 'self' and we can't recur
        let Some(list) = self.draw_lists.checked_index(draw_list_id) else { return };
        let draw_items_len = list.draw_items.len();

        for draw_item_id in 0..draw_items_len {
            if let Some(sub_list_id) = self.draw_lists[draw_list_id].draw_items[draw_item_id].sub_list() {
                self.render_web_region(pass_id, sub_list_id, zbias, zbias_step, damage);
            }
            else {
                let draw_list = self.draw_lists.render_list_mut(draw_list_id);
                let draw_item = draw_list.draw_items.render_item_mut(draw_item_id);
                let draw_call = if let Some(draw_call) = draw_item.kind.draw_call_mut(){
                    draw_call
                }else{
                    continue;
                };
                
                let cull = damage.as_mut().is_some_and(DamageCursor::cull_next);
                let sh = &self.draw_shaders[draw_call.draw_shader.draw_shader_id];
                if sh.os_shader_id.is_none() { // shader didnt compile somehow
                    continue;
                }
                
                if sh.mapping.uses_time {
                    self.demo_time_repaint = true;
                }
                
                draw_call.draw_call_uniforms.set_zbias(*zbias);
                *zbias += zbias_step;
                if cull { continue; }
                let Some(geometry_id) = draw_call.geometry_id else { continue };
                let instance_data = draw_item.instances.as_mut().unwrap();
                if instance_data.is_empty() { continue; }
                let os = &mut draw_item.os;
                let initialized = os.inst_vb_id.is_some();
                if !initialized {
                    let (vao_id, buffer_id) = self.os.free_draw_ids.pop().unwrap_or_else(|| {
                        let ids = (self.os.vaos, self.os.vertex_buffers);
                        self.os.vaos += 1;
                        self.os.vertex_buffers += 1;
                        ids
                    });
                    os.inst_vb_id = Some(buffer_id);
                    os.vao = Some(CxOsDrawCallVao { vao_id, ..Default::default() });
                }
                draw_call.upload_instances(instance_data, initialized, |data, changes| {
                    let (ranges, capacity) = changes.for_buffer(data.len(), os.instance_capacity);
                    let mut total_bytes = 0;
                    for range in ranges {
                        // Preserve the logical stream length independently of
                        // the uploaded span, including after a truncation.
                        total_bytes += range.len() * std::mem::size_of::<f32>();
                        self.os.from_wasm(FromWasmUploadInstanceBuffer {
                            buffer_id: os.inst_vb_id.unwrap(),
                            data: WasmPtrF32::new(data),
                            start: range.start,
                            end: range.end,
                            capacity,
                        });
                    }
                    os.instance_capacity = capacity;
                    if let Some(trace) = &self.frame_trace {
                        trace.instance_upload(total_bytes);
                    }
                });
                
                let mut textures = [None;DRAW_CALL_TEXTURE_SLOTS];
                for i in 0..sh.mapping.textures.len() {
                    let Some(texture) = &draw_call.texture_slots[i] else { continue };
                    let texture_id = texture.texture_id();
                    let cxtexture = &mut self.textures[texture_id];
                    if cxtexture.format.is_vec() {
                        cxtexture.update_vec_texture(&mut self.os, texture_id.0, self.frame_trace.as_deref());
                        // An empty atlas page may reuse a slot with another owner's pixels.
                        if cxtexture.alloc.is_none() { continue }
                    }
                    textures[i] = Some(texture_id.0);
                }

                let geometry = &mut self.geometries[geometry_id];
                
                if geometry.dirty || geometry.os.vb_id.is_none() || geometry.os.ib_id.is_none() {
                    if geometry.os.vb_id.is_none() {
                        geometry.os.vb_id = Some(self.os.vertex_buffers);
                        self.os.vertex_buffers += 1;
                    }
                    if geometry.os.ib_id.is_none() {
                        geometry.os.ib_id = Some(self.os.index_buffers);
                        self.os.index_buffers += 1;
                    }
                    self.os.from_wasm(FromWasmAllocArrayBuffer {
                        buffer_id: geometry.os.vb_id.unwrap(),
                        data: WasmPtrF32::new(&geometry.vertices)
                    });
                    
                    self.os.from_wasm(FromWasmAllocIndexBuffer {
                        buffer_id: geometry.os.ib_id.unwrap(),
                        data: WasmPtrU32::new(&geometry.indices)
                    });
                    
                    geometry.dirty = false;
                }
                
                let vao = draw_item.os.vao.as_mut().unwrap();
                
                if vao.inst_vb_id != draw_item.os.inst_vb_id
                    || vao.geom_vb_id != geometry.os.vb_id
                    || vao.geom_ib_id != geometry.os.ib_id
                    || vao.shader_id != sh.os_shader_id {

                    vao.shader_id = sh.os_shader_id;
                    vao.inst_vb_id = draw_item.os.inst_vb_id;
                    vao.geom_vb_id = geometry.os.vb_id;
                    vao.geom_ib_id = geometry.os.ib_id;
                    
                    self.os.from_wasm(FromWasmAllocVao {
                        vao_id: vao.vao_id,
                        shader_id: vao.shader_id.unwrap(),
                        geom_ib_id: vao.geom_ib_id.unwrap(),
                        geom_vb_id: vao.geom_vb_id.unwrap(),
                        inst_vb_id: draw_item.os.inst_vb_id.unwrap()
                    });
                }
                
                let pass_uniforms = self.passes[pass_id].pass_uniforms.as_slice();
                let draw_list_uniforms = draw_list.draw_list_uniforms.as_slice();
                let draw_call_uniforms = draw_call.draw_call_uniforms.as_slice();
                if let Some(trace) = &self.frame_trace {
                    let instances = draw_item.instances.as_ref().unwrap().len() / sh.mapping.instances.total_slots;
                    trace.draw_call(instances);
                }
                self.os.from_wasm(FromWasmDrawCall {
                    shader_id: sh.os_shader_id.unwrap(),
                    vao_id: vao.vao_id,
                    pass_uniforms: WasmPtrF32::new(&pass_uniforms[..sh.mapping.pass_uniforms.total_slots]),
                    draw_list_uniforms: WasmPtrF32::new(&draw_list_uniforms[..sh.mapping.draw_list_uniforms.total_slots]),
                    draw_call_uniforms: WasmPtrF32::new(&draw_call_uniforms[..sh.mapping.draw_call_uniforms.total_slots]),
                    user_uniforms: WasmPtrF32::new(&draw_call.user_uniforms[..sh.mapping.user_uniforms.total_slots]),
                    live_uniforms: WasmPtrF32::new(&sh.mapping.live_uniforms_buf),
                    const_table: WasmPtrF32::new(&sh.mapping.const_table.table),
                    textures
                });
            }
        }
        /*
        if let Some(_) = &self.views[view_id].debug {
            let mut s = String::new();
            self.debug_draw_tree_recur(false, &mut s, view_id, 0);
            console_log(&s);
        }*/
    }
    
    pub(crate) fn flush_retired_web_draw_calls(&mut self) {
        for call in self.draw_lists.retired.drain(..) {
            if let Some(vao) = call.vao {
                let inst_vb_id = call.inst_vb_id.unwrap();
                self.os.from_wasm(FromWasmReleaseDrawCall { vao_id: vao.vao_id, inst_vb_id });
                self.os.free_draw_ids.push((vao.vao_id, inst_vb_id));
            }
        }
    }

    pub fn setup_render_pass(&mut self, pass_id: PassId)->DVec2{
        // Direct pass renders must release the old slot before JS sees a new
        // allocation with the same numeric ID, even outside a Draw event.
        self.flush_retired_web_textures();
        self.flush_retired_web_draw_calls();
        self.passes.clear_dirty(pass_id);
        let dpi_factor = self.passes[pass_id].dpi_factor.unwrap();
        let pass_rect = self.get_pass_rect(pass_id, dpi_factor).unwrap();
        self.passes[pass_id].set_dpi_factor(dpi_factor);
        self.passes[pass_id].set_ortho_matrix(pass_rect.pos, pass_rect.size);
        pass_rect.size 
    }
    
    pub fn draw_pass_to_canvas(
        &mut self,
        pass_id: PassId,
    ) {
        let draw_list_id = self.passes[pass_id].main_draw_list_id.unwrap();
        
        // get the color and depth
        let clear_color = if self.passes[pass_id].color_textures.len() == 0 {
            self.passes[pass_id].clear_color
        }
        else {
            match self.passes[pass_id].color_textures[0].clear_color {
                PassClearColor::InitWith(color) => color,
                PassClearColor::ClearWith(color) => color
            }
        };
        let clear_depth = match self.passes[pass_id].clear_depth {
            PassClearDepth::InitWith(depth) => depth,
            PassClearDepth::ClearWith(depth) => depth
        };
        
        self.os.from_wasm(FromWasmBeginRenderCanvas {
            clear_color: clear_color.into(),
            clear_depth,
        });
        
        self.setup_render_pass(pass_id);
        
        self.os.from_wasm(FromWasmSetDefaultDepthAndBlendMode {});
        
        let mut zbias = 0.0;
        let zbias_step = self.passes[pass_id].zbias_step;

        self.render_view(
            pass_id,
            draw_list_id,
            &mut zbias,
            zbias_step
        );
    }
    
    pub fn draw_pass_to_texture(&mut self, pass_id: PassId) {
        let draw_list_id = self.passes[pass_id].main_draw_list_id.unwrap();
        
        let pass_size = self.setup_render_pass(pass_id);
        let pass = &self.passes[pass_id];
        let size = pass_size * pass.dpi_factor.unwrap();
        let (width, height) = (size.x as usize, size.y as usize);
        if width == 0 || height == 0 || (pass.color_textures.is_empty() && pass.depth_texture.is_none()) {
            return;
        }
        assert!(pass.color_textures.len() <= 1, "WebGL supports one color attachment");
        let Some(plan) = self.begin_texture_repair(pass_id, [width as i32, height as i32], true) else { return };
        let pass = &self.passes[pass_id];
        let color_target = pass.color_textures.first().map(|color| {
            let id = color.texture.texture_id();
            let texture = &mut self.textures[id];
            texture.alloc_render(width, height);
            texture.mark_content_changed();
            let initial = texture.take_initial();
            let alloc = texture.alloc.as_ref().unwrap();
            let (init_only, clear_color) = match color.clear_color {
                PassClearColor::InitWith(color) => (!initial, color),
                PassClearColor::ClearWith(color) => (false, color),
            };
            WColorTarget {
                texture_id: id.0,
                width: alloc.width,
                height: alloc.height,
                component_bits: match alloc.pixel {
                    TexturePixel::BGRAu8 => 8,
                    TexturePixel::RGBAf16 => 16,
                    TexturePixel::RGBAf32 => 32,
                    _ => unreachable!(),
                },
                init_only,
                clear_color: clear_color.into(),
            }
        });
        let depth_target = pass.depth_texture.as_ref().map(|depth| {
            let id = depth.texture_id();
            let texture = &mut self.textures[id];
            texture.alloc_depth(width, height);
            let initial = texture.take_initial();
            let alloc = texture.alloc.as_ref().unwrap();
            let (init_only, clear_depth) = match pass.clear_depth {
                PassClearDepth::InitWith(value) => (!initial, value),
                PassClearDepth::ClearWith(value) => (false, value),
            };
            WDepthTarget {
                texture_id: id.0,
                width: alloc.width,
                height: alloc.height,
                init_only,
                clear_depth,
            }
        });

        let repair = plan.partial();
        let scissor = repair.map(|(_, r)| WScissor {
            x: r.x0 as usize, y: r.y0 as usize,
            width: (r.x1 - r.x0) as usize, height: (r.y1 - r.y0) as usize,
        });
        self.os.from_wasm(FromWasmBeginRenderTexture { width, height, color_target, depth_target, scissor });
        
        // set the default depth and blendmode
        self.os.from_wasm(FromWasmSetDefaultDepthAndBlendMode {});
        let mut zbias = 0.0;
        let zbias_step = self.passes[pass_id].zbias_step;
        
        self.render_web_region(pass_id, draw_list_id, &mut zbias, zbias_step, &mut repair.map(DamageCursor::new));
        plan.finish(self, pass_id);
    }
    
    pub(crate) fn webgl_context_restored(&mut self) {
        self.os.vertex_buffers = 0;
        self.os.index_buffers = 0;
        self.os.vaos = 0;
        self.os.free_draw_ids.clear();
        self.draw_lists.invalidate_gl_resources();
        for geometry in &mut self.geometries.0.pool {
            geometry.os = Default::default();
        }
        self.flush_retired_web_textures();
        for texture in &mut self.textures.0.pool {
            texture.alloc = None;
            if texture.format.is_vec() {
                texture.set_updated(crate::texture::TextureUpdated::Full);
            }
        }
        self.passes.invalidate_resources(|pass| pass.texture_history = None);

        // The CPU still has the generated sources. Recreate each linked
        // program once, preserving IDs shared by multiple shader mappings.
        let shaders = &mut self.draw_shaders;
        for program in &mut shaders.os_shaders {
            program.linked = false;
        }
        for shader in &shaders.shaders {
            if let Some(id) = shader.os_shader_id {
                shaders.os_shaders[id].ensure_linked(&mut self.os, id, &shader.mapping);
            }
        }
    }

    pub fn webgl_compile_shaders(&mut self) {
        for draw_shader_ptr in &self.draw_shaders.compile_set {
            if let Some(item) = self.draw_shaders.ptr_to_item.get(&draw_shader_ptr) {
                let cx_shader = &mut self.draw_shaders.shaders[item.draw_shader_id];
                let draw_shader_def = self.shader_registry.draw_shader_defs.get(&draw_shader_ptr);
                
                let glsl_options = generate_glsl::GlslOptions{
                    use_ovr_multiview: false,
                    use_uniform_buffers: false,
                    use_inout: self.os.webgl2,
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
                   crate::log!("{}\n{}", vertex,pixel);
                }
                // A source cached before live reload might not have had an
                // active mapping when the context was restored.
                let programs = &mut self.draw_shaders.os_shaders;
                let id = programs.iter().position(|ds| ds.in_vertex == vertex && ds.in_pixel == pixel)
                    .unwrap_or_else(|| {
                        programs.push(CxOsDrawShader::new(vertex, pixel, self.os.webgl2));
                        programs.len() - 1
                    });
                cx_shader.os_shader_id = Some(id);
                programs[id].ensure_linked(&mut self.os, id, &cx_shader.mapping);
            }
        }
        self.draw_shaders.compile_set.clear();
    }
}

impl CxTexture {
    fn update_vec_texture(&mut self, os: &mut CxOs, texture_id: usize, trace: Option<&crate::frame_trace::FrameTrace>) {
        if self.format.updated().is_empty() {
            return;
        }
        match &self.format {
            TextureFormat::VecBGRAu8_32 {..} | TextureFormat::VecRu8 {..} => (),
            x => panic!("Texture format not implemented for webGL {:?}", x)
        }
        let alloc = self.format.as_vec_alloc().unwrap();
        let allocate = self.alloc.as_ref() != Some(&alloc);
        let Some(uploads) = self.format.vec_uploads(allocate) else { return };
        for (rect, bytes) in uploads.regions() {
            os.from_wasm(FromWasmUploadTextureImage2D {
                texture_id,
                allocate,
                x: rect.origin.x,
                y: rect.origin.y,
                width: rect.size.width,
                height: rect.size.height,
                bytes_per_pixel: uploads.bytes_per_pixel,
                row_stride: uploads.row_stride,
                data: WasmPtrU8::new(bytes)
            });
            if let Some(trace) = trace {
                trace.texture_upload(rect.size.width, rect.size.height, uploads.bytes_per_pixel);
            }
        }
        self.alloc = Some(alloc);
        self.clear_updated();
    }
}

impl CxOsDrawShader{
    fn ensure_linked(&mut self, os: &mut CxOs, shader_id: usize, mapping: &crate::draw_shader::CxDrawShaderMapping) {
        if self.linked { return; }
        os.from_wasm(FromWasmCompileWebGLShader {
            shader_id,
            vertex: self.vertex.clone(),
            pixel: self.pixel.clone(),
            geometry_slots: mapping.geometries.total_slots,
            instance_slots: mapping.instances.total_slots,
            textures: mapping.textures.iter().map(|v| v.to_from_wasm_texture_input()).collect(),
        });
        self.linked = true;
    }

    fn new(in_vertex: String, in_pixel: String, webgl2: bool) -> Self {
        // GLSL ES 3 has derivatives and transpose built in; only WebGL 1
        // needs the extension and matrix helpers.
        const PRECISION: &str = "precision highp float;\nprecision highp int;\n";
        const ES3: &str = "
            vec4 sample2d(sampler2D sampler, vec2 pos){return texture(sampler, pos).zyxw;}
            vec4 sample2d_rt(sampler2D sampler, vec2 pos){return texture(sampler, vec2(pos.x, 1.0 - pos.y));}
        ";
        const ES1: &str = "
            vec4 sample2d(sampler2D sampler, vec2 pos){return texture2D(sampler, pos).zyxw;}
            vec4 sample2d_rt(sampler2D sampler, vec2 pos){return texture2D(sampler, vec2(pos.x, 1.0 - pos.y));}
            mat4 transpose(mat4 m){return mat4(
                m[0][0],m[1][0],m[2][0],m[3][0],
                m[0][1],m[1][1],m[2][1],m[3][1],
                m[0][2],m[1][2],m[2][2],m[3][2],
                m[0][3],m[1][3],m[2][3],m[3][3]);}
            mat3 transpose(mat3 m){return mat3(m[0][0],m[1][0],m[2][0],m[0][1],m[1][1],m[2][1],m[0][2],m[1][2],m[2][2]);}
            mat2 transpose(mat2 m){return mat2(m[0][0],m[1][0],m[0][1],m[1][1]);}
        ";
        let (version, extension, helpers, output) = if webgl2 {
            ("#version 300 es\n", "", ES3, "out vec4 fragColor;\n")
        } else {
            ("#version 100\n", "#extension GL_OES_standard_derivatives : enable\n", ES1, "")
        };
        let vertex = format!("{version}{PRECISION}{helpers}{in_vertex}");
        let pixel = format!("{version}{extension}{PRECISION}{helpers}{output}
            vec4 depth_clip(vec4 w, vec4 c, float clip){{return c;}}
            {in_pixel}");
        
        
        Self{
            in_vertex,
            in_pixel,
            vertex,
            pixel,
            linked: false,
        }
    }
    
}

#[derive(Default, Clone, Debug)]
pub struct CxOsPass {
}

#[derive(Clone, Default)]
pub struct CxOsDrawList {
}

#[derive(Default, Clone)]
pub struct CxOsDrawCallVao {
    pub vao_id: usize,
    pub shader_id: Option<usize>,
    pub inst_vb_id: Option<usize>,
    pub geom_vb_id: Option<usize>,
    pub geom_ib_id: Option<usize>,
}

#[derive(Default, Clone)]
pub struct CxOsDrawCall {
    pub vao: Option<CxOsDrawCallVao>,
    pub inst_vb_id: Option<usize>,
    instance_capacity: usize,
}

#[derive(Clone)]
pub struct CxOsDrawShader {
    pub in_vertex: String,
    pub in_pixel: String,
    pub vertex: String,
    pub pixel: String,
    linked: bool,
}

#[derive(Clone, Default)]
pub struct CxOsTexture {
}

#[derive(Clone, Default)]
pub struct CxOsGeometry {
    pub vb_id: Option<usize>,
    pub ib_id: Option<usize>
}

impl CxOsDrawCall {
    pub(crate) fn instance_bytes(&self) -> usize {
        self.instance_capacity * std::mem::size_of::<f32>()
    }
}

use std::process::{Child};
pub fn spawn_process_command(_cmd: &str, _args: &[&str], _current_dir: &str) -> Result<Child, std::io::Error> {
    Err(std::io::Error::new(std::io::ErrorKind::NotFound, ""))
}
