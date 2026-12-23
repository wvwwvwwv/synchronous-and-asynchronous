//! Wait queue implementation.

#[cfg(not(feature = "loom"))]
use std::cell::Cell;
use std::cell::UnsafeCell;
use std::future::Future;
#[cfg(not(feature = "loom"))]
use std::hint::spin_loop;
use std::marker::PhantomPinned;
use std::mem::{align_of, forget};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::pin::{Pin, pin};
use std::ptr::{from_ref, null, null_mut};
use std::sync::atomic::Ordering::{AcqRel, Acquire, Relaxed, Release};
#[cfg(not(feature = "loom"))]
use std::sync::atomic::{AtomicPtr, AtomicU16, AtomicUsize};
use std::task::{Context, Poll, Waker};
#[cfg(not(feature = "loom"))]
use std::thread::{Thread, current, park, yield_now};
use std::time::{Duration, Instant};

#[cfg(feature = "loom")]
use loom::cell::Cell;
#[cfg(feature = "loom")]
use loom::hint::spin_loop;
#[cfg(feature = "loom")]
use loom::sync::atomic::{AtomicPtr, AtomicU16, AtomicUsize};
#[cfg(feature = "loom")]
use loom::thread::{Thread, current, park, yield_now};

use crate::opcode::Opcode;
use crate::sync_primitive::SyncPrimitive;

/// Fair and heap-free intrusive wait queue for locking primitives in this crate.
///
/// [`WaitQueue`] itself forms an intrusive linked list of entries where entries are pushed at the
/// tail and popped from the head.
#[derive(Default)]
#[repr(align(8))]
pub(crate) struct WaitQueue {
    /// Wait queue entry raw data.
    ///
    /// The raw data is used to instantiate an anchor of the wait queue entry at an address aligned
    /// to [`VIRTUAL_ALIGNMENT`](Self::VIRTUAL_ALIGNMENT). The anchor contains an offset value that
    /// enables other threads to locate the [`WaitQueue`] and its [`Entry`].
    ///
    /// An [`Entry`] is instantiated in either the first or second half of the raw data area, and
    /// the half used is determined by the offset value in the anchor: the one that does not
    /// overlap with the anchor.
    #[cfg(not(feature = "loom"))]
    raw_data: UnsafeCell<[u64; 16]>,
    #[cfg(feature = "loom")] // Loom types are larger than those in the standard library.
    raw_data: UnsafeCell<[[u64; 16]; 32]>,
    /// The [`WaitQueue`] cannot be unpinned since it forms an intrusive linked list.
    _pinned: PhantomPinned,
}

/// Wait queue entry.
#[repr(align(8))]
pub(crate) struct Entry {
    /// Points to the entry anchor that precedes this entry.
    next_entry_anchor_ptr: AtomicPtr<u64>,
    /// Points to the entry that follows this entry or the head of the wait queue.
    ///
    /// If the latter, implying that the entry has no previous entry, [`Self::HEAD_PTR`] is set to
    /// the pointer. The same applies to a pointer to the [`Completion`] of a detached entry.
    prev_entry_ptr: AtomicPtr<Self>,
    /// Operation type.
    opcode: Opcode,
    /// Operation state.
    state: AtomicU16,
    /// Indicates that the wait queue entry can be polled.
    ///
    /// If the flag is set, the `drop` method will automatically release unintentionally acquired
    /// resources.
    pollable: std::sync::atomic::AtomicBool, // `Loom` is too slow when it is added to modeling.
    /// Monitors the result.
    monitor: Monitor,
    /// Context cleanup function when the [`WaitQueue`] is dropped.
    drop_callback: fn(*const Self),
    /// Address of the corresponding synchronization primitive.
    addr: AtomicPtr<()>,
    /// Offset of the entry within the wait queue.
    offset: u16,
}

/// A stack-allocated completion cursor for a detached list of [`WaitQueue`] entries.
///
/// Cancellation borrows a [`Completion`] through an entry and can finish the remaining list. Its
/// cursor advances before an entry is finalized; thus, helpers never revisit an entry that its
/// owner may already have acknowledged.
pub(crate) struct Completion {
    /// First entry that has yet to be finalized, accessed only while the cursor lock is held.
    cursor: Cell<*mut Entry>,
    /// Cursor lock and the number of outstanding helpers.
    lock: AtomicUsize,
    /// Result for every entry in the list.
    result: u8,
    /// [`Completion`] must not move after preparation.
    _pinned: PhantomPinned,
}

/// Monitors a result.
enum Monitor {
    /// Monitors asynchronously.
    Async(UnsafeCell<Option<Waker>>),
    /// Monitors synchronously.
    Sync(UnsafeCell<Option<Thread>>),
}

/// Notifies a result.
enum Notification {
    /// [`Monitor`] was not installed.
    None,
    /// Notifies of a result through a [`Waker`].
    Async(Waker),
    /// Notifies of a result through a [`Thread`].
    Sync(Thread),
}

/// Static assertions.
const _WAIT_QUEUE_ALIGN_ASSERT: () = assert!(align_of::<WaitQueue>() == 8);
const _ENTRY_ALIGN_ASSERT: () = assert!(align_of::<Entry>() == 8);
const _ENTRY_SIZE_ASSERT: () = assert!(size_of::<Entry>() <= WaitQueue::VIRTUAL_ALIGNMENT / 2);
const _COMPLETION_ALIGN_ASSERT: () = assert!(align_of::<Completion>() > Entry::HEAD_PTR);

impl WaitQueue {
    /// Virtual alignment of the wait queue.
    #[cfg(not(feature = "loom"))]
    pub(crate) const VIRTUAL_ALIGNMENT: usize = 128;
    #[cfg(feature = "loom")]
    pub(crate) const VIRTUAL_ALIGNMENT: usize = 4096;

    /// Indicates that the wait queue is being processed by a thread.
    #[cfg(not(feature = "loom"))]
    pub(crate) const LOCKED_FLAG: usize = Self::VIRTUAL_ALIGNMENT >> 1;
    #[cfg(feature = "loom")]
    pub(crate) const LOCKED_FLAG: usize = 64;

    /// Mask to extract additional information from the [`WaitQueue`] memory address.
    pub(crate) const DATA_MASK: usize = Self::LOCKED_FLAG - 1;

