//! Per-terminal shared quad buffers. Only the completion bits cross threads.
use crate::pass::Buffer;
use block2::RcBlock;
use objc2::{rc::Retained, runtime::ProtocolObject};
use objc2_metal::{MTLBuffer, MTLCommandBuffer, MTLDevice, MTLResourceOptions};
use std::{
    ptr::{self, NonNull},
    sync::{
        Arc,
        atomic::{AtomicU8, Ordering},
    },
};

const SLOTS: usize = 3;

#[derive(Default)]
pub struct Ring {
    buffers: [Option<Retained<Buffer>>; SLOTS],
    busy: Arc<AtomicU8>,
    pending: Option<usize>,
}

impl Ring {
    fn reserve(&mut self) -> Option<usize> {
        if self.pending.is_some() {
            return None;
        }
        let mask = self.busy.load(Ordering::Acquire);
        let index = (0..SLOTS).find(|i| mask & (1 << i) == 0)?;
        self.busy.fetch_or(1 << index, Ordering::Relaxed);
        self.pending = Some(index);
        Some(index)
    }

    fn finish(&mut self, commands: Option<&ProtocolObject<dyn MTLCommandBuffer>>) {
        let Some(index) = self.pending.take() else {
            return;
        };
        let mask = !(1 << index);
        if let Some(commands) = commands {
            let busy = self.busy.clone();
            let release = RcBlock::new(move |_: NonNull<ProtocolObject<dyn MTLCommandBuffer>>| {
                busy.fetch_and(mask, Ordering::Release);
            });
            // SAFETY: Metal copies this block before returning. Only the atomic
            // bitset is captured, and it outlives the renderer on teardown.
            unsafe { commands.addCompletedHandler(RcBlock::as_ptr(&release)) }
        } else {
            self.busy.fetch_and(mask, Ordering::Release);
        }
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn thurm_ring_new() -> *mut Ring {
    Box::into_raw(Box::default())
}

/// # Safety
/// Free a ring returned by thurm_ring_new once, after the last host call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_ring_free(ring: *mut Ring) {
    if !ring.is_null() {
        // SAFETY: Ownership returns to Rust exactly once.
        drop(unsafe { Box::from_raw(ring) });
    }
}

/// # Safety
/// Only the render thread may access the live ring. Finish every successful
/// reservation, even when the frame never acquires a drawable or buffer.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_ring_begin(ring: *mut Ring) -> bool {
    // SAFETY: The render thread exclusively owns the ring.
    unsafe { ring.as_mut() }.is_some_and(|ring| ring.reserve().is_some())
}

/// # Safety
/// The render thread owns the ring and borrows a live, fixed Metal device.
/// Request at most one buffer per reservation and write only before finish.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_ring_buffer(
    ring: *mut Ring,
    device: *const ProtocolObject<dyn MTLDevice>,
    length: usize,
) -> *const Buffer {
    // SAFETY: Both inputs are live for the call. Only this thread mutates slots.
    let (Some(ring), Some(device)) = (unsafe { ring.as_mut() }, unsafe { device.as_ref() }) else {
        return ptr::null();
    };
    let Some(i) = ring.pending else {
        return ptr::null();
    };
    let limit = device.maxBufferLength();
    if length == 0 || length > limit {
        return ptr::null();
    }
    if !ring.buffers[i]
        .as_ref()
        .is_some_and(|b| b.length() >= length)
    {
        let size = length.saturating_add(length / 2).max(65_536).min(limit);
        let Some(buffer) =
            device.newBufferWithLength_options(size, MTLResourceOptions::StorageModeShared)
        else {
            return ptr::null();
        };
        ring.buffers[i] = Some(buffer);
    }
    ring.buffers[i]
        .as_deref()
        .map_or(ptr::null(), ptr::from_ref)
}

