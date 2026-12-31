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
/// The render thread owns the ring and borrows a live, fixed Metal device.
/// A returned buffer is borrowed until finish and must only be written before submission.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_ring_acquire(
    ring: *mut Ring,
    device: *const ProtocolObject<dyn MTLDevice>,
    length: usize,
    busy: *mut bool,
) -> *const Buffer {
    // SAFETY: All inputs are live for the call. Only this thread mutates slots.
    let (Some(ring), Some(device), Some(busy)) = (
        unsafe { ring.as_mut() },
        unsafe { device.as_ref() },
        unsafe { busy.as_mut() },
    ) else {
        return ptr::null();
    };
    *busy = false;
    let limit = device.maxBufferLength();
    if length == 0 || length > limit {
        return ptr::null();
    }
    let Some(i) = ring.reserve() else {
        *busy = true;
        return ptr::null();
    };
    if !ring.buffers[i]
        .as_ref()
        .is_some_and(|b| b.length() >= length)
    {
        let size = length.saturating_add(length / 2).max(65536).min(limit);
        let Some(buffer) =
            device.newBufferWithLength_options(size, MTLResourceOptions::StorageModeShared)
        else {
            ring.finish(None);
            return ptr::null();
        };
        ring.buffers[i] = Some(buffer);
    }
    ring.buffers[i]
        .as_deref()
        .map_or(ptr::null(), ptr::from_ref)
}

/// # Safety
/// Finish each successful acquire once. Supply the uncommitted command buffer
/// that reads this slot, or null only when abandoning the entire frame.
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
    fn queued_callbacks_survive_renderer_teardown() {
        use objc2_metal::{MTLCommandBufferStatus, MTLCommandQueue, MTLCreateSystemDefaultDevice};
        let Some(device) = MTLCreateSystemDefaultDevice() else {
            return;
        };
        let queue = device.newCommandQueue().unwrap();
        let mut ring = Ring::default();
        let flags = ring.busy.clone();
        let mut pending = Vec::new();
        let mut busy = false;
        for _ in 0..SLOTS {
            // SAFETY: The ring, device and output flag live through each call.
            let buffer = unsafe { thurm_ring_acquire(&mut ring, &*device, 64, &mut busy) };
            assert!(!buffer.is_null() && !busy);
            let commands = queue.commandBuffer().unwrap();
            ring.finish(Some(&commands));
            pending.push(commands);
        }
        // SAFETY: Same as above. No command has completed yet.
        assert!(unsafe { thurm_ring_acquire(&mut ring, &*device, 64, &mut busy) }.is_null());
        assert!(busy);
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
