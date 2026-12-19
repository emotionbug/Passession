// node --experimental-vm-modules --test web_gl.test.mjs
import assert from "node:assert/strict";
import {readFile} from "node:fs/promises";
import test from "node:test";
import {SourceTextModule} from "node:vm";

// The browser base class imports a WASM bridge staged only by the web build.
const module = new SourceTextModule(await readFile(new URL("./web_gl.js", import.meta.url), "utf8"));
await module.link(() => new SourceTextModule("export class WasmWebBrowser {}"));
await module.evaluate();

for (const webgl2 of [false, true]) {
    const version = webgl2 ? 2 : 1;
    test(`WebGL ${version}: instance subdata preserves the prefix and restores lost storage`, () => {
        const app = new module.namespace.WasmWebGL();
        const source = Float32Array.from({length: 20}, (_, i) => i);
        const writes = [];
        let bound;
        Object.assign(app, {webgl2, f32: source, memory: {buffer: source.buffer}});
        app.gl = {
            createBuffer() { return {}; },
            bindBuffer(_, buffer) { bound = buffer; },
            bufferData(_, size) { bound.values = new Float32Array(size / 4).fill(NaN); },
            bufferSubData(_, offset, data, start = 0, count = data.length) {
                assert.equal(data.buffer, source.buffer);
                bound.values.set(data.subarray(start, start + count), offset / 4);
                writes.push([offset, count]);
            }
        };
        const upload = (len, start, end, capacity) => {
            app.FromWasmUploadInstanceBuffer({buffer_id: 2, data: {ptr: 12, len}, start, end, capacity});
            const buffer = app.array_buffers[2];
            assert.equal(buffer.length, len);
            assert.deepEqual(buffer.gl_buf.values.subarray(0, len), source.subarray(3, 3 + len));
            return buffer.gl_buf;
        };
        const first = upload(6, 0, 6, 8);
        source[5] = -1;
        assert.equal(upload(6, 2, 3, 8), first);
        assert.equal(upload(8, 6, 8, 8), first);
        upload(12, 8, 12, 16);
        app.reset_webgl_resources();
        assert.notEqual(upload(12, 4, 6, 16), first);
        const restored = upload(4, 0, 4, 16);
        upload(3, 2, 3, 16);
        assert.equal(upload(2, 0, 2, 2), restored);
        assert.equal(restored.values.length, 2);
        assert.deepEqual(writes, [[0, 6], [8, 1], [24, 2], [0, 12], [0, 12], [0, 4], [8, 1], [0, 2]]);
    });

    test(`WebGL ${version}: strided atlas updates preserve neighboring texels and release reused slots`, () => {
        const app = new module.namespace.WasmWebGL();
        const source = Uint8Array.from({length: 128}, (_, i) => i);
        let bound, alignment = 4, rowLength = 0;
        const uploads = [], deleted = [];
        Object.assign(app, {webgl2, textures: [], memory: {buffer: source.buffer}});
        app.gl = {
            LUMINANCE: 1, RGBA: 4, UNPACK_ALIGNMENT: 10, UNPACK_ROW_LENGTH: 11,
            createTexture() { return {}; },
            bindTexture(_, texture) { bound = texture; },
            texParameteri() {},
            pixelStorei(name, value) {
                if (name === this.UNPACK_ALIGNMENT) alignment = value;
                else {
                    assert.ok(webgl2 && name === this.UNPACK_ROW_LENGTH);
                    rowLength = value;
                }
            },
            texImage2D(_, level, internal, w, h, border, format, type, data) {
                assert.equal(internal, format);
                bound.pitch = w * format;
                bound.pixels = new Uint8Array(bound.pitch * h);
                if (data) this.write(0, 0, w, h, format, data);
            },
            texSubImage2D(_, level, x, y, w, h, format, type, data) {
                this.write(x, y, w, h, format, data);
            },
            write(x, y, w, h, bpp, data) {
                uploads.push([x, y, w, h, bpp]);
                const stride = Math.ceil((rowLength || w) * bpp / alignment) * alignment;
                if (webgl2) assert.equal(data.buffer, source.buffer);
                for (let i = 0; i < h; i++) {
                    bound.pixels.set(data.subarray(i * stride, i * stride + w * bpp), (y + i) * bound.pitch + x * bpp);
                }
            },
            createFramebuffer() { return {}; },
            bindFramebuffer() {}, framebufferTexture2D() {}, viewport() {}, clearColor() {}, clear() {},
            deleteFramebuffer(fbo) { deleted.push(fbo); },
            deleteTexture(texture) { deleted.push(texture); }
        };
        const slot = {texture_id: 7};
        const upload = (allocate, x, y, width, height, bytes_per_pixel, row_stride, ptr) => {
            const len = (height - 1) * row_stride + width * bytes_per_pixel;
            app.FromWasmUploadTextureImage2D({...slot, allocate, x, y, width, height, bytes_per_pixel, row_stride, data: {ptr, len}});
            assert.deepEqual([alignment, rowLength], [4, 0]);
        };
        upload(true, 0, 0, 3, 3, 1, 5, 8);
        upload(false, 1, 1, 2, 2, 1, 5, 34);
        assert.deepEqual([...bound.pixels], [8, 9, 10, 13, 34, 35, 18, 39, 40]);
        upload(true, 0, 0, 3, 2, 4, 12, 40);
        upload(false, 1, 0, 1, 2, 4, 12, 84);
        assert.deepEqual([...bound.pixels], [40,41,42,43, 84,85,86,87, 48,49,50,51, 52,53,54,55, 96,97,98,99, 60,61,62,63]);
        assert.deepEqual(uploads, [[0,0,3,3,1], [1,1,2,2,1], [0,0,3,2,4], [1,0,1,2,4]]);
        const uploaded = bound;
        const color_target = {...slot, width: 3, height: 2, component_bits: 8, clear_color: {}};
        app.FromWasmBeginRenderTexture({width: 3, height: 2, color_target});
        const texture = bound, framebuffer = app.render_framebuffer;
        assert.notEqual(texture, uploaded);
        app.FromWasmReleaseTexture(slot);
        app.FromWasmReleaseTexture(slot);
        assert.deepEqual(deleted, [uploaded, framebuffer, texture]);
        upload(true, 0, 0, 3, 2, 1, 3, 2);
        assert.notEqual(bound, texture);
        assert.deepEqual([...bound.pixels], [2, 3, 4, 5, 6, 7]);
        app.FromWasmBeginRenderTexture({width: 3, height: 2, color_target});
        const second = bound, secondFbo = app.render_framebuffer;
        upload(true, 0, 0, 3, 2, 1, 3, 9);
        assert.deepEqual(deleted.slice(-2), [secondFbo, second]);
        assert.deepEqual([...bound.pixels], [9, 10, 11, 12, 13, 14]);
    });

    test(`WebGL ${version}: offscreen repair bounds both clear and replay and never clips the next pass`, () => {
        const app = new module.namespace.WasmWebGL();
        app.webgl2 = webgl2;
        let scissor, enabled;
        const clears = [];
        app.textures[0] = {_component_bits: 8, _width: 64, _height: 64};
        app.canvas = {width: 64, height: 64};
        app.gl = {
            COLOR_BUFFER_BIT: 1, DEPTH_BUFFER_BIT: 2, SCISSOR_TEST: 3,
            createFramebuffer() { return {}; }, bindFramebuffer() {}, framebufferTexture2D() {},
            viewport() {}, clearColor() {}, clearDepth() {},
            scissor(...bounds) { scissor = bounds; },
            enable(flag) { assert.equal(flag, this.SCISSOR_TEST); enabled = true; },
            disable(flag) { assert.equal(flag, this.SCISSOR_TEST); enabled = false; },
            clear() { clears.push(enabled ? scissor : null); },
        };
        const target = {width: 64, height: 64, color_target: {
            texture_id: 0, width: 64, height: 64, component_bits: 8, clear_color: {},
        }};
        const patch = {x: 2, y: 3, width: 4, height: 5};
        app.FromWasmBeginRenderTexture({...target, scissor: patch});
        assert.ok(enabled);
        app.FromWasmBeginRenderTexture(target);
        app.FromWasmBeginRenderTexture({...target, scissor: {...patch, y: 8}});
        app.FromWasmBeginRenderCanvas({clear_color: {}});
        assert.deepEqual(clears, [[2, 3, 4, 5], null, [2, 8, 4, 5], null]);
    });

    test(`WebGL ${version}: offscreen attachments survive rebinding but not resize, format change or retirement`, () => {
        const app = new module.namespace.WasmWebGL();
        let framebuffer, texture, depth, viewport, depthValue;
        const deleted = new Set(), clears = [];
        const destroy = object => {
            assert.ok(object && !deleted.has(object));
            deleted.add(object);
        };
        app.webgl2 = webgl2;
        app.textures = [];
        app.gl = {
            RGBA: 4, UNSIGNED_BYTE: 8, HALF_FLOAT: 16, FLOAT: 32, RGBA16F: 116, RGBA32F: 132,
            DEPTH_COMPONENT16: 216, DEPTH_COMPONENT32F: 232, COLOR_BUFFER_BIT: 1, DEPTH_BUFFER_BIT: 2,
            createTexture() { return {}; }, createRenderbuffer() { return {}; }, createFramebuffer() { return {}; },
            deleteTexture: destroy, deleteRenderbuffer: destroy, deleteFramebuffer: destroy,
            bindTexture(_, value) { texture = value; },
            bindRenderbuffer(_, value) { depth = value; },
            bindFramebuffer(_, value) { framebuffer = value; },
            framebufferTexture2D(_, __, ___, value) { framebuffer.color = value; },
            framebufferRenderbuffer(_, __, ___, value) { framebuffer.depth = value; },
            getExtension() { return {HALF_FLOAT_OES: 17}; },
            texParameteri() {},
            texImage2D(_, level, internal, width, height, border, format, type) {
                texture.storage = {internal, width, height, type};
            },
            renderbufferStorage(_, format, width, height) { depth.storage = {format, width, height}; },
            viewport(...rect) { viewport = rect; },
            clearColor() {}, clearDepth(value) { depthValue = value; },
            clear(flags) {
                if (flags & 1) assert.ok(framebuffer.color && !deleted.has(framebuffer.color));
                if (flags & 2) assert.ok(framebuffer.depth && !deleted.has(framebuffer.depth));
                clears.push(flags);
            }
        };
        const color = {texture_id: 0, width: 8, height: 6, component_bits: 8, init_only: true, clear_color: {}};
        const z = {texture_id: 1, width: 8, height: 6, init_only: true, clear_depth: 0.25};
        const draw = (color_target, depth_target) =>
            app.FromWasmBeginRenderTexture({width: 4, height: 3, color_target, depth_target});
        draw(color, z);
        const a = framebuffer.color, b = framebuffer.depth;
        assert.deepEqual(viewport, [0, 3, 4, 3]);
        assert.deepEqual(a.storage, {internal: 4, width: 8, height: 6, type: 8});
        assert.deepEqual(b.storage, {format: webgl2 ? 232 : 216, width: 8, height: 6});
        assert.equal(depthValue, 0.25);
        draw(color, z);
        draw(color);
        assert.equal(framebuffer.depth, null);
        draw({...color, texture_id: 2}, z);
        const other = framebuffer.color;
        assert.equal(framebuffer.depth, b);
        app.FromWasmReleaseTexture(color);
        assert.ok(deleted.has(a) && !deleted.has(framebuffer) && !deleted.has(b));
        draw({...color, texture_id: 2}, {...z, init_only: false});
        assert.deepEqual(clears, [3, 1, 2]);

        draw({...color, texture_id: 2, width: 9}, {...z, width: 9});
        assert.equal(framebuffer.color.storage.width, 9);
        assert.equal(framebuffer.depth.storage.width, 9);
        assert.deepEqual(clears, [3, 1, 2, 3]);
        draw({...color, texture_id: 2, width: 9, component_bits: 16}, {...z, width: 9});
        assert.ok(deleted.has(other));
        assert.equal(framebuffer.color.storage.type, webgl2 ? 16 : 17);
        const half = framebuffer.color;
        draw({...color, texture_id: 2, width: 9, component_bits: 32}, {...z, width: 9});
        assert.ok(deleted.has(half));
        assert.equal(framebuffer.color.storage.type, 32);
        assert.deepEqual(clears, [3, 1, 2, 3, 1, 1]);

        const floating = framebuffer.color, fbo = framebuffer;
        const xr = {};
        app.gl.bindFramebuffer(null, xr);
        app.FromWasmReleaseTexture(z);
        assert.ok(deleted.has(fbo) && deleted.has(b));
        assert.ok(!deleted.has(floating) && !deleted.has(xr));
        assert.equal(framebuffer, xr);
        draw({...color, texture_id: 1}, {...z, texture_id: 2});
        assert.ok(deleted.has(floating));
        assert.notEqual(framebuffer, fbo);
        assert.notEqual(framebuffer.depth, b);
        assert.equal(framebuffer.color.storage.type, 8);
        assert.equal(clears.at(-1), 3);
        const lastColor = framebuffer.color, lastDepth = framebuffer.depth;
        draw(undefined, {...z, texture_id: 2});
        assert.equal(framebuffer.color, null);
        assert.equal(framebuffer.depth, lastDepth);
        app.FromWasmReleaseTexture({texture_id: 1});
        assert.ok(deleted.has(lastColor) && !deleted.has(framebuffer));
        app.FromWasmReleaseTexture({texture_id: 2});
        assert.ok(deleted.has(lastDepth) && deleted.has(framebuffer));
    });

    test(`WebGL ${version}: uploads and recycled draw IDs cannot corrupt retained bindings`, () => {
        const app = new module.namespace.WasmWebGL();
        const source = new Float32Array(16);
        Object.assign(app, {webgl2, f32: source, memory: {buffer: source.buffer}});
        const units = [], frames = [], deleted = [];
        let unit, vao, bindings = 0, samplers = 0, programs = 0, arrays = 0;
        app.gl = {
            ARRAY_BUFFER: 1, ELEMENT_ARRAY_BUFFER: 2, TEXTURE0: 10,
            createBuffer() { return {}; }, deleteBuffer(buffer) { deleted.push(buffer); },
            bindBuffer(target, buffer) {
                if (target === this.ELEMENT_ARRAY_BUFFER && vao) vao.indices = buffer;
            },
            bufferData() {}, bufferSubData() {},
            useProgram() { programs++; },
            activeTexture(value) { unit = value - this.TEXTURE0; },
            bindTexture(_, texture) { units[unit] = texture; bindings++; },
            uniform1i() { samplers++; },
            createTexture() { return {}; }, texParameteri() {}, texImage2D() {},
            deleteTexture(texture) {
                for (let i = 0; i < units.length; i++) if (units[i] === texture) units[i] = null;
            },
        };
        app.OES_vertex_array_object = {
            createVertexArrayOES() { return {}; },
            bindVertexArrayOES(value) { vao = value; arrays++; },
            deleteVertexArrayOES(value) { deleted.push(value); },
        };
        app.ANGLE_instanced_arrays = {
            drawElementsInstancedANGLE(_, count, __, ___, instances) {
                frames.push([vao, vao.indices, count, instances, ...units]);
            }
        };
        const a = {}, b = {}, indices = {}, vertices = {}, stream = {};
        app.textures = [a, b];
        app.draw_shaders[0] = {
            program: {}, uniforms: [], geom_attribs: [], inst_attribs: [],
            texture_locs: [{loc: 0}, {loc: 1}], instance_slots: 2,
        };
        app.index_buffers[0] = {gl_buf: indices, length: 6};
        app.array_buffers = [{gl_buf: vertices}, {gl_buf: stream, length: 4}];
        const ids = {shader_id: 0, vao_id: 0, geom_ib_id: 0, geom_vb_id: 0, inst_vb_id: 1};
        const draw = (textures = [0, 1]) => app.FromWasmDrawCall({...ids, textures});
        app.FromWasmAllocVao(ids);
        const first = vao;
        draw();
        draw();
        assert.deepEqual([programs, arrays, samplers, bindings], [1, 1, 2, 2]);
        assert.deepEqual(frames, Array(2).fill([first, indices, 6, 2, a, b]));

        app.FromWasmAllocIndexBuffer({buffer_id: 1, data: {ptr: 0, len: 3}});
        app.FromWasmUploadTextureImage2D({
            texture_id: 2, allocate: true, width: 1, height: 1,
            bytes_per_pixel: 4, row_stride: 4, data: {ptr: 0, len: 4},
        });
        draw();
        assert.equal(frames.at(-1)[0], first);
        assert.equal(frames.at(-1)[1], indices);
        assert.equal(frames.at(-1)[5], b);
        app.FromWasmReleaseTexture({texture_id: 1});
        draw([0, undefined]);
        assert.equal(frames.at(-1)[5], null);
        app.textures[1] = {};
        draw();
        assert.equal(frames.at(-1)[5], app.textures[1]);

        app.FromWasmAllocVao({...ids, geom_ib_id: 1});
        const replacement = vao;
        draw();
        assert.notEqual(replacement, first);
        assert.equal(frames.at(-1)[1], app.index_buffers[1].gl_buf);
        app.FromWasmReleaseDrawCall(ids);
        assert.deepEqual(deleted, [first, replacement, stream]);
        app.FromWasmUploadInstanceBuffer({buffer_id: 1, data: {ptr: 0, len: 2}, start: 0, end: 2, capacity: 2});
        app.FromWasmAllocVao(ids);
        draw();
        assert.notEqual(frames.at(-1)[0], replacement);
        assert.notEqual(app.array_buffers[1].gl_buf, stream);
        assert.equal(app.array_buffers[0].gl_buf, vertices);
        assert.deepEqual(frames.at(-1).slice(1, 4), [indices, 6, 1]);
    });

    test(`WebGL ${version}: only active uniform prefixes reach the linked program`, () => {
        const app = new module.namespace.WasmWebGL();
        const active = [{name: "user_table[0]", size: 2}, {name: "draw_call_table[0]", size: 1}];
        const received = [], programs = [];
        app.webgl2 = webgl2;
        app.f32 = Float32Array.of(0, 42, 17, 99, 3, 4, 5, 6);
        app.memory = {buffer: app.f32.buffer};
        app.gl = {
            createShader() {}, shaderSource() {}, compileShader() {}, getShaderParameter() { return true; },
            createProgram() { return {}; }, attachShader() {}, linkProgram() {},
            useProgram(program) { programs.push(program); },
            bindFramebuffer() {}, viewport() {}, clearColor() {}, clearDepth() {}, clear() {},
            ACTIVE_UNIFORMS: 1, LINK_STATUS: 2,
            getProgramParameter(_, key) { return key === this.ACTIVE_UNIFORMS ? active.length : true; },
            getActiveUniform(_, i) { return active[i]; }, getUniformLocation(_, name) { return name; },
            getAttribLocation() { return -1; },
            uniform1fv(name, values, start = 0, count = values.length) {
                received.push([name, ...values.subarray(start, start + count)]);
            }
        };
        app.draw_shaders = [];
        app.FromWasmCompileWebGLShader({shader_id: 3, geometry_slots: 0, instance_slots: 1, textures: []});
        app.vaos = [{geom_ib_id: 0, inst_vb_id: 0}];
        app.array_buffers = [{length: 1}];
        app.index_buffers = [{length: 3}];
        app.OES_vertex_array_object = {bindVertexArrayOES() {}};
        app.ANGLE_instanced_arrays = {drawElementsInstancedANGLE() {}};
        const draw = (shader_id = 3) => app.FromWasmDrawCall({
            shader_id, vao_id: 0, user_uniforms: {ptr: 4, len: 3}, draw_call_uniforms: {ptr: 16, len: 4}
        });
        draw();
        app.f32[3] = 8;
        draw();
        assert.deepEqual(received, [["user_table[0]", 42, 17], ["draw_call_table[0]", 3]]);
        app.f32[2] = 0;
        draw();
        app.f32[2] = -0;
        draw();
        assert.deepEqual(received.slice(2), [["user_table[0]", 42, 0], ["user_table[0]", 42, -0]]);
        const words = new Uint32Array(app.memory.buffer);
        words[1] = 0x7fc00001;
        draw();
        draw();
        words[1] = 0x7fc00002;
        draw();
        assert.equal(received.length, 6);
        app.f32 = Float32Array.of(0, 42, 17, 99, 3, 4, 5, 6);
        app.memory.buffer = app.f32.buffer;
        draw();
        assert.deepEqual(received[6], ["user_table[0]", 42, 17]);
        assert.equal(programs.length, 1);

        app.FromWasmCompileWebGLShader({shader_id: 4, geometry_slots: 0, instance_slots: 1, textures: []});
        draw(4);
        draw(3);
        assert.equal(received.length, 9);
        assert.equal(programs.length, 3);
        app.canvas = {width: 16, height: 16};
        app.FromWasmBeginRenderCanvas({clear_color: {}});
        draw();
        assert.equal(programs.length, 4);
        assert.equal(received.length, 11);

        active.splice(0, 2, {name: "pass_table[0]", size: 49});
        app.FromWasmCompileWebGLShader({shader_id: 5, geometry_slots: 0, instance_slots: 1, textures: []});
        app.f32 = new Float32Array(49).fill(7);
        app.memory.buffer = app.f32.buffer;
        const eye = n => ({
            viewport: {}, projection_matrix: Array(16).fill(n),
            transform_matrix: Array(16).fill(n + 1), invtransform_matrix: Array(16).fill(n + 2)
        });
        app.xr = {layer: {}, left_eye: eye(1), right_eye: eye(4)};
        const drawEyes = () => app.FromWasmDrawCall({shader_id: 5, vao_id: 0, pass_uniforms: {ptr: 0, len: 49}});
        app.FromWasmBeginRenderCanvas({clear_color: {}});
        drawEyes();
        drawEyes();
        assert.deepEqual(received.slice(11).map(r => [r[1], r[17], r[33], r[49]]),
            [[1,2,3,7], [4,5,6,7], [1,2,3,7], [4,5,6,7]]);
        assert.ok(app.f32.every(x => x === 7));
        app.xr = undefined;
        app.FromWasmBeginRenderCanvas({clear_color: {}});
        drawEyes();
        assert.deepEqual(received.at(-1), ["pass_table[0]", ...app.f32]);
    });
}
