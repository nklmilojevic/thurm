//! Terminal rendering primitives.

pub mod box_drawing;

#[cfg(any(target_os = "macos", target_os = "ios"))]
pub mod shaping;

#[cfg(any(target_os = "macos", target_os = "ios"))]
pub mod atlas;

#[cfg(any(target_os = "macos", target_os = "ios"))]
pub mod pass;

#[cfg(any(target_os = "macos", target_os = "ios"))]
mod submit;

pub mod images;

#[cfg(any(target_os = "macos", target_os = "ios"))]
pub mod pipelines;

#[cfg(any(target_os = "macos", target_os = "ios"))]
mod ring;

pub mod reflow;

#[cfg(any(target_os = "macos", target_os = "ios"))]
pub mod quads;

pub mod schedule;

pub mod scroll;

pub mod invalidation;

pub mod overlays;

pub mod commands;

pub mod frame;
