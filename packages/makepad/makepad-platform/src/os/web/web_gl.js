import {WasmWebBrowser} from "./web.js";

export class WasmWebGL extends WasmWebBrowser {
    constructor(wasm, dispatch, canvas) {
        super (wasm, dispatch, canvas);
        this.reset_webgl_resources();
        if (wasm === undefined) {
            return
        }
        this.xr = undefined;
        this.init_webgl_context();
        this.load_deps();
    }

    reset_webgl_resources() {
        this.repairScissor = false;
        this.draw_shaders = [];
        this.array_buffers = [];
        this.index_buffers = [];
        this.vaos = [];
        this.textures = [];
        this.depth_buffers = [];
        this.render_framebuffer = undefined;
        this.uniform_words = undefined;
        this.bound_textures = [];
        this.pass_id = 0;
        this.begin_webgl_pass();
    }

    begin_webgl_pass() {
        this.pass_id++;
        this.bound_shader = undefined;
        this.bound_vao = undefined;
        this.active_unit = -1;
        this.bound_textures.fill(undefined);
    }

    // webGL API
    
    on_xr_animation_frame(time, frame) {
        function empty_transform() {
            return {
                orientation: {
                    a: 0,
                    b: 0,
                    c: 0,
                    d: 0,
                },
                position: {
                    x: 0,
                    y: 0,
                    z: 0,
                }
            }
        }
        
        function to_transform(pose_transform, tgt) {
            let po = pose_transform.inverse.orientation;
            let pp = pose_transform.position;
            let o = tgt.orientation;
            o.a = po.x
            o.b = po.y
            o.c = po.z
            o.d = po.w
            let p = tgt.position;
            p.x = pp.x
            p.y = pp.y
            p.z = pp.z
        }
        
        function get_matrices(layer, view, tgt){
            tgt.view = view;
            tgt.viewport = layer.getViewport(view);
            tgt.projection_matrix = view.projectionMatrix;
            tgt.transform_matrix = view.transform.inverse.matrix;
            tgt.invtransform_matrix = view.transform.matrix;
            tgt.camera_pos = view.transform.inverse.position;
        }
        
        if (this.xr == undefined) {
            return
        }
        
        let ref_space = this.xr.ref_space;
        let xr = this.xr;
        
        xr.session.requestAnimationFrame(this.xr.on_animation_frame);
        if (this.webgl_lost) return;
        xr.pose = frame.getViewerPose(ref_space);
            
        let left_view = xr.pose.views[0];
        let right_view = xr.pose.views[1];
        
        get_matrices(xr.layer, xr.pose.views[0], xr.left_eye)
        get_matrices(xr.layer, xr.pose.views[1], xr.right_eye)

        if (xr.xr_update === undefined) {
            xr.xr_update = {
                time: 0,
                head_transform: empty_transform(),
                inputs: []
            }
        }
        
        let xr_update = xr.xr_update;
        xr_update.time = time / 1000.0;
        
        to_transform(this.xr.pose.transform, xr_update.head_transform);
        
        let inputs = xr_update.inputs;
        for (let i = 0; i < inputs.length; i ++) {
            inputs[i].active = false;
        }
        
        let input_sources = this.xr.session.inputSources;
        for (let i = 0; i < input_sources.length; i ++) {
            if (inputs[i] === undefined) {
                inputs[i] = {active: false, grip: empty_transform(), ray: empty_transform(), hand: 0, buttons: [], axes: []};
            }
            let input = inputs[i];
            let input_source = input_sources[i];
            
            let grip_pose = frame.getPose(input_source.gripSpace, ref_space);
            let ray_pose = frame.getPose(input_source.targetRaySpace, ref_space);
            
            if (grip_pose == null || ray_pose == null) {
                input.active = false;
                continue;
            }
            
            to_transform(grip_pose.transform, input.grip)
            to_transform(ray_pose.transform, input.ray)
            
            let buttons = input.buttons;
            let input_buttons = input_source.gamepad.buttons;
            for (let i = 0; i < input_buttons.length; i ++) {
                if (buttons[i] === undefined) {
                    buttons[i] = {pressed: 0, value: 0}
                };
                buttons[i].pressed = input_buttons[i].pressed? 1: 0;
                buttons[i].value = input_buttons[i].value
            }
            let axes = input.axes;
            let input_axes = input_source.gamepad.axes;
            for (let i = 0; i < input_axes.length; i ++) {
                axes[i] = input_axes[i];
            }
        }
        
        this.to_wasm.ToWasmXRUpdate(xr_update)
        this.to_wasm.ToWasmAnimationFrame({time: time / 1000.0});
        this.in_animation_frame = true;
        this.do_wasm_pump();
        this.in_animation_frame = false;
    }
    