    /// Mask to extract the memory address part from a `usize` value.
    pub(crate) const ADDR_MASK: usize = !(Self::LOCKED_FLAG | Self::DATA_MASK);

    /// Constructs a new [`Entry`] in the [`WaitQueue`].
    pub(crate) fn construct<S: SyncPrimitive>(
        self: Pin<&Self>,
        sync_primitive: &S,
        opcode: Opcode,
        is_sync: bool,
    ) {
        let (anchor_ptr, offset) = self.anchor_ptr();
        let had_entry = unsafe {
            // `0` represents the initial state; therefore, take the complement of the offset.
            if *anchor_ptr == 0 {
                *anchor_ptr.cast_mut() = u64::MAX - u64::try_from(offset).unwrap_or(0);
                false
            } else {
                debug_assert_eq!(*anchor_ptr, u64::MAX - u64::try_from(offset).unwrap_or(0));
                true
            }
        };
        let entry_ptr = Self::to_entry_ptr(anchor_ptr).cast_mut();
        let monitor = if is_sync {
            Monitor::Sync(UnsafeCell::new(None))
        } else {
            Monitor::Async(UnsafeCell::new(None))
        };
        unsafe {
            if had_entry {
                debug_assert_eq!((*entry_ptr).state.load(Relaxed), 0);
                debug_assert!(!(*entry_ptr).pollable.load(Relaxed));
                (*entry_ptr).prev_entry_ptr.store(null_mut(), Relaxed);
                (*entry_ptr).opcode = opcode;
                (*entry_ptr).monitor.clear_waker();
                (*entry_ptr).monitor = monitor;
                (*entry_ptr)
                    .addr
                    .store(from_ref(sync_primitive).cast::<()>().cast_mut(), Release);
            } else {
                let entry = Entry {
                    next_entry_anchor_ptr: AtomicPtr::new(null_mut()),
                    prev_entry_ptr: AtomicPtr::new(null_mut()),
                    opcode,
                    state: AtomicU16::new(0),
                    pollable: std::sync::atomic::AtomicBool::new(false),
                    monitor,
                    drop_callback: S::drop_wait_queue_entry,
                    addr: AtomicPtr::new(from_ref(sync_primitive).cast::<()>().cast_mut()),
                    offset: u16::try_from(entry_ptr.addr() - self.raw_data.get().addr())
                        .unwrap_or(0),
                };
                entry_ptr.write(entry);
            }
        }
    }

    /// Checks whether the wait queue entry can be polled.
    #[inline]
    pub(crate) fn is_pollable(&self) -> bool {
        let entry_ptr = Self::to_entry_ptr(self.anchor_ptr().0);
        if entry_ptr.is_null() {
            false
        } else {
            Entry::entry_ref(entry_ptr).pollable.load(Acquire)
        }
    }

    /// Gets a pinned reference from `self`.
    #[inline]
    pub(crate) const fn pin(&self) -> Pin<&WaitQueue> {
        unsafe { Pin::new_unchecked(self) }
    }

    /// Gets a pinned reference from a pointer.
    #[inline]
    pub(crate) const fn pin_ptr<'l>(wait_queue_ptr: *const WaitQueue) -> Pin<&'l WaitQueue> {
        unsafe { Pin::new_unchecked(&*wait_queue_ptr) }
    }

    /// Returns a pointer to the entry.
    #[inline]
    pub(crate) fn entry_ptr(&self) -> *const Entry {
        Self::to_entry_ptr(self.anchor_ptr().0)
    }

    /// Returns the entry pointer derived from the anchor pointer.
    #[inline]
    pub(crate) fn to_entry_ptr(anchor_ptr: *const u64) -> *const Entry {
        let anchor_val = unsafe { if anchor_ptr.is_null() { 0 } else { *anchor_ptr } };
        if anchor_val == 0 {
            // No entry exists.
            return null();
        }
        anchor_ptr
            .map_addr(|addr| {
                debug_assert_eq!(addr % Self::VIRTUAL_ALIGNMENT, 0);

                let offset = usize::try_from(u64::MAX - anchor_val).unwrap_or(0);
                let start_addr = addr - offset;
                debug_assert_eq!(start_addr % 8, 0);

                if offset < Self::VIRTUAL_ALIGNMENT / 2 {
                    // The anchor is in the first half, so the entry is in the second half.
                    start_addr + Self::VIRTUAL_ALIGNMENT / 2
                } else {
                    // The anchor is in the second half, so the entry is in the first half.
                    start_addr
                }
            })
            .cast::<Entry>()
    }

    /// Converts a synchronization primitive state into an anchor pointer.
    #[inline]
    pub(crate) fn to_anchor_ptr(state: *mut ()) -> *const u64 {
        state.map_addr(|addr| addr & Self::ADDR_MASK).cast::<u64>()
    }

    /// Returns the anchor pointer that is used to locate the wait queue entry.
    #[inline]
    pub(crate) fn anchor_ptr(&self) -> (*const u64, usize) {
        let start_addr = self.raw_data.get();
        let mut offset = 0;
        let anchor_ptr = start_addr
            .map_addr(|addr| {
                let anchor_addr = if addr % Self::VIRTUAL_ALIGNMENT == 0 {
                    // Perfectly aligned, so the anchor is at the start address, and the entry is at
                    // offset `Self::VIRTUAL_ALIGNMENT / 2`.
                    //
                    // Without Loom: `128: start/anchor | 192: entry`.
                    addr
                } else {
                    // If the address is not perfectly aligned, we need to round up to the next
                    // multiple of `Self::VIRTUAL_ALIGNMENT`.
                    //
                    // `32: start/entry | 128: anchor`.
                    // `64: start/entry | 128: anchor`.
                    // `96: start | 128: anchor | 160: entry`.
                    addr + Self::VIRTUAL_ALIGNMENT - (addr % Self::VIRTUAL_ALIGNMENT)
                };
                debug_assert_eq!(addr % 8, 0);
                debug_assert_eq!(anchor_addr % Self::VIRTUAL_ALIGNMENT, 0);
                debug_assert!(anchor_addr - addr < Self::VIRTUAL_ALIGNMENT);
                offset = anchor_addr - addr;
                anchor_addr
            })
            .cast::<u64>();
        (anchor_ptr, offset)
    }

