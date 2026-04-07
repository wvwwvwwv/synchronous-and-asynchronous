use std::alloc::{GlobalAlloc, Layout, System};
use std::any::Any;
use std::panic::{UnwindSafe, catch_unwind};
use std::sync::Arc;
use std::sync::atomic::Ordering::{Acquire, Relaxed, Release};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64};
use std::thread::{self, ThreadId, sleep};
use std::time::Duration;

use saa::{Barrier, Lock};

use crate::SERIALIZER;

struct OOMAllocator;

unsafe impl GlobalAlloc for OOMAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // This does not work nicely in the release mode.
        panic_if(|| rand::random::<u32>().is_multiple_of(2 + PANIC_COUNT.load(Relaxed)));
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
}

fn thread_id() -> u64 {
    unsafe { std::mem::transmute::<ThreadId, u64>(thread::current().id()) }
}

#[global_allocator]
static GLOBAL: OOMAllocator = OOMAllocator;

static OOM_TEST: AtomicU64 = const { AtomicU64::new(0) };
static IN_PANIC: AtomicBool = const { AtomicBool::new(false) };
static PANIC_COUNT: AtomicU32 = const { AtomicU32::new(0) };

fn panic_if<F: FnOnce() -> bool>(f: F) {
    if OOM_TEST.load(Acquire) == thread_id() && !IN_PANIC.load(Acquire) {
        IN_PANIC.swap(true, Release);
        if f() {
            IN_PANIC.swap(true, Release);
            PANIC_COUNT.fetch_add(1, Release);
            panic!("Emulation failure");
        } else {
            IN_PANIC.swap(false, Release);
        }
    }
}

pub(crate) struct ExitGuard<F: FnOnce()> {
    drop_callback: Option<F>,
}

impl<F: FnOnce()> ExitGuard<F> {
    #[inline]
    const fn new(drop_callback: F) -> Self {
        Self {
            drop_callback: Some(drop_callback),
        }
    }
}

impl<F: FnOnce()> Drop for ExitGuard<F> {
    fn drop(&mut self) {
        if let Some(f) = self.drop_callback.take() {
            f();
        }
    }
}

fn test_oom<F: FnOnce() + Send + UnwindSafe>(f: F) -> Result<(), Box<dyn Any + Send>> {
    let result = catch_unwind(|| {
        OOM_TEST.swap(thread_id(), Release);
        let _guard = ExitGuard::new(|| {
            OOM_TEST.swap(0, Release);
        });
        f();
    });
    IN_PANIC.swap(false, Release);
    result
}

fn run_test<F: FnOnce(usize)>(f: F, repeat: usize) {
    PANIC_COUNT.swap(0, Release);
    f(repeat);
}

fn lock_sync(repeat: usize) {
    for _ in 0..repeat {
        let num_threads = 4;
        let barrier = Arc::new(Barrier::with_count(num_threads + 1));
        let lock = Arc::new(Lock::new());
        let mut threads = Vec::with_capacity(num_threads);
        for _ in 0..num_threads {
            let barrier_clone = barrier.clone();
            let lock_clone = lock.clone();
            threads.push(thread::spawn(move || {
                barrier_clone.wait_sync();
                assert!(lock_clone.lock_sync());
                sleep(Duration::from_micros(64));
                assert!(lock_clone.release_lock());
            }));
        }

        let _result: Result<(), Box<dyn Any + Send>> = test_oom(|| {
            barrier.wait_sync();
            assert!(lock.lock_sync());
            assert!(lock.release_lock());
        });

        for thread in threads {
            thread.join().unwrap();
        }
    }
}

#[cfg_attr(miri, ignore)]
#[test]
fn lock() {
    let _guard = SERIALIZER.lock().unwrap();
    let repeat = 64;
    run_test(lock_sync, repeat);
}