    FromWasmXrStartPresenting(args) {
        if (this.xr !== undefined) {
            console.log("XR already presenting")
            return
        }
        // alright lets fire up the xr stuff
        navigator.xr.requestSession('immersive-vr', {requiredFeatures: ['local-floor']}).then(session => {
            let layer = new XRWebGLLayer(session, this.gl, {
                antialias: false,
                depth: true,
                stencil: false,
                ignoreDepthValues: false,
                framebufferScaleFactor: 1.5
            });
            session.updateRenderState({baseLayer: layer});
            session.requestReferenceSpace("local-floor").then(ref_space => {
                window.localStorage.setItem("xr_presenting", "true");
                this.xr = {
                    left_eye: {},
                    right_eye: {},
                    layer,
                    ref_space,
                    session,
                    on_animation_frame: (t, f) => this.on_xr_animation_frame(t, f)
                }
                session.requestAnimationFrame(this.xr.on_animation_frame);
                session.addEventListener("end", () => {
                    window.localStorage.setItem("xr_presenting", "false");
                    this.xr = undefined;
                    this.FromWasmRequestAnimationFrame();
                })
            })
        })
    }
    
    FromWasmXrStopPresenting() {
        
    }
    
    
    FromWasmCompileWebGLShader(args) {
        function get_attrib_locations(gl, program, base, slots) {
            let attrib_locs = [];
            let attribs = slots >> 2;
            let stride = slots * 4;
            if ((slots & 3) != 0) attribs ++;
            for (let i = 0; i < attribs; i ++) {
                let size = (slots - i * 4);
                if (size > 4) size = 4;
                attrib_locs.push({
                    loc: gl.getAttribLocation(program, base + i),
                    offset: i * 16,
                    size: size,
                    stride: slots * 4
                });
            }
            return attrib_locs
        }
        
        var gl = this.gl
        var vsh = gl.createShader(gl.VERTEX_SHADER)
        
        gl.shaderSource(vsh, args.vertex)
        gl.compileShader(vsh)
        if (!gl.getShaderParameter(vsh, gl.COMPILE_STATUS)) {
            return console.log(
                gl.getShaderInfoLog(vsh),
                add_line_numbers_to_string(args.vertex)
            )
        }
        
        // compile pixelshader
        var fsh = gl.createShader(gl.FRAGMENT_SHADER)
        gl.shaderSource(fsh, args.pixel)
        gl.compileShader(fsh)
        if (!gl.getShaderParameter(fsh, gl.COMPILE_STATUS)) {
            return console.log(
                gl.getShaderInfoLog(fsh),
                add_line_numbers_to_string(args.pixel)
            )
        }
        var program = gl.createProgram()
        gl.attachShader(program, vsh)
        gl.attachShader(program, fsh)
        gl.linkProgram(program)
        if (!gl.getProgramParameter(program, gl.LINK_STATUS)) {
            return console.log(
                gl.getProgramInfoLog(program),
                add_line_numbers_to_string(args.vertex),
                add_line_numbers_to_string(args.pixel)
            )
        }
       //console.log(args.pixel)
        let texture_locs = [];
        for (let i = 0; i < args.textures.length; i ++) {
            texture_locs.push({
                name: args.textures[i].name,
                ty: args.textures[i].ty,
                loc: gl.getUniformLocation(program, "ds_" + args.textures[i].name),
            });
        }
        
        // The linker can trim even a tightly packed GLSL table to its active prefix.
        const fields = {
            pass_table: "pass_uniforms",
            draw_list_table: "draw_list_uniforms",
            draw_call_table: "draw_call_uniforms",
            user_table: "user_uniforms",
            live_table: "live_uniforms",
            const_table: "const_table"
        };
        const uniforms = [];
        const count = gl.getProgramParameter(program, gl.ACTIVE_UNIFORMS);
        for (let i = 0; i < count; i++) {
            const info = gl.getActiveUniform(program, i);
            const field = fields[info.name.replace(/\[0\]$/, "")];
            if (field) {
                // WASM pointers can change contents between calls. Compare
                // active bits, including signed zero and NaN payloads.
                const words = new Uint32Array(info.size);
                uniforms.push({
                    field, loc: gl.getUniformLocation(program, info.name),
                    words, values: new Float32Array(words.buffer)
                });
            }
        }

        // fetch all attribs and uniforms
        this.draw_shaders[args.shader_id] = {
            vertex: args.vertex,
            pixel: args.pixel,
            geom_attribs: get_attrib_locations(gl, program, "packed_geometry_", args.geometry_slots),
            inst_attribs: get_attrib_locations(gl, program, "packed_instance_", args.instance_slots),
            uniforms,
            texture_locs: texture_locs,
            geometry_slots: args.geometry_slots,
            instance_slots: args.instance_slots,
            program: program,
        };
    }
    