    /// Spins for up to 32us synchronously or 1us asynchronously until the condition is met.
    #[cold]
    #[inline(never)]
    pub(crate) fn spin_until<R, P: FnMut() -> R, C: FnMut(&R) -> bool>(
        pred: P,
        check: C,
        is_sync: bool,
    ) -> R {
        Self::spin_until_for(
            pred,
            check,
            Duration::from_micros(if is_sync { 32 } else { 1 }),
            2048,
            32,
        )
    }

    /// Waits until the condition is met.
    #[inline]
    pub(crate) fn wait_until<R, P: FnMut() -> R, C: FnMut(&R) -> bool>(
        mut pred: P,
        mut check: C,
    ) -> R {
        loop {
            let result = pred();
            if check(&result) {
                return result;
            }
            if !cfg!(feature = "loom") {
                let mut ready = false;
                let result = Self::spin_until_for(
                    &mut pred,
                    |result| {
                        ready = check(result);
                        ready
                    },
                    Duration::from_micros(1),
                    16,
                    16,
                );
                if ready {
                    return result;
                }
            }
            yield_now();
        }
    }

    /// Spins with a bounded backoff.
    #[inline]
    fn spin_until_for<R, P: FnMut() -> R, C: FnMut(&R) -> bool>(
        mut pred: P,
        mut check: C,
        duration: Duration,
        max_spin_count: usize,
        timer_start_count: usize,
    ) -> R {
        let mut spin_count = 2;
        let mut timer_start: Option<Instant> = None;
        loop {
            for _ in 0..spin_count {
                spin_loop();
            }
            let result = pred();
            if cfg!(feature = "loom")
                || check(&result)
                || timer_start.as_ref().is_some_and(|t| t.elapsed() > duration)
            {
                return result;
            }
            spin_count = (spin_count * 2).min(max_spin_count);
            if spin_count == timer_start_count && timer_start.is_none() {
                // At the timer start count: do not restart the timer in later batches.
                timer_start = Some(Instant::now());
            }
        }
    }
}

impl Drop for WaitQueue {
    #[inline]
    fn drop(&mut self) {
        let anchor_ptr = self.anchor_ptr().0;
        let entry_ptr = Self::to_entry_ptr(anchor_ptr).cast_mut();
        if entry_ptr.is_null() {
            return;
        }

        unsafe {
            // The wait queue entry is pollable and the result is not consumed.
            //
            // The wait queue entry owner may acquire the resource or has already acquired it without
            // knowing it; therefore, the resource needs to be released.
            if (*entry_ptr).pollable.load(Acquire) {
                ((*entry_ptr).drop_callback)(entry_ptr);
                (*entry_ptr).pollable.store(false, Release);
            }
            (*entry_ptr).monitor.clear_waker();
            entry_ptr.drop_in_place();
        }
    }
}

impl Future for Pin<&'_ WaitQueue> {
    type Output = u8;

    #[inline(never)] // The amount of code in the caller affects performance.
    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        Entry::entry_ref(self.entry_ptr()).poll_result_async(cx)
    }
}

unsafe impl Send for WaitQueue {}
unsafe impl Sync for WaitQueue {}

impl Entry {
    /// Returned when a method is called in the wrong mode.
    pub(crate) const ERROR_WRONG_MODE: u8 = u8::MAX;

    /// Indicates that a result is set.
    const RESULT_SET: u16 = 1_u16 << u8::BITS;

    /// Indicates that a waker is set.
    const WAKER_SET: u16 = 1_u16 << (u8::BITS + 1);

    /// Indicates that a result is finalized.
    const RESULT_FINALIZED: u16 = 1_u16 << (u8::BITS + 2);

    /// Indicates that `prev_entry_ptr` points to a pinned [`Completion`].
    const COMPLETION_SET: u16 = 1_u16 << (u8::BITS + 3);

    /// Indicates that a [`Completion`] is borrowed for cooperative [`Entry`] list processing.
    const COMPLETION_BORROWED: u16 = 1_u16 << (u8::BITS + 4);

    /// Indicates that the `prev_entry_ptr` field points to the head of the wait queue, or to a
    /// [`Completion`] if the entry is detached.
    const HEAD_PTR: usize = 1;

    /// Returns a reference to the [`Entry`].
    #[inline]
    pub(crate) const fn entry_ref<'e>(entry_ptr: *const Entry) -> &'e Entry {
        unsafe { &(*entry_ptr) }
    }

    /// Indicates whether the entry is monitored synchronously.
    #[inline]
    pub(crate) const fn is_sync(&self) -> bool {
        matches!(&self.monitor, Monitor::Sync(_))
    }

    /// Returns the operation code.
    #[inline]
    pub(crate) const fn opcode(&self) -> Opcode {
        self.opcode
    }

    /// Returns the corresponding synchronization primitive reference.
    #[inline]
    pub(crate) fn sync_primitive_ref<S: SyncPrimitive>(&self) -> &S {
        unsafe { self.addr.load(Acquire).cast::<S>().as_ref().unwrap() }
    }

    /// Returns a pointer to the [`WaitQueue`] derived from the entry pointer.
    #[inline]
    pub(crate) fn to_wait_queue_ptr(entry_ptr: *const Self) -> *const WaitQueue {
        entry_ptr
            .map_addr(|addr| addr - usize::from(Self::entry_ref(entry_ptr).offset))
            .cast::<WaitQueue>()
    }

    /// Gets a pointer to the next entry anchor.
    ///
    /// The next entry is the one that precedes this entry.
    #[inline]
    pub(crate) fn next_entry_anchor_ptr(&self) -> *const u64 {
        self.next_entry_anchor_ptr.load(Acquire)
    }

    /// Gets a pointer to the next entry.
    ///
    /// The next entry is the one that precedes this entry.
    #[inline]
    pub(crate) fn next_entry_ptr(&self) -> *const Self {
        WaitQueue::to_entry_ptr(self.next_entry_anchor_ptr.load(Acquire))
    }

    /// Gets a pointer to the previous entry.
    #[inline]
    pub(crate) fn prev_entry_ptr(&self) -> *const Self {
        let prev_entry_ptr = self.prev_entry_ptr.load(Acquire);
        if prev_entry_ptr.addr() & Self::HEAD_PTR == 0 {
            prev_entry_ptr
        } else {
            null()
        }
    }

