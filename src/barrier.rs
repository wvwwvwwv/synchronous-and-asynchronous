//! [`Barrier`] waits until a specified number of tasks or threads have arrived before releasing them.

#![deny(unsafe_code)]

use std::fmt;
use std::pin::{Pin, pin};
use std::ptr::{null, null_mut, without_provenance_mut};
#[cfg(not(feature = "loom"))]
use std::sync::atomic::AtomicPtr;
use std::sync::atomic::Ordering::{self, AcqRel, Acquire, Relaxed};

#[cfg(feature = "loom")]
use loom::sync::atomic::AtomicPtr;

use crate::Pager;
use crate::opcode::Opcode;
use crate::pager::{self, SyncResult};
use crate::sync_primitive::SyncPrimitive;
use crate::wait_queue::{Completion, Entry, WaitQueue};

/// [`Barrier`] waits until a specified number of tasks or threads have arrived before releasing them.
///
/// The barrier can be reused for successive rounds. Release does not guarantee simultaneous
/// execution. A barrier with a count of zero never completes a wait.
///
/// Cancelling the [`Future`] for a queued arrival reduces the number of arrivals required by
/// subsequent rounds.
pub struct Barrier {
    /// [`Barrier`] state.
    state: AtomicPtr<()>,
}

impl Barrier {
    /// Maximum number of tasks to block.
    pub const MAX_TASKS: usize = WaitQueue::DATA_MASK;

    /// Creates a new [`Barrier`] that can block the given number of tasks.
    ///
    /// The maximum number of tasks to block is defined by [`MAX_TASKS`](Self::MAX_TASKS), and if a
    /// value greater than or equal to [`MAX_TASKS`](Self::MAX_TASKS) is provided, it will be set to
    /// [`MAX_TASKS`](Self::MAX_TASKS).
    ///
    /// # Examples
    ///
    /// ```
    /// use saa::Barrier;
    ///
    /// let barrier = Barrier::with_count(1);
    /// ```
    #[inline]
    #[must_use]
    pub fn with_count(count: usize) -> Self {
        let adjusted_count = Self::MAX_TASKS.min(count);
        Self {
            state: AtomicPtr::new(without_provenance_mut(adjusted_count)),
        }
    }

    /// Returns the number of arrivals still needed in the current round.
    ///
    /// # Examples
    ///
    /// ```
    /// use std::sync::atomic::Ordering::Relaxed;
    ///
    /// use saa::Barrier;
    ///
    /// let barrier = Barrier::with_count(1);
    ///
    /// assert_eq!(barrier.count(Relaxed), 1);
    /// ```
    #[inline]
    pub fn count(&self, mo: Ordering) -> usize {
        self.state.load(mo).addr() & WaitQueue::DATA_MASK
    }

    /// Waits until a sufficient number of tasks have reached the barrier.
    ///
    /// Returns `true` if the task was the last one to reach the barrier.
    ///
    /// # Examples
    ///
    /// ```
    /// use std::pin::pin;
    ///
    /// use futures::executor::block_on;
    /// use futures::future::join;
    /// use futures::poll;
    ///
    /// use saa::Barrier;
    ///
    /// let barrier = Barrier::with_count(2);
    ///
    /// block_on(async {
    ///     let mut first = pin!(barrier.wait_async());
    ///     assert!(poll!(first.as_mut()).is_pending());
    ///     let (first_is_last, second_is_last) = join(first, barrier.wait_async()).await;
    ///     assert!(!first_is_last);
    ///     assert!(second_is_last);
    /// });
    /// ```
    #[inline]
    pub async fn wait_async(&self) -> bool {
        self.wait_async_with(|| {}).await
    }

    /// Waits until a sufficient number of tasks have reached the barrier.
    ///
    /// Returns `true` if the task was the last one to reach the barrier. The callback is invoked
    /// when the task starts waiting.
    ///
    /// # Examples
    ///
    /// ```
    /// use std::cell::Cell;
    /// use std::pin::pin;
    ///
    /// use futures::executor::block_on;
    /// use futures::future::join;
    /// use futures::poll;
    ///
    /// use saa::Barrier;
    ///
    /// let barrier = Barrier::with_count(2);
    /// let waits = Cell::new(0);
    ///
    /// block_on(async {
    ///     let mut first = pin!(barrier.wait_async_with(|| waits.set(waits.get() + 1)));
    ///     assert!(poll!(first.as_mut()).is_pending());
    ///     assert_eq!(waits.get(), 1);
    ///     let (first_is_last, second_is_last) = join(first, barrier.wait_async()).await;
    ///     assert!(!first_is_last);
    ///     assert!(second_is_last);
    /// });
    /// assert_eq!(waits.get(), 1);
    /// ```
    #[inline]
    pub async fn wait_async_with<F: FnOnce()>(&self, begin_wait: F) -> bool {
        let mut begin_wait = Some(begin_wait);
        let mut pinned_pager = pin!(Pager::default());
        loop {
            pinned_pager
                .wait_queue()
                .construct(self, Opcode::Barrier(false), false);
            if self.count_down(&mut pinned_pager, false, &mut begin_wait) {
                let result = pinned_pager.poll_async().await.unwrap_or(false);
                debug_assert!(!result);
            } else {
                return pinned_pager.poll_async().await.unwrap_or(false);
            }
        }
    }