    FromWasmAllocIndexBuffer(args) {
        var gl = this.gl;
        
        let buf = this.index_buffers[args.buffer_id];
        if (buf === undefined) {
            buf = this.index_buffers[args.buffer_id] = {
                gl_buf: gl.createBuffer(),
            };
        }
        let array = new Uint32Array(this.memory.buffer, args.data.ptr, args.data.len);
        buf.length = array.length;
        
        // ELEMENT_ARRAY_BUFFER belongs to the current VAO. Upload on the
        // default VAO so neither binding here edits a retained draw.
        this.bind_vao(null);
        gl.bindBuffer(gl.ELEMENT_ARRAY_BUFFER, buf.gl_buf);
        gl.bufferData(gl.ELEMENT_ARRAY_BUFFER, array, gl.STATIC_DRAW);
        gl.bindBuffer(gl.ELEMENT_ARRAY_BUFFER, null);
    }
    
    FromWasmAllocArrayBuffer(args) {
        var gl = this.gl;
        
        let buf = this.array_buffers[args.buffer_id];
        if (buf === undefined) {
            buf = this.array_buffers[args.buffer_id] = {
                gl_buf: gl.createBuffer(),
            };
        }
        
        let array = new Float32Array(this.memory.buffer, args.data.ptr, args.data.len);
        buf.length = array.length;
        
        gl.bindBuffer(gl.ARRAY_BUFFER, buf.gl_buf);
        gl.bufferData(gl.ARRAY_BUFFER, array, gl.STATIC_DRAW);
        gl.bindBuffer(gl.ARRAY_BUFFER, null);
    }
    
    FromWasmUploadInstanceBuffer({buffer_id, data, start, end, capacity}) {
        const gl = this.gl;
        let buf = this.array_buffers[buffer_id];
        if (!buf) {
            buf = this.array_buffers[buffer_id] = {gl_buf: gl.createBuffer(), capacity: 0};
        }

        gl.bindBuffer(gl.ARRAY_BUFFER, buf.gl_buf);
        if (buf.capacity !== capacity) {
            gl.bufferData(gl.ARRAY_BUFFER, capacity * 4, gl.DYNAMIC_DRAW);
            buf.capacity = capacity;
            start = 0;
            end = data.len;
        }
        if (this.webgl2) {
            gl.bufferSubData(gl.ARRAY_BUFFER, start * 4, this.f32, (data.ptr >>> 2) + start, end - start);
        } else {
            const src = new Float32Array(this.memory.buffer, data.ptr + start * 4, end - start);
            gl.bufferSubData(gl.ARRAY_BUFFER, start * 4, src);
        }
        buf.length = data.len;
        gl.bindBuffer(gl.ARRAY_BUFFER, null);
    }

    bind_vao(vao) {
        if (this.bound_vao === vao) return;
        this.OES_vertex_array_object.bindVertexArrayOES(vao ? vao.gl_vao : null);
        this.bound_vao = vao;
    }

    release_vao(id) {
        const vao = this.vaos[id];
        if (this.bound_vao === vao) this.bind_vao(null);
        this.OES_vertex_array_object.deleteVertexArrayOES(vao.gl_vao);
        this.vaos[id] = undefined;
    }

    FromWasmReleaseDrawCall({vao_id, inst_vb_id}) {
        this.release_vao(vao_id);
        this.gl.deleteBuffer(this.array_buffers[inst_vb_id].gl_buf);
        this.array_buffers[inst_vb_id] = undefined;
    }

    FromWasmAllocVao(args) {
        let gl = this.gl;
        if (this.vaos[args.vao_id]) this.release_vao(args.vao_id);
        let gl_vao = this.OES_vertex_array_object.createVertexArrayOES();
        let vao = this.vaos[args.vao_id] = {
            gl_vao: gl_vao,
            geom_ib_id: args.geom_ib_id,
            geom_vb_id: args.geom_vb_id,
            inst_vb_id: args.inst_vb_id
        };
        
        this.bind_vao(vao);
        gl.bindBuffer(gl.ARRAY_BUFFER, this.array_buffers[args.geom_vb_id].gl_buf);
        
        let shader = this.draw_shaders[args.shader_id];
        
        for (let i = 0; i < shader.geom_attribs.length; i ++) {
            let attr = shader.geom_attribs[i];
            if (attr.loc < 0) {
                continue;
            }
            gl.vertexAttribPointer(attr.loc, attr.size, gl.FLOAT, false, attr.stride, attr.offset);
            gl.enableVertexAttribArray(attr.loc);
            this.ANGLE_instanced_arrays.vertexAttribDivisorANGLE(attr.loc, 0);
        }
        
        gl.bindBuffer(gl.ARRAY_BUFFER, this.array_buffers[args.inst_vb_id].gl_buf);
        
        for (let i = 0; i < shader.inst_attribs.length; i ++) {
            let attr = shader.inst_attribs[i];
            if (attr.loc < 0) {
                continue;
            }
            gl.vertexAttribPointer(attr.loc, attr.size, gl.FLOAT, false, attr.stride, attr.offset);
            gl.enableVertexAttribArray(attr.loc);
            this.ANGLE_instanced_arrays.vertexAttribDivisorANGLE(attr.loc, 1);
        }
        
        gl.bindBuffer(gl.ELEMENT_ARRAY_BUFFER, this.index_buffers[args.geom_ib_id].gl_buf);
    }

