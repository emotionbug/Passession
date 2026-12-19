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
        upload(4, 0, 4, 16);
        assert.deepEqual(writes, [[0, 6], [8, 1], [24, 2], [0, 12], [0, 12], [0, 4]]);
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

    test(`WebGL ${version}: only active uniform prefixes reach the linked program`, () => {
        const app = new module.namespace.WasmWebGL();
        const active = [{name: "user_table[0]", size: 2}, {name: "draw_call_table[0]", size: 1}];
        const received = [];
        app.webgl2 = webgl2;
        app.f32 = Float32Array.of(0, 42, 17, 99, 3, 4, 5, 6);
        app.memory = {buffer: app.f32.buffer};
        app.gl = {
            createShader() {}, shaderSource() {}, compileShader() {}, getShaderParameter() { return true; },
            createProgram() {}, attachShader() {}, linkProgram() {}, useProgram() {},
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
        app.FromWasmDrawCall({shader_id: 3, vao_id: 0, user_uniforms: {ptr: 4, len: 3}, draw_call_uniforms: {ptr: 16, len: 4}});
        assert.deepEqual(received, [["user_table[0]", 42, 17], ["draw_call_table[0]", 3]]);
    });
}
