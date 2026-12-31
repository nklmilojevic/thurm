//! Terminal rendering primitives.

pub mod box_drawing;

#[cfg(any(target_os = "macos", target_os = "ios"))]
pub mod shaping;

#[cfg(any(target_os = "macos", target_os = "ios"))]
pub mod atlas;

#[cfg(any(target_os = "macos", target_os = "ios"))]
pub mod pass;
