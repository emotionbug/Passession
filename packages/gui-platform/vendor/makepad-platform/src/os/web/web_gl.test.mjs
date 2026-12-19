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
        app.FromWasmBeginRenderTexture({width: 3, height: 2, color_targets: [{...slot, clear_color: {}}]});
        const texture = bound;
        app.FromWasmReleaseTexture(slot);
        assert.deepEqual(deleted, [texture._framebuffer, texture]);
        upload(true, 0, 0, 3, 2, 1, 3, 2);
        assert.notEqual(bound, texture);
        assert.deepEqual([...bound.pixels], [2, 3, 4, 5, 6, 7]);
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