    FromWasmDrawCall(args) {
        const gl = this.gl;
        const shader = this.draw_shaders[args.shader_id];
        if (this.bound_shader !== shader) {
            gl.useProgram(shader.program);
            this.bound_shader = shader;
        }
        const vao = this.vaos[args.vao_id];
        this.bind_vao(vao);

        const first = shader.last_pass !== this.pass_id;
        const xr = this.xr;
        const stereo = xr !== undefined && xr.in_xr_pass;
        let pass;
        const memory = this.memory.buffer;
        if (this.uniform_words?.buffer !== memory) this.uniform_words = new Uint32Array(memory);
        const source = this.uniform_words;
        for (let i = 0; i < shader.uniforms.length; i++) {
            const uniform = shader.uniforms[i];
            const src = args[uniform.field];
            const words = uniform.words;
            const len = Math.min(words.length, src.len);
            if (!len) continue;
            const offset = src.ptr >>> 2;
            const resized = uniform.values.length !== len;
            if (resized) uniform.values = new Float32Array(words.buffer, 0, len);

            let j = 0;
            if (stereo && uniform.field === "pass_uniforms") {
                // Per-eye matrices overwrite the program's scratch prefix,
                // never the retained pass data in WASM memory.
                pass = uniform;
                j = 48;
            } else if (!first && !resized) {
                while (j < len && words[j] === source[offset + j]) j++;
                if (j === len) continue;
            }
            for (; j < len; j++) words[j] = source[offset + j];
            if (uniform !== pass) gl.uniform1fv(uniform.loc, uniform.values);
        }

        for (let i = 0; i < shader.texture_locs.length; i++) {
            const loc = shader.texture_locs[i].loc;
            if (loc === null) continue;
            if (first) gl.uniform1i(loc, i);
            const texture = this.textures[args.textures[i]] ?? null;
            if (this.bound_textures[i] === texture) continue;
            if (this.active_unit !== i) {
                gl.activeTexture(gl.TEXTURE0 + i);
                this.active_unit = i;
            }
            gl.bindTexture(gl.TEXTURE_2D, texture);
            this.bound_textures[i] = texture;
        }
        shader.last_pass = this.pass_id;

        const indices = this.index_buffers[vao.geom_ib_id].length;
        const instances = this.array_buffers[vao.inst_vb_id].length / shader.instance_slots;
        for (let i = 0; i < (stereo ? 2 : 1); i++) {
            if (stereo) {
                const eye = i === 0 ? xr.left_eye : xr.right_eye;
                const vp = eye.viewport;
                gl.viewport(vp.x, vp.y, vp.width, vp.height);
                if (pass) {
                    const values = pass.values;
                    for (let j = 0; j < 16 && j < values.length; j++) {
                        values[j] = eye.projection_matrix[j];
                        if (j + 16 < values.length) values[j + 16] = eye.transform_matrix[j];
                        if (j + 32 < values.length) values[j + 32] = eye.invtransform_matrix[j];
                    }
                    gl.uniform1fv(pass.loc, values);
                }
            }
            this.ANGLE_instanced_arrays.drawElementsInstancedANGLE(gl.TRIANGLES, indices, gl.UNSIGNED_INT, 0, instances);
        }
    }
    
    
    bind_texture(texture_id, filter = this.gl.LINEAR) {
        const gl = this.gl;
        const existing = this.textures[texture_id];
        const texture = existing ?? (this.textures[texture_id] = gl.createTexture());
        // Uploads and target allocation also change the current texture unit.
        if (this.active_unit < 0 || this.bound_textures[this.active_unit] !== texture) {
            gl.bindTexture(gl.TEXTURE_2D, texture);
            if (this.active_unit >= 0) this.bound_textures[this.active_unit] = texture;
        }
        if (existing) return texture;
        gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_MAG_FILTER, filter);
        gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_MIN_FILTER, filter);
        gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_WRAP_S, gl.CLAMP_TO_EDGE);
        gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_WRAP_T, gl.CLAMP_TO_EDGE);
        return texture;
    }

    FromWasmUploadTextureImage2D(args) {
        const gl = this.gl;
        if (this.depth_buffers[args.texture_id] || this.textures[args.texture_id]?._component_bits) {
            this.FromWasmReleaseTexture(args);
        }
        this.bind_texture(args.texture_id);
        const {x, y, width, height, bytes_per_pixel, row_stride} = args;
        // sample2d swizzles BGRA in the shader; LUMINANCE replicates into RGB.
        const format = bytes_per_pixel === 1 ? gl.LUMINANCE : gl.RGBA;
        const row_bytes = width * bytes_per_pixel;
        const default_stride = Math.ceil(row_bytes / 4) * 4;
        const padded = height > 1 && row_stride !== row_bytes && row_stride !== default_stride;
        const use_row_length = padded && this.webgl2;
        const unaligned = height > 1 && (padded && !use_row_length ? row_bytes : row_stride) % 4 !== 0;
        let data = new Uint8Array(this.memory.buffer, args.data.ptr, args.data.len);
        if (padded && !use_row_length) {
            // WebGL 1 has no UNPACK_ROW_LENGTH. Pack only the dirty rows, once per upload.
            const size = row_bytes * height;
            if (!this.upload_scratch || this.upload_scratch.length < size) {
                this.upload_scratch = new Uint8Array(size);
            }
            for (let row = 0; row < height; row++) {
                const start = row * row_stride;
                this.upload_scratch.set(data.subarray(start, start + row_bytes), row * row_bytes);
            }
            data = this.upload_scratch.subarray(0, size);
        }
        if (unaligned) gl.pixelStorei(gl.UNPACK_ALIGNMENT, 1);
        if (use_row_length) gl.pixelStorei(gl.UNPACK_ROW_LENGTH, row_stride / bytes_per_pixel);
        if (args.allocate) {
            gl.texImage2D(gl.TEXTURE_2D, 0, format, width, height, 0, format, gl.UNSIGNED_BYTE, data);
        } else {
            gl.texSubImage2D(gl.TEXTURE_2D, 0, x, y, width, height, format, gl.UNSIGNED_BYTE, data);
        }
        if (use_row_length) gl.pixelStorei(gl.UNPACK_ROW_LENGTH, 0);
        if (unaligned) gl.pixelStorei(gl.UNPACK_ALIGNMENT, 4);
    }

    FromWasmReleaseTexture({texture_id}) {
        const texture = this.textures[texture_id];
        const depth = this.depth_buffers[texture_id];
        const fbo = this.render_framebuffer;
        // GL only automatically detaches deleted objects from the *bound*
        // framebuffer. The canvas or an XR framebuffer may be bound instead.
        if (fbo && ((texture && fbo._color === texture) || (depth && fbo._depth === depth))) {
            this.gl.deleteFramebuffer(fbo);
            this.render_framebuffer = undefined;
        }
        if (texture) {
            this.gl.deleteTexture(texture);
            this.textures[texture_id] = undefined;
            for (let i = 0; i < this.bound_textures.length; i++) {
                if (this.bound_textures[i] === texture) this.bound_textures[i] = undefined;
            }
        }
        if (depth) {
            this.gl.deleteRenderbuffer(depth);
            this.depth_buffers[texture_id] = undefined;
        }
    }

    allocate_render_color(target) {
        const gl = this.gl;
        const {texture_id, width, height, component_bits} = target;
        let internal = gl.RGBA, type = gl.UNSIGNED_BYTE;
        if (component_bits !== 8) {
            const half = component_bits === 16;
            if (this.webgl2) {
                if (!gl.getExtension("EXT_color_buffer_float") &&
                    !(half && gl.getExtension("EXT_color_buffer_half_float"))) {
                    throw new Error("Floating-point color targets unavailable");
                }
                internal = half ? gl.RGBA16F : gl.RGBA32F;
                type = half ? gl.HALF_FLOAT : gl.FLOAT;
            } else {
                const ext = gl.getExtension(half ? "OES_texture_half_float" : "OES_texture_float");
                if (!ext || !gl.getExtension(half ? "EXT_color_buffer_half_float" : "WEBGL_color_buffer_float")) {
                    throw new Error("Floating-point color targets unavailable");
                }
                type = half ? ext.HALF_FLOAT_OES : gl.FLOAT;
            }
        }
        const texture = this.bind_texture(texture_id, component_bits === 8 ? gl.LINEAR : gl.NEAREST);
        texture._component_bits = component_bits;
        texture._width = width;
        texture._height = height;
        gl.texImage2D(gl.TEXTURE_2D, 0, internal, width, height, 0, gl.RGBA, type, null);
        return texture;
    }

    setRepairScissor(rect) {
        const gl = this.gl;
        if (rect) {
            gl.scissor(rect.x, rect.y, rect.width, rect.height);
            if (!this.repairScissor) gl.enable(gl.SCISSOR_TEST);
        } else if (this.repairScissor) {
            gl.disable(gl.SCISSOR_TEST);
        }
        this.repairScissor = !!rect;
    }

    FromWasmBeginRenderTexture(args) {
        this.begin_webgl_pass();
        if (this.xr !== undefined) this.xr.in_xr_pass = false;

        const gl = this.gl;
        const color = args.color_target, depth = args.depth_target;
        let texture, buffer, clear = 0;
        if (color) {
            const id = color.texture_id;
            texture = this.textures[id];
            if (this.depth_buffers[id] || (texture && texture._component_bits !== color.component_bits)) {
                this.FromWasmReleaseTexture(color);
                texture = undefined;
            }
            const allocate = !texture || texture._width !== color.width || texture._height !== color.height;
            if (allocate) texture = this.allocate_render_color(color);
            if (allocate || !color.init_only) {
                const c = color.clear_color;
                gl.clearColor(c.r, c.g, c.b, c.a);
                clear |= gl.COLOR_BUFFER_BIT;
            }
        }
        if (depth) {
            const id = depth.texture_id;
            if (this.textures[id]) this.FromWasmReleaseTexture(depth);
            buffer = this.depth_buffers[id] ??= gl.createRenderbuffer();
            const allocate = buffer._width !== depth.width || buffer._height !== depth.height;
            if (allocate) {
                buffer._width = depth.width;
                buffer._height = depth.height;
                gl.bindRenderbuffer(gl.RENDERBUFFER, buffer);
                gl.renderbufferStorage(gl.RENDERBUFFER, this.webgl2 ? gl.DEPTH_COMPONENT32F : gl.DEPTH_COMPONENT16,
                    depth.width, depth.height);
                gl.bindRenderbuffer(gl.RENDERBUFFER, null);
            }
            if (allocate || !depth.init_only) {
                gl.clearDepth(depth.clear_depth);
                clear |= gl.DEPTH_BUFFER_BIT;
            }
        }

        // One private FBO per context: switching passes replaces both bindings,
        // even when a depth buffer is shared by multiple color targets.
        const fbo = this.render_framebuffer ??= gl.createFramebuffer();
        gl.bindFramebuffer(gl.FRAMEBUFFER, fbo);
        if (fbo._color !== texture) {
            gl.framebufferTexture2D(gl.FRAMEBUFFER, gl.COLOR_ATTACHMENT0, gl.TEXTURE_2D, texture ?? null, 0);
            fbo._color = texture;
        }
        if (fbo._depth !== buffer) {
            gl.framebufferRenderbuffer(gl.FRAMEBUFFER, gl.DEPTH_ATTACHMENT, gl.RENDERBUFFER, buffer ?? null);
            fbo._depth = buffer;
        }
        const height = (color ?? depth).height;
        gl.viewport(0, Math.max(height - args.height, 0), args.width, args.height);
        this.setRepairScissor(args.scissor);
        if (clear) gl.clear(clear);
    }

    FromWasmBeginRenderCanvas(args) {
        this.begin_webgl_pass();
        this.setRepairScissor(null);
        let gl = this.gl
        let xr = this.xr;
        
        if(xr !== undefined){
            xr.in_xr_pass = true;
            gl.bindFramebuffer(gl.FRAMEBUFFER, xr.layer.framebuffer);
            gl.viewport(0, 0, xr.layer.framebufferWidth, xr.layer.framebufferHeight);            
        }
        else{
            gl.bindFramebuffer(gl.FRAMEBUFFER, null);
            gl.viewport(0, 0, this.canvas.width, this.canvas.height);
        }
        let c = args.clear_color;
        gl.clearColor(c.r, c.g, c.b, c.a);
        gl.clearDepth(args.clear_depth);
        gl.clear(gl.COLOR_BUFFER_BIT | gl.DEPTH_BUFFER_BIT);
    }
    
    FromWasmSetDefaultDepthAndBlendMode() {
        let gl = this.gl
        gl.disable(gl.DEPTH_TEST);
        gl.depthFunc(gl.GEQUAL);
        gl.blendEquationSeparate(gl.FUNC_ADD, gl.FUNC_ADD);
        gl.blendFuncSeparate(gl.ONE, gl.ONE_MINUS_SRC_ALPHA, gl.ONE, gl.ONE_MINUS_SRC_ALPHA);
        gl.enable(gl.BLEND);
    }
    
    init_webgl_extensions() {
        const gl = this.gl;
        if (this.webgl2) {
            this.OES_vertex_array_object = {
                createVertexArrayOES: gl.createVertexArray.bind(gl),
                bindVertexArrayOES: gl.bindVertexArray.bind(gl),
                deleteVertexArrayOES: gl.deleteVertexArray.bind(gl)
            };
            this.ANGLE_instanced_arrays = {
                vertexAttribDivisorANGLE: gl.vertexAttribDivisor.bind(gl),
                drawElementsInstancedANGLE: gl.drawElementsInstanced.bind(gl)
            };
        } else {
            this.OES_standard_derivatives = gl.getExtension('OES_standard_derivatives');
            this.OES_vertex_array_object = gl.getExtension('OES_vertex_array_object');
            this.OES_element_index_uint = gl.getExtension("OES_element_index_uint");
            this.ANGLE_instanced_arrays = gl.getExtension('ANGLE_instanced_arrays');
        }
    }

    init_webgl_context() {
        let mqString = '(resolution: ' + window.devicePixelRatio + 'dppx)'
        let mq = matchMedia(mqString);
        if (mq && mq.addEventListener) {
            mq.addEventListener("change", this.handlers.on_screen_resize);
        }
        else { // poll for it. yes. its terrible
            window.setInterval(_ => {
                if (!document.hidden && window.devicePixelRatio !== this.window_info.dpi_factor) {
                    this.handlers.on_screen_resize();
                }
            }, 1000);
        }
        
        var canvas = this.canvas
        var options = {
            alpha: canvas.getAttribute("noalpha")? false: true,
            depth: canvas.getAttribute("nodepth")? false: true,
            stencil: canvas.getAttribute("nostencil")? false: true,
            antialias: canvas.getAttribute("noantialias")? false: true,
            premultipliedAlpha: canvas.getAttribute("premultipliedAlpha")? true: false,
            preserveDrawingBuffer: canvas.getAttribute("preserveDrawingBuffer")? true: false,
            preferLowPowerToHighPerformance: true,
            //xrCompatible: true
        }
        
        const webgl2 = canvas.getContext('webgl2', options);
        this.webgl2 = !!webgl2;
        var gl = this.gl = webgl2 || canvas.getContext('webgl', options)
            || canvas.getContext('webgl-experimental', options)
            || canvas.getContext('experimental-webgl', options)
        
        if (!gl) {
            var span = document.createElement('span')
            span.style.color = 'white'
            canvas.parentNode.replaceChild(span, canvas)
            span.innerHTML = "Sorry, makepad needs browser support for WebGL to run<br/>Please update your browser to a more modern one<br/>Update to atleast iOS 10, Safari 10, latest Chrome, Edge or Firefox<br/>Go and update and come back, your browser will be better, faster and more secure!<br/>If you are using chrome on OSX on a 2011/2012 mac please enable your GPU at: Override software rendering list:Enable (the top item) in: <a href='about://flags'>about://flags</a>. Or switch to Firefox or Safari."
            return
        }
        
        this.init_webgl_extensions();
        canvas.addEventListener("webglcontextlost", event => {
            event.preventDefault();
            this.webgl_lost = true;
        });
        canvas.addEventListener("webglcontextrestored", () => {
            this.reset_webgl_resources();
            this.init_webgl_extensions();
            this.webgl_lost = false;
            this.to_wasm.ToWasmWebGlRestored();
            this.to_wasm.ToWasmRedrawAll();
            this.do_wasm_pump();
        });
        
        // check uniform count
        var max_vertex_uniforms = gl.getParameter(gl.MAX_VERTEX_UNIFORM_VECTORS);
        var max_fragment_uniforms = gl.getParameter(gl.MAX_FRAGMENT_UNIFORM_VECTORS);
        
        this.gpu_info = {
            webgl2: this.webgl2,
            min_uniform_vectors: Math.min(max_vertex_uniforms, max_fragment_uniforms),
            vendor: "unknown",
            renderer: "unknown"
        }
        let debug_info = gl.getExtension('WEBGL_debug_renderer_info');
        
        if (debug_info) {
            this.gpu_info.vendor = gl.getParameter(debug_info.UNMASKED_VENDOR_WEBGL);
            this.gpu_info.renderer = gl.getParameter(debug_info.UNMASKED_RENDERER_WEBGL);
        }
        
        
        //gl.EXT_blend_minmax = gl.getExtension('EXT_blend_minmax')
        //gl.OES_texture_half_float_linear = gl.getExtension('OES_texture_half_float_linear')
        //gl.OES_texture_float_linear = gl.getExtension('OES_texture_float_linear')
        //gl.OES_texture_half_float = gl.getExtension('OES_texture_half_float')
        //gl.OES_texture_float = gl.getExtension('OES_texture_float')
        //gl.WEBGL_depth_texture = gl.getExtension("WEBGL_depth_texture") || gl.getExtension("WEBKIT_WEBGL_depth_texture")
    }
    
}

