// node --experimental-vm-modules --test web.test.mjs
import assert from "node:assert/strict";
import {readFile} from "node:fs/promises";
import test from "node:test";
import {createContext, SourceTextModule} from "node:vm";

class Element extends EventTarget {
    style = {};
    value = "";
    setAttribute() {}
    focus() {}
    fire(type, props) {
        const event = Object.assign(new Event(type, {cancelable: true}), props);
        this.dispatchEvent(event);
        return event.defaultPrevented;
    }
}

const context = createContext({document: {createElement: () => new Element(), body: {appendChild() {}}}});
const source = async path => new SourceTextModule(await readFile(new URL(path, import.meta.url), "utf8"), {context});
const bridge = await source("../../../../makepad-wasm-bridge/src/wasm_bridge.js");
const web = await source("./web.js");
await web.link(() => bridge);
await web.evaluate();
const {WasmWebBrowser} = web.namespace;
const {ToWasmMsg, FromWasmMsg} = bridge.namespace;

function keyboard() {
    const app = Object.create(WasmWebBrowser.prototype);
    const events = [];
    Object.assign(app, {
        detect: {}, handlers: {}, do_wasm_pump() {},
        to_wasm: {
            ToWasmKeyDown({key}) { events.push(["down", key.key_code, key.modifiers]); },
            ToWasmKeyUp({key}) { events.push(["up", key.key_code, key.modifiers]); },
            ToWasmTextInput({input, was_paste, replace_last}) { events.push([input, was_paste, replace_last]); },
            ToWasmTextCopy() { events.push("copy"); },
            ToWasmTextCut() { events.push("cut"); },
        },
    });
    app.bind_keyboard();
    return {app, ta: app.text_area, events};
}

test("deliver whole text and one IME commit regardless of final input ordering", () => {
    const {ta, events} = keyboard();
    const insert = (text, inputType = "insertText", isComposing = false) => {
        ta.value += text;
        ta.fire("input", {inputType, isComposing});
    };
    insert("a");
    insert("\u{1f469}\u200d\u{1f4bb}e\u0301");
    for (const echo of [false, true]) {
        ta.fire("compositionstart");
        insert("ㅎ", "insertCompositionText", true);
        ta.fire("keydown", {keyCode: 13, isComposing: true});
        ta.value = "한글\u{20000}";
        ta.fire("input", {inputType: "insertCompositionText"});
        ta.fire("compositionend", {data: ta.value});
        if (echo) insert("한글\u{20000}", "insertFromComposition");
    }
    ta.fire("compositionstart");
    insert("cancel", "insertCompositionText", true);
    ta.fire("compositionend", {data: ""});
    ta.fire("keydown", {keyCode: 13});
    insert("\n", "insertLineBreak");
    assert.equal(ta.fire("keydown", {keyCode: 8}), true);
    assert.equal(ta.fire("keydown", {keyCode: 90, ctrlKey: true}), true);
    ta.fire("keyup", {keyCode: 90, ctrlKey: true});
    assert.deepEqual(events, [
        ["a", false, false], ["\u{1f469}\u200d\u{1f4bb}e\u0301", false, false],
        ["한글\u{20000}", false, false], ["한글\u{20000}", false, false],
        ["down", 13, 0], ["down", 8, 0], ["down", 90, 2], ["up", 90, 2],
    ]);
});

test("native copy/cut own their individual response; paste never carries over to typing", () => {
    const {app, ta, events} = keyboard();
    const writes = [];
    const clipboardData = {
        setData(type, text) { writes.push([type, text]); },
        getData(type) { return type === "text/plain" ? "첫줄\n\u{20000}" : ""; },
    };
    ta.fire("keydown", {keyCode: 67, metaKey: true});
    let response = "selection\u{20000}";
    app.do_wasm_pump = () => {
        if (response) app.FromWasmTextCopyResponse({response});
    };
    assert.equal(ta.fire("copy", {clipboardData}), true);
    response = null;
    ta.fire("copy", {clipboardData});
    ta.fire("cut");
    response = "remove";
    ta.fire("cut", {clipboardData});
    assert.deepEqual(writes, [["text/plain", "selection\u{20000}"], ["text/plain", "remove"]]);
    response = null;
    assert.equal(ta.fire("paste", {clipboardData}), true);
    ta.value = "\n";
    ta.fire("input", {inputType: "insertFromPaste"});
    ta.value = "after";
    ta.fire("input", {inputType: "insertText"});
    assert.deepEqual(events, [
        ["down", 67, 8], "copy", "copy", "cut",
        ["첫줄\n\u{20000}", true, false], ["\n", true, false], ["after", false, false],
    ]);
});