    /// Updates the next entry anchor pointer.
    #[inline]
    pub(crate) fn update_next_entry_anchor_ptr(&self, next_entry_anchor_ptr: *const u64) {
        debug_assert_eq!(
            next_entry_anchor_ptr as usize % WaitQueue::VIRTUAL_ALIGNMENT,
            0
        );
        self.next_entry_anchor_ptr
            .store(next_entry_anchor_ptr.cast_mut(), Release);
    }

    /// Updates the previous entry pointer.
    #[inline]
    pub(crate) fn update_prev_entry_ptr(&self, prev_entry_ptr: *const Self) {
        self.prev_entry_ptr
            .store(prev_entry_ptr.cast_mut(), Release);
    }

    /// Sets the head entry pointer of the wait queue.
    #[inline]
    pub(crate) fn set_head_ptr(&self, head_entry_ptr: *const Self) {
        debug_assert!(self.prev_entry_ptr.load(Relaxed).is_null());
        debug_assert_eq!(head_entry_ptr.addr() & Self::HEAD_PTR, 0);

        self.prev_entry_ptr.store(
            head_entry_ptr
                .cast_mut()
                .map_addr(|addr| addr | Self::HEAD_PTR),
            Release,
        );
    }

    /// Unsets the head entry pointer and returns it.
    #[inline]
    pub(crate) fn unset_head_ptr(&self) -> *const Self {
        let head_entry_ptr = Self::to_head_ptr(self.prev_entry_ptr.load(Acquire));
        if !head_entry_ptr.is_null() {
            self.prev_entry_ptr.store(null_mut(), Release);
        }
        head_entry_ptr
    }

    /// Detaches the head of the wait queue, and returns the new head.
    #[inline]
    pub(crate) fn unlink_head(head_entry_ptr: *const Self) -> *const Self {
        let prev_entry_ptr = Self::entry_ref(head_entry_ptr).prev_entry_ptr();
        debug_assert!(!prev_entry_ptr.is_null());

        Self::entry_ref(prev_entry_ptr).update_next_entry_anchor_ptr(null());
        prev_entry_ptr
    }

    /// Unlinks an entry that is linked to both its previous and next entries.
    ///
    /// Returns `false` if the entry is the head, has not been linked yet, or is no longer in the
    /// wait queue: a detached entry never has both a previous and a next entry. The wait queue must
    /// be locked, and the entry must not be a barrier entry since those are detached while linked.
    #[inline]
    pub(crate) fn unlink(entry_ptr: *const Self) -> bool {
        let entry = Self::entry_ref(entry_ptr);
        // The next entry must be read first: a detached entry can be linked to a next entry again,
        // but only after its previous entry has been cleared.
        let next_entry_anchor_ptr = entry.next_entry_anchor_ptr();
        if next_entry_anchor_ptr.is_null() {
            return false;
        }
        let prev_entry_ptr = entry.prev_entry_ptr();
        if prev_entry_ptr.is_null() {
            return false;
        }

        let next_entry_ptr = WaitQueue::to_entry_ptr(next_entry_anchor_ptr);
        debug_assert_eq!(Self::entry_ref(prev_entry_ptr).next_entry_ptr(), entry_ptr);
        debug_assert_eq!(Self::entry_ref(next_entry_ptr).prev_entry_ptr(), entry_ptr);
        Self::entry_ref(prev_entry_ptr).update_next_entry_anchor_ptr(next_entry_anchor_ptr);
        Self::entry_ref(next_entry_ptr).update_prev_entry_ptr(prev_entry_ptr);
        true
    }

    /// Sets a pointer to the previous entry and returns any cached head pointer.
    #[inline]
    pub(crate) fn set_prev_ptr(entry_ptr: *const Self, next_entry_ptr: *const Self) -> *const Self {
        let next_entry = Self::entry_ref(next_entry_ptr);
        let head_entry_ptr = Self::to_head_ptr(next_entry.prev_entry_ptr.load(Acquire));
        next_entry.update_prev_entry_ptr(entry_ptr);
        head_entry_ptr
    }

    /// Sets a pointer to the previous entry on each entry by forward-iterating over entries.
    pub(crate) fn iter_set_prev_ptr(tail_entry_ptr: *const Self) {
        let mut entry_ptr = tail_entry_ptr;
        while !entry_ptr.is_null() {
            entry_ptr = {
                let next_entry_ptr = Self::entry_ref(entry_ptr).next_entry_ptr();
                if !next_entry_ptr.is_null() {
                    let next_entry = Self::entry_ref(next_entry_ptr);
                    if next_entry.prev_entry_ptr().is_null() {
                        // The head is known, so no entry can cache it.
                        debug_assert_eq!(next_entry.prev_entry_ptr.load(Relaxed), null_mut());
                        next_entry.update_prev_entry_ptr(entry_ptr);
                    } else {
                        debug_assert_eq!(next_entry.prev_entry_ptr(), entry_ptr);
                        return;
                    }
                }
                next_entry_ptr
            };
        }
    }

    /// Sets a pointer to the previous entry on each entry by forward-iterating over entries, and
    /// returns the head of the wait queue.
    ///
    /// Iteration stops at the entry pointing to a head entry; therefore, only entries that have
    /// been pushed since the head was cached are visited.
    #[inline]
    pub(crate) fn iter_set_prev_ptr_find_head(tail_entry_ptr: *const Self) -> *const Self {
        let mut entry_ptr = tail_entry_ptr;
        let mut head_entry_ptr = Self::entry_ref(entry_ptr).unset_head_ptr();
        while head_entry_ptr.is_null() {
            let next_entry_ptr = Self::entry_ref(entry_ptr).next_entry_ptr();
            if next_entry_ptr.is_null() {
                return entry_ptr;
            }
            head_entry_ptr = Self::set_prev_ptr(entry_ptr, next_entry_ptr);
            entry_ptr = next_entry_ptr;
        }
        head_entry_ptr
    }