function add_line_numbers_to_string(code) {
    var lines = code.split('\n')
    var out = ''
    for (let i = 0; i < lines.length; i ++) {
        out += (i + 1) + ': ' + lines[i] + '\n'
    }
    return out
}


function mat4_invert(out, a) {
    let a00 = a[0]
    let a01 = a[1]
    let a02 = a[2]
    let a03 = a[3]
    let a10 = a[4]
    let a11 = a[5]
    let a12 = a[6]
    let a13 = a[7]
    let a20 = a[8]
    let a21 = a[9]
    let a22 = a[10]
    let a23 = a[11]
    let a30 = a[12]
    let a31 = a[13]
    let a32 = a[14]
    let a33 = a[15]
    
    let b00 = a00 * a11 - a01 * a10;
    let b01 = a00 * a12 - a02 * a10;
    let b02 = a00 * a13 - a03 * a10;
    let b03 = a01 * a12 - a02 * a11;
    let b04 = a01 * a13 - a03 * a11;
    let b05 = a02 * a13 - a03 * a12;
    let b06 = a20 * a31 - a21 * a30;
    let b07 = a20 * a32 - a22 * a30;
    let b08 = a20 * a33 - a23 * a30;
    let b09 = a21 * a32 - a22 * a31;
    let b10 = a21 * a33 - a23 * a31;
    let b11 = a22 * a33 - a23 * a32;
    
    // Calculate the determinant
    let det = b00 * b11 - b01 * b10 + b02 * b09 + b03 * b08 - b04 * b07 + b05 * b06;
    
    if (!det) {
        return null;
    }
    det = 1.0 / det;
    
    out[0] = (a11 * b11 - a12 * b10 + a13 * b09) * det;
    out[1] = (a02 * b10 - a01 * b11 - a03 * b09) * det;
    out[2] = (a31 * b05 - a32 * b04 + a33 * b03) * det;
    out[3] = (a22 * b04 - a21 * b05 - a23 * b03) * det;
    out[4] = (a12 * b08 - a10 * b11 - a13 * b07) * det;
    out[5] = (a00 * b11 - a02 * b08 + a03 * b07) * det;
    out[6] = (a32 * b02 - a30 * b05 - a33 * b01) * det;
    out[7] = (a20 * b05 - a22 * b02 + a23 * b01) * det;
    out[8] = (a10 * b10 - a11 * b08 + a13 * b06) * det;
    out[9] = (a01 * b08 - a00 * b10 - a03 * b06) * det;
    out[10] = (a30 * b04 - a31 * b02 + a33 * b00) * det;
    out[11] = (a21 * b02 - a20 * b04 - a23 * b00) * det;
    out[12] = (a11 * b07 - a10 * b09 - a12 * b06) * det;
    out[13] = (a00 * b09 - a01 * b07 + a02 * b06) * det;
    out[14] = (a31 * b01 - a30 * b03 - a32 * b00) * det;
    out[15] = (a20 * b03 - a21 * b01 + a22 * b00) * det;
    
    return out;
}