function memoryApp() {
    const app = Object.create(WasmWebBrowser.prototype);
    app.memory = new WebAssembly.Memory({initial: 2});
    app.update_array_buffer_refs();
    app.msg_class = {ToWasmMsg, FromWasmMsg};
    app.to_wasm = app.new_to_wasm();
    return app;
}

test("scalar strings, odd padding and relative block lengths survive relocation and detached views", () => {
    const app = memoryApp();
    const memory = app.memory;
    const msg = app.to_wasm;
    app.exports = {
        wasm_new_msg_with_u64_capacity(cap) {
            app.u32[2] = cap;
            return 8;
        },
        wasm_msg_reserve_u64(ptr, extra) {
            const len = app.u32[ptr / 4 + 1];
            memory.grow(1);
            const words = new Uint32Array(memory.buffer);
            words.copyWithin(128, ptr / 4, ptr / 4 + 2 * len);
            words[128] = len + extra;
            return 512;
        },
    };
    const first = msg.begin_block(1, 2, 1);
    msg.push_str("\u{1f642}한\ud800");
    msg.end_block(first);
    memory.grow(0);
    const second = msg.begin_block(3, 4, 1);
    msg.push_str("\u{20000}".repeat(100));
    msg.end_block(second);
    const ptr = msg.release_ownership();
    const start = ptr / 4;
    assert.deepEqual([...app.u32.slice(start + 1, start + 14)],
        [57, 1, 2, 4, 3, 0x1f642, 0xd55c, 0xfffd, 0, 3, 4, 52, 100]);
    const reply = new FromWasmMsg(app, ptr);
    reply.u32_offset += 3;
    assert.equal(reply.read_str(), "\u{1f642}한\ufffd");
    reply.u32_offset += 4;
    assert.equal(reply.read_str(), "\u{20000}".repeat(100));
    assert.throws(() => msg.release_ownership(), /double/);
    reply.free(msg);
    app.u32[start + 3] = 99;
    app.u32[start + 4] = 77;
    msg.push_str("");
    msg.release_ownership();
    assert.deepEqual([...app.u32.slice(start + 1, start + 5)], [2, 0, 0, 77]);
});

test("binary input keeps the exact byte range if allocating it grows WASM memory", () => {
    const app = memoryApp();
    app.u32[2] = 32;
    app.to_wasm.reset(8);
    const bytes = new Uint8Array(app.memory.buffer, 128, 4);
    bytes.set([4, 5, 6, 7]);
    app.exports = {wasm_new_data_u8() { app.memory.grow(1); return 256; }};
    app.to_wasm.push_data_u8(bytes.subarray(1, 3));
    assert.deepEqual([...app.u32.slice(4, 6)], [256, 2]);
    assert.deepEqual([...new Uint8Array(app.memory.buffer, 256, 2)], [5, 6]);
});

test("pump exchanges bounded buffers without reentering Rust or overwriting an active reply", () => {
    const app = memoryApp();
    const freed = [], requests = [], replies = [];
    let next = 8, output = 0, busy = false;
    const allocate = cap => {
        const ptr = next;
        next += cap * 8;
        app.u32[ptr / 4] = cap;
        return ptr;
    };
    output = allocate(32);
    const pump = text => {
        app.to_wasm.push_str(text);
        app.do_wasm_pump();
    };
    app.msg_class.FromWasmMsg = class extends FromWasmMsg {
        1() {
            const text = this.read_str();
            if (text === "outer") pump("nested");
            replies.push([text, this.app.u32[this.u32_offset++]]);
        }
    };
    app.exports = {
        wasm_new_msg_with_u64_capacity: allocate,
        wasm_msg_free(ptr) { freed.push(ptr); },
        wasm_process_msg(ptr) {
            assert.equal(busy, false);
            busy = true;
            const request = new FromWasmMsg(app, ptr).read_str();
            requests.push(request);
            if (request === "import") pump("queued");
            const reply = output;
            output = ptr;
            const data = Array.from(request, ch => ch.codePointAt(0));
            const length = Math.ceil((7 + data.length) / 2);
            app.u32.set([length, 1, 0, length - 1, data.length, ...data, requests.length], reply / 4 + 1);
            busy = false;
            return reply;
        },
    };
    pump("warm");
    const end = next;
    pump("second");
    pump("third");
    assert.equal(next, end);
    pump("outer");
    pump("import");
    assert.deepEqual(requests, ["warm", "second", "third", "outer", "nested", "import", "queued"]);
    assert.deepEqual(replies, [["warm", 1], ["second", 2], ["third", 3], ["nested", 5], ["outer", 4], ["import", 6], ["queued", 7]]);
    const huge = allocate(9000);
    const empty = new ToWasmMsg(app);
    new FromWasmMsg(app, huge).free(empty);
    assert.ok(freed.includes(huge));
    assert.equal(empty.ptr, 0);
});