    /// Forward-iterates over entries, calling the supplied closure for each entry.
    ///
    /// Stops iteration if the closure returns `true`.
    #[inline]
    pub(crate) fn iter_forward<F: FnMut(*const Self, *const Self) -> bool>(
        tail_entry_ptr: *const Self,
        mut f: F,
    ) {
        let mut entry_ptr = tail_entry_ptr;
        while !entry_ptr.is_null() {
            entry_ptr = {
                let next_entry_ptr = Self::entry_ref(entry_ptr).next_entry_ptr();

                // The closure may finalize the entry, so do not access it afterwards.
                if f(entry_ptr, next_entry_ptr) {
                    return;
                }
                next_entry_ptr
            };
        }
    }

    /// Backward-iterates over entries, calling the supplied closure for each entry.
    ///
    /// Stops iteration if the closure returns `true`.
    pub(crate) fn iter_backward<F: FnMut(*const Self, *const Self) -> bool>(
        head_entry_ptr: *const Self,
        mut f: F,
    ) {
        let mut entry_ptr = head_entry_ptr;
        while !entry_ptr.is_null() {
            entry_ptr = {
                let prev_entry_ptr = Self::entry_ref(entry_ptr).prev_entry_ptr();
                if f(entry_ptr, prev_entry_ptr) {
                    return;
                }
                prev_entry_ptr
            };
        }
    }

    /// Finalizes synchronous entries and returns the remaining asynchronous list and total count.
    pub(crate) fn complete_sync(head: *const Self, result: u8) -> (*const Self, usize) {
        let (mut async_head, mut async_tail): (*const Self, *const Self) = (null(), null());
        let mut skipped_sync = false;
        let mut count = 0;
        Self::iter_forward(head, |entry_ptr, _| {
            count += 1;
            let entry = Self::entry_ref(entry_ptr);
            if entry.is_sync() {
                Self::set_result(entry_ptr, result);
                skipped_sync = true;
            } else {
                if async_tail.is_null() {
                    async_head = entry_ptr;
                } else if skipped_sync {
                    let anchor = unsafe { (*Self::to_wait_queue_ptr(entry_ptr)).anchor_ptr().0 };
                    Self::entry_ref(async_tail).update_next_entry_anchor_ptr(anchor);
                }
                async_tail = entry_ptr;
                skipped_sync = false;
            }
            false
        });
        if !async_tail.is_null() && skipped_sync {
            Self::entry_ref(async_tail).update_next_entry_anchor_ptr(null());
        }
        (async_head, count)
    }

    /// Finalizes asynchronous entries.
    pub(crate) fn complete_async(head: *const Self, result: u8) {
        if head.is_null() {
            return;
        }
        if Self::entry_ref(head).next_entry_ptr().is_null() {
            // Directly set the result for the singleton entry.
            Self::set_result(head, result);
        } else {
            let completion = pin!(Completion::new(result));
            completion.as_ref().prepare(head);
            completion.as_ref().finish();
        }
    }

    /// Sets the result for a single entry and then notifies its monitor.
    #[inline]
    pub(crate) fn set_result(entry_ptr: *const Self, result: u8) {
        Self::finalize_result(entry_ptr, result).notify();
    }

    /// Helps complete processing of a detached [`Entry`] list.
    pub(crate) fn help_completion(&self) {
        struct CompletionBorrow<'a>(&'a Completion);

