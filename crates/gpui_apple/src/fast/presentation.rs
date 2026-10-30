//! Fork patch: presented-frame timing. The renderer owns its receipt queue and
//! draining preserves its storage; the view's display link reports the host time
//! its tick targets.

use crate::{display_link::DisplayLinkFrames, metal_renderer::MetalRenderer};
use parking_lot::Mutex;

/// Fork patch: the most presented samples kept untaken; older ones are dropped first.
pub(crate) const PRESENTED_KEEP: usize = 256;

/// Fork patch: a drawable's `presentedTime` (CFTimeInterval seconds on the host clock,
/// `mach_absolute_time` scaled by its timebase; 0 for a dropped frame) in host-clock nanoseconds.
pub(crate) fn presented_host_ns(presented_secs: f64) -> u64 {
    if presented_secs.is_finite() && presented_secs > 0.0 {
        (presented_secs * 1e9).round() as u64
    } else {
        0
    }
}

/// Fork patch: queues one presented sample, keeping the newest `PRESENTED_KEEP`.
pub(crate) fn queue_presented(queue: &Mutex<Vec<(u64, u64)>>, sample: (u64, u64)) {
    let mut queue = queue.lock();
    if queue.len() >= PRESENTED_KEEP {
        let excess = queue.len() + 1 - PRESENTED_KEEP;
        queue.drain(..excess);
    }
    queue.push(sample);
}

impl DisplayLinkFrames {
    /// Fork patch: during a tick, when the frame it requests is expected on the
    /// display, in host-clock nanoseconds (`targetTimestamp` is `CACurrentMediaTime`,
    /// `mach_absolute_time` scaled to seconds).
    pub fn target_host_time_ns(&self) -> Option<u64> {
        let secs = self.link.link.targetTimestamp();
        (secs.is_finite() && secs > 0.0).then(|| (secs * 1e9).round() as u64)
    }
}

impl MetalRenderer {
    /// Fork patch: the output time `draw` has not consumed yet (tests only).
    #[cfg(test)]
    pub(crate) fn take_frame_output_host_time_ns(&mut self) -> Option<u64> {
        self.frame_output_host_time_ns.take()
    }

    /// Fork patch: appends receipts without giving away the callback queue's allocation.
    pub fn drain_presented(&self, output: &mut Vec<(u64, u64)>) {
        drain_queue(&mut self.presented.lock(), output);
    }
}

fn drain_queue(queue: &mut Vec<(u64, u64)>, output: &mut Vec<(u64, u64)>) {
    output.extend(queue.drain(..).inspect(|_| {
        #[cfg(test)]
        tests::MOVED.with(|n| n.set(n.get() + 1));
    }));
}

#[cfg(test)]
mod tests {
    use super::{PRESENTED_KEEP, drain_queue, presented_host_ns, queue_presented};
    use crate::metal_renderer::MetalRenderer;
    use gpui::Scene;
    use parking_lot::Mutex;
    use std::{
        alloc::{GlobalAlloc, Layout, System},
        cell::Cell,
    };
    use std::{mem, sync::Arc};

    thread_local! {
        static ALLOCATIONS: Cell<Option<usize>> = const { Cell::new(None) };
        pub(super) static MOVED: Cell<usize> = const { Cell::new(0) };
    }
    struct Allocator;
    #[global_allocator]
    static ALLOCATOR: Allocator = Allocator;

    // Fork patch: SAFETY: all allocation operations delegate unchanged to System.
    unsafe impl GlobalAlloc for Allocator {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            ALLOCATIONS.with(|n| n.set(n.get().map(|n| n + 1)));
            // Fork patch: SAFETY: the caller supplies a valid allocation layout.
            unsafe { System.alloc(layout) }
        }
        unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
            ALLOCATIONS.with(|n| n.set(n.get().map(|n| n + 1)));
            // Fork patch: SAFETY: the caller supplies a valid allocation layout.
            unsafe { System.alloc_zeroed(layout) }
        }
        unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
            ALLOCATIONS.with(|n| n.set(n.get().map(|n| n + 1)));
            // Fork patch: SAFETY: the caller supplies a valid allocation and new size.
            unsafe { System.realloc(ptr, layout, size) }
        }
        unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
            // Fork patch: SAFETY: the allocation and layout came from this allocator.
            unsafe { System.dealloc(ptr, layout) }
        }
    }

    fn cost(size: usize) -> usize {
        let mut queue = Vec::with_capacity(size);
        let mut output = Vec::with_capacity(size + 1);
        let queue_ptr = queue.as_ptr();
        let output_ptr = output.as_ptr();
        MOVED.with(|n| n.set(0));
        ALLOCATIONS.with(|n| n.set(Some(0)));
        for _ in 0..8 {
            queue.extend((0..size as u64).map(|i| (i, i + 1)));
            output.push((99, 100));
            drain_queue(&mut queue, &mut output);
            assert!(queue.is_empty());
            assert_eq!(queue.capacity(), size, "receipt queue lost its allocation");
            assert_eq!(queue.as_ptr(), queue_ptr);
            assert_eq!(output.as_ptr(), output_ptr);
            assert_eq!(output.len(), size + 1);
            assert_eq!(output[0], (99, 100));
            assert_eq!(output[1], (0, 1));
            assert_eq!(output[size], (size as u64 - 1, size as u64));
            output.clear();
        }
        drain_queue(&mut queue, &mut output);
        let allocations = ALLOCATIONS.with(|n| n.replace(None).unwrap());
        assert_eq!(
            allocations, 0,
            "warm queue and caller buffer must not allocate"
        );
        MOVED.with(Cell::get)
    }

    #[test]
    fn drain_keeps_capacity_and_scales_linearly_without_allocating() {
        let small = cost(64);
        let large = cost(256);
        assert_eq!(small, 8 * 64);
        assert_eq!(large, 4 * small);
    }

    #[test]
    fn presented_time_reads_as_host_ns_and_zero_as_dropped() {
        assert_eq!(presented_host_ns(1.5), 1_500_000_000);
        assert_eq!(presented_host_ns(12_345.000_000_25), 12_345_000_000_250);
        assert_eq!(presented_host_ns(0.0), 0);
        assert_eq!(presented_host_ns(-1.0), 0);
        assert_eq!(presented_host_ns(f64::NAN), 0);
    }

    #[test]
    fn the_queue_keeps_the_newest_samples_in_order() {
        let queue = Mutex::new(Vec::new());
        for i in 0..PRESENTED_KEEP as u64 + 10 {
            queue_presented(&queue, (i, i + 1));
        }
        let taken = mem::take(&mut *queue.lock());
        assert_eq!(taken.len(), PRESENTED_KEEP);
        assert_eq!(taken.first(), Some(&(10, 11)));
        assert_eq!(
            taken.last(),
            Some(&(PRESENTED_KEEP as u64 + 9, PRESENTED_KEEP as u64 + 10))
        );
    }

    #[test]
    fn an_output_time_is_taken_by_one_draw_only() {
        let Ok(mut renderer) = MetalRenderer::new_headless(Arc::default()) else {
            eprintln!("skip: no Metal device");
            return;
        };
        // Headless: the draw has no drawable to present, so nothing is queued either.
        renderer.set_frame_output_host_time_ns(Some(42));
        renderer.draw(&Scene::default());
        assert_eq!(renderer.take_frame_output_host_time_ns(), None);
        assert!(renderer.take_presented().is_empty());
    }
}