function mat4_multiply(out, a, b) {
    let a00 = a[0]
    let a01 = a[1]
    let a02 = a[2]
    let a03 = a[3]
    let a10 = a[4]
    let a11 = a[5]
    let a12 = a[6]
    let a13 = a[7]
    let a20 = a[8]
    let a21 = a[9]
    let a22 = a[10]
    let a23 = a[11]
    let a30 = a[12]
    let a31 = a[13]
    let a32 = a[14]
    let a33 = a[15]
    
    // Cache only the current line of the second matrix
    let b0 = b[0]
    let b1 = b[1]
    let b2 = b[2]
    let b3 = b[3]
    out[0] = b0 * a00 + b1 * a10 + b2 * a20 + b3 * a30;
    out[1] = b0 * a01 + b1 * a11 + b2 * a21 + b3 * a31;
    out[2] = b0 * a02 + b1 * a12 + b2 * a22 + b3 * a32;
    out[3] = b0 * a03 + b1 * a13 + b2 * a23 + b3 * a33;
    
    b0 = b[4];
    b1 = b[5];
    b2 = b[6];
    b3 = b[7];
    out[4] = b0 * a00 + b1 * a10 + b2 * a20 + b3 * a30;
    out[5] = b0 * a01 + b1 * a11 + b2 * a21 + b3 * a31;
    out[6] = b0 * a02 + b1 * a12 + b2 * a22 + b3 * a32;
    out[7] = b0 * a03 + b1 * a13 + b2 * a23 + b3 * a33;
    
    b0 = b[8];
    b1 = b[9];
    b2 = b[10];
    b3 = b[11];
    out[8] = b0 * a00 + b1 * a10 + b2 * a20 + b3 * a30;
    out[9] = b0 * a01 + b1 * a11 + b2 * a21 + b3 * a31;
    out[10] = b0 * a02 + b1 * a12 + b2 * a22 + b3 * a32;
    out[11] = b0 * a03 + b1 * a13 + b2 * a23 + b3 * a33;
    
    b0 = b[12];
    b1 = b[13];
    b2 = b[14];
    b3 = b[15];
    out[12] = b0 * a00 + b1 * a10 + b2 * a20 + b3 * a30;
    out[13] = b0 * a01 + b1 * a11 + b2 * a21 + b3 * a31;
    out[14] = b0 * a02 + b1 * a12 + b2 * a22 + b3 * a32;
    out[15] = b0 * a03 + b1 * a13 + b2 * a23 + b3 * a33;
    return out;
}

function mat4_translation(out, v) {
    out[0] = 1;
    out[1] = 0;
    out[2] = 0;
    out[3] = 0;
    out[4] = 0;
    out[5] = 1;
    out[6] = 0;
    out[7] = 0;
    out[8] = 0;
    out[9] = 0;
    out[10] = 1;
    out[11] = 0;
    out[12] = v[0];
    out[13] = v[1];
    out[14] = v[2];
    out[15] = 1;
    return out;
}