        impl Drop for CompletionBorrow<'_> {
            #[inline]
            fn drop(&mut self) {
                self.0.lock.fetch_sub(2, Release);
            }
        }

        let mut state = self.state.load(Acquire);
        loop {
            if state & Self::COMPLETION_SET == 0
                || state & (Self::RESULT_SET | Self::COMPLETION_BORROWED) != 0
            {
                return;
            }
            match self.state.compare_exchange(
                state,
                state | Self::COMPLETION_BORROWED,
                AcqRel,
                Acquire,
            ) {
                Ok(_) => break,
                Err(new_state) => state = new_state,
            }
        }

        // `COMPLETION_BORROWED` pins the `Completion`; the entry cannot be finalized when pinned.
        let completion_ptr = self
            .prev_entry_ptr
            .load(Relaxed)
            .map_addr(|addr| addr & !Self::HEAD_PTR);
        let completion = unsafe { &*completion_ptr.cast::<Completion>() };
        completion.lock.fetch_add(2, Relaxed);
        let borrowed = CompletionBorrow(completion);
        self.state.fetch_and(!Self::COMPLETION_BORROWED, Release);

        borrowed.0.complete();
    }

    /// Polls the result, synchronously.
    #[inline]
    pub(crate) fn poll_result_sync(&self) -> u8 {
        self.poll_result_sync_with(current, park)
    }

    /// The wait queue entry has been enqueued and can be polled.
    #[inline]
    pub(crate) fn set_pollable(&self) {
        self.pollable.store(true, Release);
    }

    /// Gets the result once available, blocking the current thread until it is acknowledged.
    #[inline]
    pub(crate) fn acknowledge_result_sync(&self) -> u8 {
        WaitQueue::wait_until(
            || {
                self.help_completion();
                self.try_consume_result()
            },
            Option::is_some,
        )
        .expect("the acknowledged result must be ready")
    }

    /// Tries to get the result and acknowledges it.
    #[inline]
    pub(crate) fn try_consume_result(&self) -> Option<u8> {
        let state = self.state.load(Acquire);
        if state & Self::RESULT_FINALIZED == Self::RESULT_FINALIZED {
            // The result is consumed, so the wait queue entry is no longer pollable.
            debug_assert_ne!(state & Self::RESULT_SET, 0);
            self.state.store(0, Release);
            self.pollable.store(false, Release);
            return u8::try_from(state & ((1_u16 << u8::BITS) - 1)).ok();
        }
        None
    }

    /// Finalizes an [`Entry`] with the supplied result.
    fn finalize_result(entry_ptr: *const Self, result: u8) -> Notification {
        let entry = Self::entry_ref(entry_ptr);
        entry.pollable.store(true, Release);
        let mut state = entry.state.load(Acquire);
        loop {
            debug_assert_eq!(state & Self::RESULT_SET, 0);
            debug_assert_eq!(state & Self::RESULT_FINALIZED, 0);
            if state & Self::COMPLETION_BORROWED != 0 {
                state = WaitQueue::wait_until(
                    || entry.state.load(Acquire),
                    |state| state & Self::COMPLETION_BORROWED == 0,
                );
                continue;
            }
            let has_monitor = state & Self::WAKER_SET != 0;
            let mut result_state = state | Self::RESULT_SET | u16::from(result);
            if !has_monitor {
                // No monitor to extract: directly finalize the result.
                result_state |= Self::RESULT_FINALIZED;
            }
            match entry
                .state
                .compare_exchange(state, result_state, AcqRel, Acquire)
            {
                Ok(_) if !has_monitor => return Notification::None,
                Ok(_) => break,
                Err(new_state) => state = new_state,
            }
        }

        // `RESULT_SET` prevents access to both `Completion` and `Monitor`.
        let notification = unsafe {
            match &entry.monitor {
                Monitor::Async(waker) => (*waker.get())
                    .take()
                    .map_or(Notification::None, Notification::Async),
                Monitor::Sync(thread) => (*thread.get())
                    .take()
                    .map_or(Notification::None, Notification::Sync),
            }
        };
        entry.state.fetch_or(Self::RESULT_FINALIZED, AcqRel);

        // No entry access is permitted afterwards; this `Entry` may already have been freed.
        notification
    }

    /// Contains a callback panic and safely drops the panic payload.
    #[inline]
    fn contain_unwind<F: FnOnce()>(f: F) -> bool {
        if let Err(payload) = catch_unwind(AssertUnwindSafe(f)) {
            if let Err(secondary) = catch_unwind(AssertUnwindSafe(|| drop(payload))) {
                forget(secondary);
            }
            true
        } else {
            false
        }
    }

    /// Polls the result, asynchronously.
    #[inline]
    fn poll_result_async(&self, cx: &mut Context<'_>) -> Poll<u8> {
        let Monitor::Async(waker) = &self.monitor else {
            return Poll::Ready(Self::ERROR_WRONG_MODE);
        };

        if let Some(result) = self.try_consume_result() {
            return Poll::Ready(result);
        }

        let state = self.state.load(Acquire);
        if state & Self::RESULT_SET == Self::RESULT_SET {
            // No need to install the waker since the result is being finalized.
            if let Some(result) =
                WaitQueue::spin_until(|| self.try_consume_result(), Option::is_some, false)
            {
                return Poll::Ready(result);
            }
            cx.waker().wake_by_ref();
            return Poll::Pending;
        }

        // Replace the waker by clearing the flag first.
        if (state & Self::WAKER_SET) == Self::WAKER_SET
            && self
                .state
                .compare_exchange_weak(state, state & !Self::WAKER_SET, AcqRel, Acquire)
                .is_err()
        {
            cx.waker().wake_by_ref();
            return Poll::Pending;
        }

        unsafe {
            match &mut *waker.get() {
                Some(existing) => existing.clone_from(cx.waker()),
                slot @ None => *slot = Some(cx.waker().clone()),
            }
        }
        if (self.state.fetch_or(Self::WAKER_SET, Release) & Self::RESULT_SET) == Self::RESULT_SET {
            // The result has been set, so the waker will not be notified.
            cx.waker().wake_by_ref();
        }

        Poll::Pending
    }

    /// Polls the result, synchronously, with supplied thread operations.
    fn poll_result_sync_with<C: FnMut() -> Thread, P: FnMut()>(
        &self,
        mut current_thread: C,
        mut park_thread: P,
    ) -> u8 {
        let Monitor::Sync(thread) = &self.monitor else {
            return Self::ERROR_WRONG_MODE;
        };

        loop {
            if let Some(result) = self.try_consume_result() {
                return result;
            }

            let state = self.state.load(Acquire);
            if state & Self::RESULT_SET == Self::RESULT_SET {
                // No need to install the thread since the result is being finalized.
                if let Some(result) =
                    WaitQueue::spin_until(|| self.try_consume_result(), Option::is_some, true)
                {
                    return result;
                }
                continue;
            }

            // Replace the thread by clearing the flag first.
            if state & Self::WAKER_SET == Self::WAKER_SET
                && self
                    .state
                    .compare_exchange_weak(state, state & !Self::WAKER_SET, AcqRel, Acquire)
                    .is_err()
            {
                continue;
            }

            if Self::contain_unwind(AssertUnwindSafe(|| {
                unsafe {
                    (*thread.get()).replace(current_thread());
                }
                if (self.state.fetch_or(Self::WAKER_SET, Release) & Self::RESULT_SET)
                    != Self::RESULT_SET
                {
                    // The result has not been set, so the thread will be signaled once it is.
                    park_thread();
                }
            })) {
                spin_loop();
            }
        }
    }

    /// Converts a [`Self::prev_entry_ptr`] value into a head pointer.
    #[inline]
    fn to_head_ptr(prev_entry_ptr: *mut Self) -> *const Self {
        if prev_entry_ptr.addr() & Self::HEAD_PTR == 0 {
            null()
        } else {
            prev_entry_ptr.map_addr(|addr| addr & !Self::HEAD_PTR)
        }
    }
}

impl Completion {
    /// Creates a new [`Completion`].
    #[cfg(not(feature = "loom"))]
    #[inline]
    pub(crate) const fn new(result: u8) -> Self {
        Self {
            cursor: Cell::new(null_mut()),
            lock: AtomicUsize::new(1),
            result,
            _pinned: PhantomPinned,
        }
    }

    /// Creates a new [`Completion`].
    #[cfg(feature = "loom")]
    #[inline]
    pub(crate) fn new(result: u8) -> Self {
        Self {
            cursor: Cell::new(null_mut()),
            lock: AtomicUsize::new(1),
            result,
            _pinned: PhantomPinned,
        }
    }

    /// Associates a detached [`Entry`] list with this [`Completion`], and returns the length.
    ///
    /// The cursor lock rejects helpers until the entire list is published. `prev_entry_ptr` is
    /// unused once detached and stores a pointer to this [`Completion`].
    pub(crate) fn prepare(self: Pin<&Self>, head: *const Entry) -> usize {
        let completion_ptr = from_ref(self.get_ref())
            .cast::<Entry>()
            .cast_mut()
            .map_addr(|addr| addr | Entry::HEAD_PTR);
        let mut count = 0;
        Entry::iter_forward(head, |entry_ptr, _| {
            let entry = Entry::entry_ref(entry_ptr);
            entry.prev_entry_ptr.store(completion_ptr, Relaxed);
            entry.state.fetch_or(Entry::COMPLETION_SET, Release);
            count += 1;
            false
        });
        self.cursor.set(head.cast_mut());
        self.lock.fetch_sub(1, Release);
        count
    }

