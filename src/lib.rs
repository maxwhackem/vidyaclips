// The FFI modules predate edition 2024's `unsafe_op_in_unsafe_fn` lint: every
// call in an `unsafe fn` is already inside the caller's unsafe contract, and
// wrapping thousands of Win32 calls in extra blocks would only add noise.
#![allow(unsafe_op_in_unsafe_fn)]

pub mod app;
pub mod audio;
pub mod capture;
pub mod config;
pub mod dup;
pub mod encode;
pub mod gpu;
pub mod mf;
pub mod mux;
pub mod pipeline;
pub mod ring;
pub mod key_hook;
pub mod screenshot;
pub mod settings_ui;
pub mod source;
pub mod toaster;
pub mod worker;