    /// Waits until a sufficient number of tasks have reached the barrier.
    ///
    /// Returns `true` if the task was the last one to reach the barrier.
    ///
    /// # Examples
    ///
    /// ```
    /// use saa::Barrier;
    ///
    /// let barrier = Barrier::with_count(1);
    ///
    /// assert!(barrier.wait_sync());
    /// ```
    #[inline]
    pub fn wait_sync(&self) -> bool {
        self.wait_sync_with(|| ())
    }

    /// Waits until a sufficient number of tasks have reached the barrier.
    ///
    /// Returns `true` if the task was the last one to reach the barrier. The callback is invoked
    /// when the task starts waiting.
    ///
    /// # Examples
    ///
    /// ```
    /// use saa::Barrier;
    ///
    /// let barrier = Barrier::with_count(1);
    ///
    /// let mut wait = false;
    /// assert!(barrier.wait_sync_with(|| { wait = true; }));
    /// assert!(!wait);
    /// ```
    #[inline]
    pub fn wait_sync_with<F: FnOnce()>(&self, begin_wait: F) -> bool {
        let mut begin_wait = Some(begin_wait);
        let mut pinned_pager = pin!(Pager::default());
        loop {
            pinned_pager
                .wait_queue()
                .construct(self, Opcode::Barrier(false), true);
            if self.count_down(&mut pinned_pager, true, &mut begin_wait) {
                let result = pinned_pager.poll_sync().unwrap_or(false);
                debug_assert!(!result);
            } else {
                return pinned_pager.poll_sync().unwrap_or(false);
            }
        }
    }

    /// Counts down the barrier counter.
    ///
    /// Returns `true` if the task must retry after waiting for a round reset.
    #[allow(clippy::too_many_lines)]
    #[inline]
    fn count_down<F: FnOnce()>(
        &self,
        pager: &mut Pin<&mut Pager<Self>>,
        is_sync: bool,
        begin_wait: &mut Option<F>,
    ) -> bool {
        let mut state = self.state.load(Acquire);
        let wait_queue = pager.wait_queue();
        loop {
            let mut count = state.addr() & WaitQueue::DATA_MASK;
            if count != 0
                && Entry::entry_ref(wait_queue.entry_ptr()).opcode() == Opcode::Barrier(true)
            {
                wait_queue.construct(self, Opcode::Barrier(false), is_sync);
            }
            if count == 0 {
                // The counter cannot be decremented; therefore, wait for the counter to be reset.
                wait_queue.construct(self, Opcode::Barrier(true), is_sync);
                if self.try_push_wait_queue_entry(pager.wait_queue(), state, |_| false) {
                    if let Some(begin_wait) = begin_wait.take() {
                        begin_wait();
                    }
                    return true;
                }
                state = self.state.load(Acquire);
            } else if count == 1 {
                // The last arrival must not detach the queue while cancellation is modifying it.
                if state.addr() & WaitQueue::LOCKED_FLAG != 0 {
                    state = WaitQueue::spin_until(
                        || self.state.load(Acquire),
                        |state| state.addr() & WaitQueue::LOCKED_FLAG == 0,
                        is_sync,
                    );
                    continue;
                }
                // This is the last task to reach the barrier; therefore, we can reset the counter.
                match self
                    .state
                    .compare_exchange(state, null_mut(), Acquire, Acquire)
                {
                    Ok(value) => {
                        let mut anchor_ptr = WaitQueue::to_anchor_ptr(value);

                        // Count before publishing results; cancellation must not reclaim entries
                        // until the next round's counter has been reset.
                        let completed_entries = if anchor_ptr.is_null() {
                            null()
                        } else {
                            WaitQueue::to_entry_ptr(anchor_ptr)
                        };
                        Entry::iter_forward(completed_entries, |_, _| {
                            count += 1;
                            false
                        });
                        debug_assert!(count <= Self::MAX_TASKS);

                        // Wake up waiting tasks after cancellation cleanup has unlocked the queue.
                        let mut resetting = self.state.load(Acquire);
                        loop {
                            if resetting.addr() & WaitQueue::LOCKED_FLAG != 0 {
                                resetting = WaitQueue::spin_until(
                                    || self.state.load(Acquire),
                                    |state| state.addr() & WaitQueue::LOCKED_FLAG == 0,
                                    is_sync,
                                );
                                continue;
                            }
                            match self.state.compare_exchange(
                                resetting,
                                without_provenance_mut(count),
                                AcqRel,
                                Acquire,
                            ) {
                                Ok(value) => {
                                    anchor_ptr = WaitQueue::to_anchor_ptr(value);
                                    break;
                                }
                                Err(new_state) => resetting = new_state,
                            }
                        }

                        let retrying_entries = if anchor_ptr.is_null() {
                            null()
                        } else {
                            WaitQueue::to_entry_ptr(anchor_ptr)
                        };
                        Self::complete_waiters(completed_entries, retrying_entries);

                        // `1` means that the task is the last one to count down the barrier.
                        Entry::set_result(wait_queue.entry_ptr(), 1);
                        return false;
                    }
                    Err(new_state) => state = new_state,
                }
            } else {
                let anchor_ptr = wait_queue.anchor_ptr().0;
                debug_assert_eq!(anchor_ptr.addr() & (!WaitQueue::ADDR_MASK), 0);

                Entry::entry_ref(wait_queue.entry_ptr())
                    .update_next_entry_anchor_ptr(WaitQueue::to_anchor_ptr(state));

                // Count down here.
                let next_state = anchor_ptr
                    .map_addr(|addr| addr | ((state.addr() - 1) & (!WaitQueue::ADDR_MASK)))
                    .cast::<()>()
                    .cast_mut();
                match self
                    .state
                    .compare_exchange(state, next_state, AcqRel, Acquire)
                {
                    Ok(_) => {
                        // The entry cannot be dropped until the result is acknowledged.
                        Entry::entry_ref(wait_queue.entry_ptr()).set_pollable();
                        if let Some(begin_wait) = begin_wait.take() {
                            begin_wait();
                        }
                        return false;
                    }
                    Err(new_state) => state = new_state,
                }
            }
        }
    }