    /// Drains this context and waits for helper borrows before its owner leaves the stack frame.
    ///
    /// Waiting must happen through a shared reference, before `Drop` obtains exclusive access.
    #[inline]
    pub(crate) fn finish(self: Pin<&Self>) {
        self.complete();
        WaitQueue::wait_until(|| self.lock.load(Acquire), |lock| *lock == 0);
    }

    /// Completes entries through the shared cursor without holding its lock across callbacks.
    fn complete(&self) {
        loop {
            if self.lock.fetch_or(1, Acquire) & 1 != 0 {
                WaitQueue::wait_until(
                    || self.lock.load(Relaxed) & 1 == 0 && self.lock.fetch_or(1, Acquire) & 1 == 0,
                    |acquired| *acquired,
                );
            }
            let entry_ptr = self.cursor.get();
            if entry_ptr.is_null() {
                self.lock.fetch_sub(1, Release);
                return;
            }

            let next = Entry::entry_ref(entry_ptr).next_entry_ptr();
            self.cursor.set(next.cast_mut());
            let notification = Entry::finalize_result(entry_ptr, self.result);
            self.lock.fetch_sub(1, Release);

            // Nothing is held during notification.
            notification.notify();

            if next.is_null() {
                return;
            }
        }
    }
}

unsafe impl Sync for Completion {}

impl Notification {
    /// Invokes callbacks only after releasing the entry.
    #[inline]
    fn notify(self) {
        match self {
            Self::None => {}
            Self::Async(waker) => {
                Entry::contain_unwind(|| waker.wake_by_ref());
                Entry::contain_unwind(|| drop(waker));
            }
            Self::Sync(thread) => {
                Entry::contain_unwind(|| thread.unpark());
            }
        }
    }
}

impl Monitor {
    /// Removes any previously set [`Waker`].
    #[inline]
    fn clear_waker(&self) {
        if let Self::Async(slot) = self {
            if let Some(waker) = unsafe { (*slot.get()).take() } {
                Entry::contain_unwind(|| drop(waker));
            }
        }
    }
}

unsafe impl Send for Monitor {}

unsafe impl Sync for Monitor {}

