//! Single-slot, lock-free "latest frame" mailbox.
//!
//! The capture callback `put`s every new frame; the render loop `take`s the newest one.
//! If the renderer has not consumed the previous frame yet, it is dropped (released back
//! to the capture stack) immediately. There is never more than one frame waiting:
//! no queue, no smoothing buffer, no added latency.
use std::ptr::null_mut;
use std::sync::atomic::{AtomicPtr, AtomicU64, Ordering};

pub struct Mailbox<T> {
    slot: AtomicPtr<T>,
    published: AtomicU64,
    replaced: AtomicU64,
}

unsafe impl<T: Send> Send for Mailbox<T> {}
unsafe impl<T: Send> Sync for Mailbox<T> {}

impl<T> Default for Mailbox<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T> Mailbox<T> {
    pub const fn new() -> Self {
        Self { slot: AtomicPtr::new(null_mut()), published: AtomicU64::new(0), replaced: AtomicU64::new(0) }
    }

    /// Publish a new frame. Returns true if an unconsumed older frame was dropped.
    #[inline]
    pub fn put(&self, v: T) -> bool {
        let p = Box::into_raw(Box::new(v));
        let old = self.slot.swap(p, Ordering::AcqRel);
        self.published.fetch_add(1, Ordering::Relaxed);
        if old.is_null() {
            false
        } else {
            // SAFETY: `old` came from Box::into_raw in a previous put and was removed from the slot atomically.
            drop(unsafe { Box::from_raw(old) });
            self.replaced.fetch_add(1, Ordering::Relaxed);
            true
        }
    }

    /// Publish a new frame and hand back the unconsumed older frame (if any) so the caller can
    /// release it *after* waking the consumer (dropping a capture buffer may call into the driver).
    #[inline]
    pub fn put_returning(&self, v: T) -> Option<T> {
        let p = Box::into_raw(Box::new(v));
        let old = self.slot.swap(p, Ordering::AcqRel);
        self.published.fetch_add(1, Ordering::Relaxed);
        if old.is_null() {
            None
        } else {
            self.replaced.fetch_add(1, Ordering::Relaxed);
            // SAFETY: `old` came from Box::into_raw and was removed from the slot atomically.
            Some(*unsafe { Box::from_raw(old) })
        }
    }

    /// Take the newest frame, leaving the slot empty.
    #[inline]
    pub fn take(&self) -> Option<T> {
        let p = self.slot.swap(null_mut(), Ordering::AcqRel);
        if p.is_null() {
            None
        } else {
            // SAFETY: as above, exclusive ownership was transferred by the swap.
            Some(*unsafe { Box::from_raw(p) })
        }
    }

    #[inline]
    pub fn has_frame(&self) -> bool {
        !self.slot.load(Ordering::Acquire).is_null()
    }

    pub fn clear(&self) {
        drop(self.take());
    }

    /// Total frames ever published.
    pub fn published(&self) -> u64 {
        self.published.load(Ordering::Relaxed)
    }

    /// Frames that were overwritten before the renderer consumed them.
    pub fn replaced(&self) -> u64 {
        self.replaced.load(Ordering::Relaxed)
    }
}

impl<T> Drop for Mailbox<T> {
    fn drop(&mut self) {
        self.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn newest_wins() {
        let m = Mailbox::new();
        assert!(!m.put(1));
        assert!(m.put(2));
        assert_eq!(m.take(), Some(2));
        assert_eq!(m.take(), None);
        assert_eq!(m.replaced(), 1);
    }
}