/// # Safety
/// Finish each successful begin once. Supply a live, uncommitted command
/// buffer for every submitted frame, or null when abandoning the frame.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_ring_finish(
    ring: *mut Ring,
    commands: *const ProtocolObject<dyn MTLCommandBuffer>,
) {
    // SAFETY: The render thread owns the ring and commands for this call.
    if let Some(ring) = unsafe { ring.as_mut() } {
        ring.finish(unsafe { commands.as_ref() });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_completed_or_abandoned_slots_are_reused() {
        let mut ring = Ring::default();
        assert_eq!(ring.reserve(), Some(0));
        assert_eq!(ring.reserve(), None);
        ring.finish(None);
        assert_eq!(ring.reserve(), Some(0));
        ring.finish(None);
        ring.busy.store(0b111, Ordering::Release);
        assert_eq!(ring.reserve(), None);
        ring.busy.fetch_and(!0b010, Ordering::Release);
        assert_eq!(ring.reserve(), Some(1));
        ring.finish(None);
        assert_eq!(ring.busy.load(Ordering::Acquire), 0b101);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn buffer_requires_a_reservation_and_cancellation_releases_it() {
        use objc2_metal::MTLCreateSystemDefaultDevice;
        let Some(device) = MTLCreateSystemDefaultDevice() else {
            return;
        };
        let mut ring = Ring::default();
        // SAFETY: The live device and ring are used only by this thread.
        unsafe {
            assert!(thurm_ring_buffer(&mut ring, &*device, 64).is_null());
            for length in [0, usize::MAX] {
                assert!(thurm_ring_begin(&mut ring));
                assert!(thurm_ring_buffer(&mut ring, &*device, length).is_null());
                assert!(!thurm_ring_begin(&mut ring));
                thurm_ring_finish(&mut ring, ptr::null());
            }
            assert!(thurm_ring_begin(&mut ring));
            let buffer = thurm_ring_buffer(&mut ring, &*device, 64);
            assert!(!buffer.is_null());
            thurm_ring_finish(&mut ring, ptr::null());
            assert!(thurm_ring_buffer(&mut ring, &*device, 64).is_null());
            assert!(thurm_ring_begin(&mut ring));
            assert_eq!(thurm_ring_buffer(&mut ring, &*device, 64), buffer);
            thurm_ring_finish(&mut ring, ptr::null());
        }
        assert_eq!(ring.busy.load(Ordering::Acquire), 0);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn queued_callbacks_survive_renderer_teardown() {
        use objc2_metal::{MTLCommandBufferStatus, MTLCommandQueue, MTLCreateSystemDefaultDevice};
        let Some(device) = MTLCreateSystemDefaultDevice() else {
            return;
        };
        let queue = device.newCommandQueue().unwrap();
        let mut ring = Ring::default();
        let flags = ring.busy.clone();
        let mut pending = Vec::new();
        for i in 0..SLOTS {
            let commands = queue.commandBuffer().unwrap();
            // SAFETY: Ring, device and uncommitted commands live through each call.
            unsafe {
                assert!(thurm_ring_begin(&mut ring));
                // Clear-only frames hold a slot without allocating a quad buffer.
                if i != 0 {
                    assert!(!thurm_ring_buffer(&mut ring, &*device, 64).is_null());
                }
                thurm_ring_finish(&mut ring, &*commands);
            }
            pending.push(commands);
        }
        // SAFETY: Same exclusive owner. No command has completed yet.
        assert!(!unsafe { thurm_ring_begin(&mut ring) });
        drop(ring);
        for commands in pending.into_iter().rev() {
            let mask = flags.load(Ordering::Acquire);
            commands.commit();
            commands.waitUntilCompleted();
            assert_eq!(commands.status(), MTLCommandBufferStatus::Completed);
            assert_eq!(
                flags.load(Ordering::Acquire).count_ones(),
                mask.count_ones() - 1
            );
        }
        assert_eq!(flags.load(Ordering::Acquire), 0);
    }
}