    /// Completes both detached [`Entry`] lists after resetting the counter.
    fn complete_waiters(completed_entries: *const Entry, retrying_entries: *const Entry) {
        let (completed_entries, _) = Entry::complete_sync(completed_entries, 0);
        let (retrying_entries, _) = Entry::complete_sync(retrying_entries, 2);
        if completed_entries.is_null() {
            Entry::complete_async(retrying_entries, 2);
            return;
        }
        if retrying_entries.is_null() {
            Entry::complete_async(completed_entries, 0);
            return;
        }

        let completed = pin!((!completed_entries.is_null()).then(|| Completion::new(0)));
        let retrying = pin!((!retrying_entries.is_null()).then(|| Completion::new(2)));
        let contexts = [
            (completed.as_ref().as_pin_ref(), completed_entries),
            (retrying.as_ref().as_pin_ref(), retrying_entries),
        ];
        for (context, entries) in contexts {
            if let Some(context) = context {
                context.prepare(entries);
            }
        }
        for (context, _) in contexts {
            if let Some(context) = context {
                context.finish();
            }
        }
    }
}

impl fmt::Debug for Barrier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let state = self.state.load(Relaxed);
        let counter = state.addr() & WaitQueue::DATA_MASK;
        let wait_queue_being_processed =
            state.addr() & WaitQueue::LOCKED_FLAG == WaitQueue::LOCKED_FLAG;
        let wait_queue_tail_addr = state.addr() & WaitQueue::ADDR_MASK;
        f.debug_struct("Barrier")
            .field("state", &state)
            .field("counter", &counter)
            .field("wait_queue_being_processed", &wait_queue_being_processed)
            .field("wait_queue_tail_addr", &wait_queue_tail_addr)
            .finish()
    }
}

impl Default for Barrier {
    /// The default number of tasks to block is [`MAX_TASKS`](Self::MAX_TASKS).
    #[inline]
    fn default() -> Self {
        Self {
            state: AtomicPtr::new(without_provenance_mut(Self::MAX_TASKS)),
        }
    }
}

impl SyncPrimitive for Barrier {
    #[inline]
    fn state(&self) -> &AtomicPtr<()> {
        &self.state
    }

    #[inline]
    fn max_shared_owners() -> usize {
        Self::MAX_TASKS
    }

    #[inline]
    fn drop_wait_queue_entry(entry_ptr: *const Entry) {
        Self::force_remove_wait_queue_entry(entry_ptr);
    }
}

impl SyncResult for Barrier {
    type Result = Result<bool, pager::Error>;

    #[inline]
    fn to_result(result: u8, pager_error: Option<pager::Error>) -> Self::Result {
        pager_error.map_or_else(|| Ok(result == 1), Err)
    }
}
