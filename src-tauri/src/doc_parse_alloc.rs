// src-tauri/src/doc_parse_alloc.rs
//
// items.id=838 (decisions.id=927 point 6): the macOS memory limit of the
// parse-mode child. macOS does not enforce RLIMIT_AS, so the child caps its
// own heap: this allocator wraps the system allocator, and once armed it
// refuses any allocation that would take the bytes it has handed out past
// the cap. A refused allocation is Rust's allocation failure, which aborts
// the child (SIGABRT); the parent reads that as a failed parse.
//
// WHY THE CHILD AND NOT A PARENT POLL (handoff 25 task 169 decision, built on
// recommendation): a poll of the child's footprint from the parent sees the
// child only every few milliseconds, and the hostile fixtures of items.id=665
// grow by gigabytes a second, so it overshoots by whatever was allocated
// between two looks. This cap is exact and synchronous. Both parsers
// (pdf-extract with lopdf, docx-rust with zip's deflate) are Rust, and so are
// their decompressors (miniz_oxide, libbz2-rs-sys): every byte they allocate
// comes through here. A C library calling malloc directly would not, which is
// why a new C dependency of a parser must be checked against this note.
//
// THE CHILD CANNOT RUN WITHOUT IT. The parent passes the cap in argv; the
// child arms it before it reads one byte of stdin, and on macOS a parse-mode
// start without a cap exits EXIT_USAGE without reading the document
// (doc_parse::dispatch_parse_mode).
//
// IN THE APP. The wrapper is the global allocator of the macOS binary only.
// Disarmed, which the app always is, it costs one relaxed load per call and
// counts nothing. The arithmetic is platform-neutral and tested on Linux by
// calling the allocator directly.
//
// COMPILE-CHECKED for the Apple targets, never run on a Mac (items.id=700 and
// 701 verify).

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

/// The system allocator with an optional cap on live bytes.
pub struct CappedAllocator {
    armed: AtomicBool,
    cap: AtomicUsize,
    live: AtomicUsize,
}

impl CappedAllocator {
    pub const fn new() -> Self {
        Self {
            armed: AtomicBool::new(false),
            cap: AtomicUsize::new(0),
            live: AtomicUsize::new(0),
        }
    }

    /// Starts counting from zero and refusing past `cap_bytes`. Once armed it
    /// stays armed: a parse-mode child never disarms, and nothing else arms.
    pub fn arm(&self, cap_bytes: usize) {
        self.live.store(0, Ordering::SeqCst);
        self.cap.store(cap_bytes, Ordering::SeqCst);
        self.armed.store(true, Ordering::SeqCst);
    }

    pub fn is_armed(&self) -> bool {
        self.armed.load(Ordering::Relaxed)
    }

    /// Bytes handed out since arming and not yet freed (blocks freed that were
    /// handed out before arming count as zero, never as a negative).
    pub fn live_bytes(&self) -> usize {
        self.live.load(Ordering::Relaxed)
    }

    /// Reserve `size` bytes, or refuse.
    fn reserve(&self, size: usize) -> bool {
        if !self.is_armed() {
            return true;
        }
        let cap = self.cap.load(Ordering::Relaxed);
        self.live
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |live| {
                live.checked_add(size).filter(|total| *total <= cap)
            })
            .is_ok()
    }

    fn release(&self, size: usize) {
        if !self.is_armed() {
            return;
        }
        let _ = self
            .live
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |live| {
                Some(live.saturating_sub(size))
            });
    }
}

impl Default for CappedAllocator {
    fn default() -> Self {
        Self::new()
    }
}

// SAFETY: every call is passed to System unchanged, or refused with a null
// pointer before System is asked, which GlobalAlloc allows.
unsafe impl GlobalAlloc for CappedAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if !self.reserve(layout.size()) {
            return std::ptr::null_mut();
        }
        // SAFETY: the caller's contract, passed on.
        let p = unsafe { System.alloc(layout) };
        if p.is_null() {
            self.release(layout.size());
        }
        p
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        if !self.reserve(layout.size()) {
            return std::ptr::null_mut();
        }
        // SAFETY: the caller's contract, passed on.
        let p = unsafe { System.alloc_zeroed(layout) };
        if p.is_null() {
            self.release(layout.size());
        }
        p
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: the caller's contract, passed on.
        unsafe { System.dealloc(ptr, layout) };
        self.release(layout.size());
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let old = layout.size();
        if new_size > old && !self.reserve(new_size - old) {
            return std::ptr::null_mut();
        }
        // SAFETY: the caller's contract, passed on.
        let p = unsafe { System.realloc(ptr, layout, new_size) };
        if p.is_null() {
            if new_size > old {
                self.release(new_size - old);
            }
        } else if new_size < old {
            self.release(old - new_size);
        }
        p
    }
}

