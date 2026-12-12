// SPDX-License-Identifier: GPL-3.0-only
// Copyright © 2026 Miguel Ángel Durán (midudev). Additional terms under
// section 7 of the license (attribution, trademarks): see NOTICE.md.
//! Capa segura sobre los frameworks del sistema (macOS / Linux) que usa Midulive.
//!
//! Todo el código `unsafe` del proyecto vive en este crate: llamadas FFI
//! (VideoToolbox, AudioToolbox, CoreMedia, IOKit, libc en macOS; syscalls de
//! libc en Linux). La aplicación (`midulive`) declara `#![forbid(unsafe_code)]`
//! y sólo usa estas APIs.

#![deny(unsafe_op_in_unsafe_fn)]

#[cfg(target_os = "macos")]
pub mod aac;
#[cfg(target_os = "macos")]
pub mod av;
#[cfg(target_os = "macos")]
pub mod capture;
#[cfg(target_os = "macos")]
pub mod cf;
#[cfg(target_os = "macos")]
pub mod cg;
#[cfg(target_os = "macos")]
pub mod ci;
#[cfg(target_os = "macos")]
pub mod cm;
#[cfg(target_os = "macos")]
pub mod consts;
#[cfg(target_os = "macos")]
pub mod cv;
#[cfg(target_os = "macos")]
pub mod fs;
#[cfg(target_os = "macos")]
pub mod input;
#[cfg(target_os = "macos")]
pub mod iokit;
#[cfg(target_os = "macos")]
pub mod metal;
#[cfg(target_os = "macos")]
pub mod process;
#[cfg(target_os = "macos")]
pub mod text;
#[cfg(target_os = "macos")]
pub mod vision;
#[cfg(target_os = "macos")]
pub mod vt;
#[cfg(target_os = "macos")]
pub mod web;

#[cfg(target_os = "linux")]
#[path = "linux/aac.rs"]
pub mod aac;
#[cfg(target_os = "linux")]
#[path = "linux/av.rs"]
pub mod av;
#[cfg(target_os = "linux")]
#[path = "linux/cg.rs"]
pub mod cg;
#[cfg(target_os = "linux")]
#[path = "linux/ci.rs"]
pub mod ci;
#[cfg(target_os = "linux")]
#[path = "linux/cv.rs"]
pub mod cv;
#[cfg(target_os = "linux")]
#[path = "linux/fs.rs"]
pub mod fs;
#[cfg(target_os = "linux")]
#[path = "linux/input.rs"]
pub mod input;
#[cfg(target_os = "linux")]
#[path = "linux/iokit.rs"]
pub mod iokit;
#[cfg(target_os = "linux")]
#[path = "linux/process.rs"]
pub mod process;

/// Ejecuta código de Rust llamado desde el sistema (callbacks, delegados,
/// bloques) dentro de un `autoreleasepool` (en macOS) y capturando pánicos.
#[cfg(target_os = "macos")]
pub(crate) fn from_system_or<R>(default: R, f: impl FnOnce() -> R) -> R {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| objc2::rc::autoreleasepool(|_| f()))) {
        Ok(value) => value,
        Err(_) => default,
    }
}

#[cfg(target_os = "linux")]
pub(crate) fn from_system_or<R>(default: R, f: impl FnOnce() -> R) -> R {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)) {
        Ok(value) => value,
        Err(_) => default,
    }
}

pub(crate) fn from_system(f: impl FnOnce()) {
    from_system_or((), f);
}
