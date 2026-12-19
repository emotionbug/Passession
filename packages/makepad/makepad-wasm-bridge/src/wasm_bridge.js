export function init_env(env) {
    let _wasm = null;
    
    env.js_console_log = (u8_ptr, len) => _wasm._bridge.js_console_log(u8_ptr, len);
    env.js_console_error = (u8_ptr, len) => _wasm._bridge.js_console_error(u8_ptr, len);
    env.js_time_now = () => _wasm._bridge.js_time_now();
    env.js_open_web_socket = (id, url_ptr, url_len) => console.error("js_open_web_socket out of context");
    env.js_web_socket_send_string = (id, str_ptr, url_len) => console.error("js_web_socket_send_string out of context");
    env.js_web_socket_send_binary = (id, bin_ptr, bin_len) => console.error("js_web_socket_send_binary out of context");

    return (wasm) => { _wasm = wasm };
}

export class WasmBridge {
    constructor(wasm, dispatch) {
        this.wasm = wasm;
        if(wasm === undefined){
            return console.error("Wasm object is undefined, check your URL and build output")
        }
        this.wasm._bridge = this;
        this.dispatch = dispatch;
        this.exports = wasm.exports;
        this.memory = wasm._memory;
        this.wasm_url = wasm._wasm_url;
        this.decoder = new TextDecoder();
        
        this.from_wasm_args = {};
        
        this.update_array_buffer_refs();
        
        this.wasm_init_panic_hook();
    }
    
    create_js_message_bridge(wasm_app) {
        let msg = new FromWasmMsg(this, this.wasm_get_js_message_bridge(wasm_app));
        let code = msg.read_str();
        msg.free();
        // this class can also be loaded from file.
        this.msg_class = new Function("ToWasmMsg", "FromWasmMsg", code)(ToWasmMsg, FromWasmMsg);
    }
    
    clear_memory_refs() {
        this.exports = null;
        this.memory = null;
        this.wasm._memory = null;
        this.f32 = null;
        this.u32 = null;
        this.f64 = null;
        this.wasm = null;
    }
    
    update_array_buffer_refs() {
        const buffer = this.memory.buffer;
        if (this.u32?.buffer !== buffer || this.u32.byteLength !== buffer.byteLength) {
            this.f32 = new Float32Array(buffer);
            this.u32 = new Uint32Array(buffer);
            this.f64 = new Float64Array(buffer);
        }
    }
    
    new_to_wasm() {
        return new this.msg_class.ToWasmMsg(this);
    }
    
    new_from_wasm(ptr) {
        return new this.msg_class.FromWasmMsg(this, ptr);
    }
    
    clone_data_u8(obj) {
        var dst = new ArrayBuffer(obj.len);
        let u8 = new Uint8Array(dst);
        u8.set (this.view_data_u8(obj));
        return u8;
    }
    
    view_data_u8(obj) {
        return new Uint8Array(this.memory.buffer, obj.ptr, obj.len)
    }
    
    free_data_u8(obj) {
        this.wasm_free_data_u8(obj.ptr, obj.len, obj.capacity);
    }
    
    wasm_get_js_message_bridge(wasm_app) {
        let new_ptr = this.exports.wasm_get_js_message_bridge(wasm_app);
        this.update_array_buffer_refs();
        return new_ptr
    }
    
    wasm_new_msg_with_u64_capacity(capacity) {
        let new_ptr = this.exports.wasm_new_msg_with_u64_capacity(capacity)
        this.update_array_buffer_refs();
        return new_ptr
    }
    
    wasm_msg_reserve_u64(ptr, capacity) {
        let new_ptr = this.exports.wasm_msg_reserve_u64(ptr, capacity);
        this.update_array_buffer_refs();
        return new_ptr
    }
    
    wasm_msg_free(ptr) {
        this.exports.wasm_msg_free(ptr);
        this.update_array_buffer_refs();
    }
    
    wasm_new_data_u8(capacity) {
        let new_ptr = this.exports.wasm_new_data_u8(capacity);
        this.update_array_buffer_refs();
        return new_ptr
    }
    