/// The macOS binary's allocator.
#[cfg(target_os = "macos")]
#[global_allocator]
pub static ALLOCATOR: CappedAllocator = CappedAllocator::new();

#[cfg(test)]
mod tests {
    use super::*;

    const MIB: usize = 1024 * 1024;

    fn layout(size: usize) -> Layout {
        Layout::from_size_align(size, 8).unwrap()
    }

    #[test]
    fn disarmed_it_counts_nothing_and_refuses_nothing() {
        let a = CappedAllocator::new();
        unsafe {
            let p = a.alloc(layout(4 * MIB));
            assert!(!p.is_null());
            assert_eq!(a.live_bytes(), 0);
            a.dealloc(p, layout(4 * MIB));
        }
        assert!(!a.is_armed());
    }

    #[test]
    fn armed_it_refuses_past_the_cap_and_frees_make_room() {
        let a = CappedAllocator::new();
        a.arm(10 * MIB);
        unsafe {
            let p = a.alloc(layout(6 * MIB));
            assert!(!p.is_null());
            assert_eq!(a.live_bytes(), 6 * MIB);
            assert!(a.alloc(layout(5 * MIB)).is_null(), "6 + 5 > 10");
            assert_eq!(a.live_bytes(), 6 * MIB, "a refusal reserves nothing");
            let q = a.alloc_zeroed(layout(4 * MIB));
            assert!(!q.is_null(), "6 + 4 = 10 is allowed");
            assert_eq!(*q, 0);
            a.dealloc(p, layout(6 * MIB));
            assert_eq!(a.live_bytes(), 4 * MIB);
            let r = a.alloc(layout(6 * MIB));
            assert!(!r.is_null());
            a.dealloc(q, layout(4 * MIB));
            a.dealloc(r, layout(6 * MIB));
        }
        assert_eq!(a.live_bytes(), 0);
    }

    #[test]
    fn realloc_is_counted_both_ways() {
        let a = CappedAllocator::new();
        a.arm(8 * MIB);
        unsafe {
            let p = a.alloc(layout(MIB));
            let p = a.realloc(p, layout(MIB), 6 * MIB);
            assert!(!p.is_null());
            assert_eq!(a.live_bytes(), 6 * MIB);
            assert!(
                a.realloc(p, layout(6 * MIB), 9 * MIB).is_null(),
                "growth past the cap is refused and the old block stays valid"
            );
            assert_eq!(a.live_bytes(), 6 * MIB);
            let p = a.realloc(p, layout(6 * MIB), 2 * MIB);
            assert!(!p.is_null());
            assert_eq!(a.live_bytes(), 2 * MIB);
            a.dealloc(p, layout(2 * MIB));
        }
        assert_eq!(a.live_bytes(), 0);
    }

    #[test]
    fn a_block_from_before_arming_never_makes_the_count_negative() {
        let a = CappedAllocator::new();
        unsafe {
            let early = a.alloc(layout(3 * MIB));
            a.arm(4 * MIB);
            a.dealloc(early, layout(3 * MIB));
            assert_eq!(a.live_bytes(), 0, "saturates at zero");
            assert!(a.alloc(layout(5 * MIB)).is_null(), "the cap still holds");
        }
    }

    #[test]
    fn a_size_that_would_overflow_the_count_is_refused() {
        let a = CappedAllocator::new();
        a.arm(usize::MAX);
        unsafe {
            let p = a.alloc(layout(MIB));
            assert!(!p.is_null());
            // live + size overflows usize: refused without asking System.
            assert!(!a.reserve(usize::MAX));
            a.dealloc(p, layout(MIB));
        }
    }

    #[test]
    fn many_threads_never_take_it_past_the_cap() {
        let a = std::sync::Arc::new(CappedAllocator::new());
        a.arm(64 * MIB);
        let handles: Vec<_> = (0..8)
            .map(|_| {
                let a = a.clone();
                std::thread::spawn(move || {
                    let mut held = Vec::new();
                    for _ in 0..32 {
                        let p = unsafe { a.alloc(layout(MIB)) };
                        if !p.is_null() {
                            held.push(p);
                        }
                        assert!(a.live_bytes() <= 64 * MIB);
                    }
                    held.len()
                })
            })
            .collect();
        let granted: usize = handles.into_iter().map(|h| h.join().unwrap()).sum();
        assert_eq!(granted, 64, "exactly the cap was handed out");
    }
}