#[cfg(all(test, not(feature = "loom")))]
mod unwind_tests {
    use std::cell::Cell;
    use std::pin::pin;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize};
    use std::task::{RawWaker, RawWakerVTable};

    use super::*;
    use crate::Lock;

    #[test]
    fn short_spin_timeout() {
        // Fail rather than hang if the timer is accidentally restarted at every capped batch.
        let mut probes = 0;
        assert_eq!(
            WaitQueue::spin_until_for(
                || {
                    probes += 1;
                    (probes == 10_000).then_some(())
                },
                Option::is_some,
                Duration::from_micros(1),
                16,
                16,
            ),
            None
        );
    }

    #[test]
    fn synchronous_panic_recovery() {
        for scenario in ["current", "park", "persistent_current"] {
            let lock = Lock::new();
            let queue = pin!(WaitQueue::default());
            queue.as_ref().construct(&lock, Opcode::Exclusive, true);
            let entry = Entry::entry_ref(queue.entry_ptr());
            let current_calls = Cell::new(0);
            let park_calls = Cell::new(0);
            let persistent = scenario == "persistent_current";
            assert_eq!(
                entry.poll_result_sync_with(
                    || {
                        current_calls.set(current_calls.get() + 1);
                        if persistent && current_calls.get() == 3 {
                            Entry::set_result(queue.entry_ptr(), 0);
                        }
                        assert!(
                            !persistent && (scenario != "current" || current_calls.get() != 1),
                            "injected current failure"
                        );
                        current()
                    },
                    || {
                        assert!(!persistent, "must not park without a thread handle");
                        park_calls.set(park_calls.get() + 1);
                        assert!(
                            scenario != "park" || park_calls.get() != 1,
                            "injected park failure"
                        );
                        Entry::set_result(queue.entry_ptr(), 0);
                    },
                ),
                0,
                "{scenario}",
            );
            assert_eq!(
                current_calls.get(),
                if persistent { 3 } else { 2 },
                "{scenario}"
            );
            let expected_parks = match scenario {
                "current" => 1,
                "park" => 2,
                _ => 0,
            };
            assert_eq!(park_calls.get(), expected_parks, "{scenario}");
            assert!(!queue.is_pollable(), "{scenario}");
        }
    }

    #[cfg_attr(miri, ignore)]
    #[test]
    fn secondary_panic() {
        struct Payload(Arc<AtomicUsize>);
        impl Drop for Payload {
            fn drop(&mut self) {
                self.0.fetch_add(1, Relaxed);
                panic!("injected payload destructor failure");
            }
        }
        let drops = Arc::new(AtomicUsize::new(0));
        Entry::contain_unwind(|| std::panic::panic_any(Payload(drops.clone())));
        assert_eq!(drops.load(Relaxed), 1);
        assert_eq!(Arc::strong_count(&drops), 1);
    }

    #[derive(Default)]
    struct FaultyWaker {
        fail_clone: AtomicBool,
        always_fail_wake: AtomicBool,
        fail_drop: AtomicBool,
        wakes: AtomicUsize,
    }

    impl FaultyWaker {
        fn waker(self: &Arc<Self>) -> Waker {
            unsafe fn clone(data: *const ()) -> RawWaker {
                let state = unsafe { &*data.cast::<FaultyWaker>() };
                assert!(
                    !state.fail_clone.swap(false, Relaxed),
                    "injected clone failure"
                );
                unsafe { Arc::increment_strong_count(data.cast::<FaultyWaker>()) };
                RawWaker::new(data, &VTABLE)
            }
            unsafe fn wake(data: *const ()) {
                let state = unsafe { Arc::from_raw(data.cast::<FaultyWaker>()) };
                state.wakes.fetch_add(1, Relaxed);
                assert!(
                    !state.always_fail_wake.load(Relaxed),
                    "injected wake failure"
                );
            }
            unsafe fn wake_by_ref(data: *const ()) {
                let state = unsafe { &*data.cast::<FaultyWaker>() };
                state.wakes.fetch_add(1, Relaxed);
                assert!(
                    !state.always_fail_wake.load(Relaxed),
                    "injected wake failure"
                );
            }
            unsafe fn drop_waker(data: *const ()) {
                let state = unsafe { Arc::from_raw(data.cast::<FaultyWaker>()) };
                let fail = state.fail_drop.swap(false, Relaxed);
                drop(state);
                assert!(!fail, "injected drop failure");
            }
            static VTABLE: RawWakerVTable =
                RawWakerVTable::new(clone, wake, wake_by_ref, drop_waker);
            let data = Arc::into_raw(self.clone()).cast();
            // Each owning raw waker holds one Arc reference, including successful clones.
            unsafe { Waker::from_raw(RawWaker::new(data, &VTABLE)) }
        }
    }

    fn inject_clone_panic<F: Future>(
        future: &mut Pin<Box<F>>,
        replacement: bool,
        first: &FaultyWaker,
        second: &FaultyWaker,
        first_cx: &mut Context<'_>,
        second_cx: &mut Context<'_>,
    ) {
        if replacement {
            assert!(future.as_mut().poll(first_cx).is_pending());
            first.fail_drop.store(true, Relaxed);
            second.fail_clone.store(true, Relaxed);
            loop {
                assert!(future.as_mut().poll(second_cx).is_pending());
            }
        }
        first.fail_clone.store(true, Relaxed);
        let _ = future.as_mut().poll(first_cx);
    }

    #[test]
    fn waker_clone_panic_cleanup() {
        for (replacement, timing) in [
            (false, "unwind"),
            (true, "unwind"),
            (false, "before_completion"),
            (false, "after_completion"),
        ] {
            let first = Arc::new(FaultyWaker::default());
            let second = Arc::new(FaultyWaker::default());
            let first_waker = first.waker();
            let second_waker = second.waker();
            let mut first_cx = Context::from_waker(&first_waker);
            let mut second_cx = Context::from_waker(&second_waker);
            let lock = Lock::new();
            assert!(lock.lock_sync());
            let mut retained = None;
            let failed = catch_unwind(AssertUnwindSafe(|| {
                let mut local = Box::pin(lock.lock_async());
                let future = if timing == "unwind" {
                    &mut local
                } else {
                    retained.insert(local)
                };
                inject_clone_panic(
                    future,
                    replacement,
                    &first,
                    &second,
                    &mut first_cx,
                    &mut second_cx,
                );
            }));
            assert!(failed.is_err(), "{timing}, replacement={replacement}");
            if timing == "after_completion" {
                assert!(lock.release_lock());
            }
            drop(retained);
            assert!(!first.fail_drop.load(Relaxed));
            if timing != "after_completion" {
                assert!(lock.is_locked(Relaxed));
                assert!(lock.release_lock());
            }
            assert!(lock.is_free(Relaxed));
            assert_eq!(Arc::strong_count(&first), 2);
            assert_eq!(Arc::strong_count(&second), 2);
        }
    }

    #[test]
    fn poll_async_panic() {
        let state = Arc::new(FaultyWaker::default());
        let waker = state.waker();
        let mut cx = Context::from_waker(&waker);
        let lock = Lock::new();
        let queue = pin!(WaitQueue::default());
        queue.as_ref().construct(&lock, Opcode::Exclusive, false);
        let entry = Entry::entry_ref(queue.entry_ptr());
        // Simulate a producer that has published the result but not yet finalized it.
        entry.state.store(Entry::RESULT_SET, Release);
        state.always_fail_wake.store(true, Relaxed);
        assert!(catch_unwind(AssertUnwindSafe(|| entry.poll_result_async(&mut cx))).is_err());
        assert_eq!(state.wakes.load(Relaxed), 1);
        entry
            .state
            .store(Entry::RESULT_SET | Entry::RESULT_FINALIZED, Release);
        assert_eq!(entry.poll_result_async(&mut cx), Poll::Ready(0));
    }

    #[test]
    fn async_monitor_reuse_panic() {
        let state = Arc::new(FaultyWaker::default());
        let waker = state.waker();
        let mut cx = Context::from_waker(&waker);
        let lock = Lock::new();
        let queue = pin!(WaitQueue::default());
        queue.as_ref().construct(&lock, Opcode::Exclusive, false);
        let entry = Entry::entry_ref(queue.entry_ptr());
        assert!(entry.poll_result_async(&mut cx).is_pending());
        // Simulate completion racing just before a poller publishes its waker flag.
        entry
            .state
            .store(Entry::RESULT_SET | Entry::RESULT_FINALIZED, Release);
        assert_eq!(entry.poll_result_async(&mut cx), Poll::Ready(0));
        state.fail_drop.store(true, Relaxed);
        queue.as_ref().construct(&lock, Opcode::Exclusive, false);
        assert!(!state.fail_drop.load(Relaxed));
        assert_eq!(Arc::strong_count(&state), 2);
    }

    #[test]
    fn panic_with_waiters() {
        let first = Arc::new(FaultyWaker::default());
        let second = Arc::new(FaultyWaker::default());
        let first_waker = first.waker();
        let second_waker = second.waker();
        let mut first_cx = Context::from_waker(&first_waker);
        let mut second_cx = Context::from_waker(&second_waker);
        let lock = Lock::new();
        assert!(lock.lock_sync());
        let mut first_future = Box::pin(lock.share_async());
        let mut second_future = Box::pin(lock.share_async());
        assert!(first_future.as_mut().poll(&mut first_cx).is_pending());
        assert!(second_future.as_mut().poll(&mut second_cx).is_pending());
        first.always_fail_wake.store(true, Relaxed);
        first.fail_drop.store(true, Relaxed);
        assert!(lock.release_lock());
        assert_eq!(first.wakes.load(Relaxed), 1);
        assert!(!first.fail_drop.load(Relaxed));
        assert_eq!(second.wakes.load(Relaxed), 1);
        assert_eq!(first_future.as_mut().poll(&mut first_cx), Poll::Ready(true));
        assert_eq!(
            second_future.as_mut().poll(&mut second_cx),
            Poll::Ready(true)
        );
        assert!(lock.release_share());
        assert!(lock.release_share());
    }
}