    wasm_free_data_u8(ptr, len, cap) {
        this.exports.wasm_free_data_u8(ptr, len, cap);
        this.update_array_buffer_refs();
    }
    
    wasm_init_panic_hook() {
        this.exports.wasm_init_panic_hook();
        this.update_array_buffer_refs();
    }

    u8_to_string(ptr, len){
        const bytes = new Uint8Array(this.memory.buffer, ptr, len);
        return this.decoder.decode(bytes.buffer instanceof ArrayBuffer ? bytes : bytes.slice());
    }

    js_console_log(u8_ptr, len) {
        console.log(this.u8_to_string(u8_ptr, len));
    }
    
    js_console_error(u8_ptr, len) {
        console.error(this.u8_to_string(u8_ptr, len), '');
    }
    
    js_time_now(){
        return Date.now() / 1000.0;
    }
            
    static create_shared_memory() {
        let timeout = setTimeout(_ => {
            document.body.innerHTML = "<div style='margin-top:30px;margin-left:30px; color:white;'>Please close and re-open the browsertab - Shared memory allocation failed, this is a bug of iOS safari and apple needs to fix it.</div>"
        }, 1000)
        let mem = new WebAssembly.Memory({initial: 64, maximum: 16384, shared: true});
        clearTimeout(timeout);
        return mem;
    }
    
    static async supports_simd() {
        let bytes = Uint8Array.from([0, 97, 115, 109, 1, 0, 0, 0, 1, 5, 1, 96, 0, 1, 123, 3, 2, 1, 0, 10, 10, 1, 8, 0, 65, 0, 253, 15, 253, 98, 11, 0, 10, 4, 110, 97, 109, 101, 2, 3, 1, 0, 0]);
        return WebAssembly.instantiate(bytes).then(_ => {
            return true
        }, _ => {
            return false
        })
    }

    static instantiate_wasm(module, memory, env) {
        let set_wasm = init_env(env);

        if (memory !== undefined) {
            env.memory = memory;
        }
        
        return WebAssembly.instantiate(module, {env}).then(wasm => {
            set_wasm(wasm);
            wasm._has_thread_support = env.memory !== undefined;
            wasm._memory = env.memory? env.memory: wasm.exports.memory;
            wasm._module = module;
            return wasm
        }, error => {
            if (error.name == "LinkError") { // retry as multithreaded
                env.memory = this.create_shared_memory();
                return WebAssembly.instantiate(module, {env}).then(wasm => {
                    set_wasm(wasm);
                    wasm._has_thread_support = true;
                    wasm._memory = env.memory;
                    wasm._module = module;
                    return wasm
                }, error => {
                    console.error(error);
                    return error
                })
            }
            else {
                console.error(error);
                return error
            }
        })
    }
    
    static fetch_and_instantiate_wasm(wasm_url, memory) {
        return WebAssembly.compileStreaming(fetch(wasm_url))
            .then(
            (module) => this.instantiate_wasm(module, memory, {_post_signal: _ => {}}),
            error => {
                console.error(error)
            }
        )
    }
}

export class ToWasmMsg {
    constructor(app) {
        this.app = app;
        this.reset(0);
    }

    reset(ptr) {
        this.ptr = ptr;
        this.u32_ptr = ptr >>> 2;
        this.u32_offset = this.u32_ptr + 2;
        this.u32_needed_capacity = 2;
    }

    begin_block(lo, hi, size) {
        this.reserve_u32(4 + size); // id, length, body and possible alignment
        const start = this.u32_offset - this.u32_ptr;
        const words = this.app.u32;
        words[this.u32_offset++] = lo;
        words[this.u32_offset++] = hi;
        words[this.u32_offset++] = 0;
        return start;
    }

    end_block(start) {
        const words = this.app.u32;
        if (this.u32_offset & 1) words[this.u32_offset++] = 0;
        // The buffer may have moved. The block length includes its id, not
        // the message header or any preceding blocks.
        this.u32_needed_capacity = this.u32_offset - this.u32_ptr;
        words[this.u32_ptr + start + 2] = (this.u32_needed_capacity - start) / 2;
    }

