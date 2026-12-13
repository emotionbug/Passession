//! The web client's WebAssembly module: the native GUI built for `wasm32-wasip1`.
//!
//! Linking `psess_gui` exports Makepad's entry points (from the GUI's `app_main!`) and the
//! `psess_*` browser callbacks of `psess-browser`; the page's `boot.js` instantiates it. Native
//! builds compile this crate empty.
#![cfg(target_arch = "wasm32")]

extern crate psess_gui;
