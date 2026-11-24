//! Capa segura sobre los frameworks de macOS que usa Midulive.
//!
//! Todo el código `unsafe` del proyecto vive en este crate: llamadas FFI
//! (VideoToolbox, AudioToolbox, CoreMedia, IOKit, libc), métodos de
//! Objective-C que `objc2` todavía marca como `unsafe` (no auditados),
//! delegados (`define_class!`) y el acceso a la memoria de los `CVPixelBuffer`.
//!
//! Cada función pública es segura con cualquier argumento: los requisitos de
//! cada llamada se comprueban o se garantizan aquí, y cada bloque `unsafe`
//! explica por qué es correcto. La aplicación (`midulive`) declara
//! `#![forbid(unsafe_code)]` y sólo usa estas APIs.

#![deny(unsafe_op_in_unsafe_fn)]

pub mod aac;
pub mod av;
pub mod capture;
pub mod cf;
pub mod cg;
pub mod ci;
pub mod cm;
pub mod consts;
pub mod cv;
pub mod iokit;
pub mod metal;
pub mod process;
pub mod text;
pub mod vision;
pub mod vt;
pub mod web;

/// Ejecuta código de Rust llamado desde el sistema (callbacks, delegados,
/// bloques). Un pánico no puede atravesar marcos de C/Objective-C: si ocurre,
/// el proceso termina (el mensaje del pánico ya se ha escrito).
pub(crate) fn from_system<R>(f: impl FnOnce() -> R) -> R {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)) {
        Ok(value) => value,
        Err(_) => std::process::abort(),
    }
}