    write_length() {
        const offset = this.u32_offset - this.u32_ptr;
        if (offset & 1) this.app.u32[this.u32_offset] = 0;
        const len = Math.ceil(offset / 2);
        this.app.u32[this.u32_ptr + 1] = len;
        return len;
    }

    reserve_u32(count) {
        const app = this.app;
        // Other exports (e.g. network callbacks) can grow memory between events.
        app.update_array_buffer_refs();
        this.u32_needed_capacity += count;
        const needed = Math.ceil(this.u32_needed_capacity / 2);
        const offset = this.u32_offset - this.u32_ptr;
        if (!this.ptr) {
            this.ptr = app.wasm_new_msg_with_u64_capacity(Math.max(32, needed));
        } else if (needed > app.u32[this.u32_ptr]) {
            const len = this.write_length();
            this.ptr = app.wasm_msg_reserve_u64(this.ptr, needed - len);
        } else {
            return;
        }
        this.u32_ptr = this.ptr >>> 2;
        this.u32_offset = this.u32_ptr + offset;
    }

    push_data_u8(input) {
        const app = this.app;
        const len = input.byteLength;
        const buffer = ArrayBuffer.isView(input) ? input.buffer : input;
        const offset = input.byteOffset ?? 0;
        const in_memory = buffer === app.memory.buffer;
        const ptr = app.wasm_new_data_u8(len);
        const bytes = !in_memory && input instanceof Uint8Array
            ? input : new Uint8Array(in_memory ? app.memory.buffer : buffer, offset, len);
        new Uint8Array(app.memory.buffer, ptr, len).set(bytes);
        app.u32[this.u32_offset++] = ptr;
        app.u32[this.u32_offset++] = len;
    }

    release_ownership() {
        const ptr = this.ptr;
        if (!ptr) throw new Error("double finalise");
        this.write_length();
        this.reset(0);
        return ptr;
    }

    push_str(str) {
        // The bridge stores one u32 per Rust char, not per UTF-16 code unit.
        this.reserve_u32(str.length + 1);
        const words = this.app.u32;
        const start = this.u32_offset++;
        for (let i = 0; i < str.length; i++) {
            const point = str.codePointAt(i);
            if (point > 0xffff) i++;
            words[this.u32_offset++] = point >= 0xd800 && point <= 0xdfff ? 0xfffd : point;
        }
        words[start] = this.u32_offset - start - 1;
    }
}

export class FromWasmMsg {
    constructor(app, ptr) {
        this.app = app
        this.ptr = ptr;
        this.u32_ptr = ptr >>> 2;
        this.u32_offset = this.u32_ptr + 2;
    }

    free(next) {
        // A nested pump may already have acquired the next input. Never reuse
        // a response until its last handler returns, or retain more than 64 KiB.
        if (next && !next.ptr && this.app.u32[this.u32_ptr] <= 8192) {
            next.reset(this.ptr);
        } else {
            this.app.wasm_msg_free(this.ptr);
        }
        this.app = null;
        this.ptr = 0;
        this.u32_ptr = 0;
        this.u32_offset = 0;
    }
    
    read_str() {
        let app = this.app;
        let len = app.u32[this.u32_offset ++];
        let str = "";
        for (let i = 0; i < len; i ++) {
            str += String.fromCodePoint(app.u32[this.u32_offset ++]);
        }
        return str
    }
    
    dispatch_on_app() {
        let app = this.app;
        let u32_len = app.u32[this.u32_ptr + 1] << 1;
        while ((this.u32_offset) - this.u32_ptr < u32_len) {
            let msg_id = app.u32[this.u32_offset ++];
            this.u32_offset ++; // skip second u32 of id
            this.u32_offset ++; // skip body len
            // dispatch to deserializer
            if (this[msg_id] !== undefined) {
                this[msg_id]();
            }
            else {
                this.dispatch[msg_id]()
            }
            this.u32_offset += this.u32_offset & 1; // align
        }
    }
}

function base64_to_array_buffer(base64) {
    var bin = window.atob(base64);
    var u8 = new Uint8Array(bin.length);
    for (var i = 0; i < bin.length; i ++) {
        u8[i] = bin.charCodeAt(i);
        console.log(u8[i]);
    }
    console.log(u8)
    return u8.buffer;
}
