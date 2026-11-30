//! The questions only a native process can answer.
//!
//! Both front doors need these: the shell that loads the wasm component
//! (`apps/host`) and the native binary that is still the daemon's own process
//! on a build without the component (`apps/cli`, `apps/daemon`). Neither can
//! borrow the other's copy — the shell would drag in the whole daemon, and the
//! daemon cannot link Wasmtime — so the answers live here once.
//!
//! Kernel isolation diagnostics ([`isolation`]), process-group
//! ownership, and where a program is installed ([`locate`]). What they share is
//! that a WASI guest cannot work either one out: kernel capabilities require
//! native syscalls, and `PATH` is a native concept the guest cannot even split. The guest asks the shell over the `genehub:host` imports, and
//! the shell answers from here.

#[cfg(all(feature = "image-preview", not(target_family = "wasm")))]
pub mod image_preview;

pub mod isolation;

#[cfg(not(target_family = "wasm"))]
pub mod fs_watch;

#[cfg(not(target_family = "wasm"))]
pub mod locate;

#[cfg(all(unix, not(target_family = "wasm")))]
pub mod process_group;

#[cfg(all(
    not(target_family = "wasm"),
    any(target_os = "linux", target_os = "macos", windows)
))]
pub mod process_exit;
