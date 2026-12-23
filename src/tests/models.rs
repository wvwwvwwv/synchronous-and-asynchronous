use std::pin::{Pin, pin};
use std::sync::Arc;
use std::sync::atomic::Ordering::{Acquire, Relaxed};
use std::task::{Context, Poll, Wake, Waker};

use loom::sync::atomic::{AtomicBool, AtomicUsize};
use loom::thread::{spawn, yield_now};

use crate::gate;
use crate::lock::Mode;
use crate::opcode::Opcode;
use crate::sync_primitive::SyncPrimitive;
use crate::wait_queue::{Completion, Entry, WaitQueue};
use crate::{Barrier, Gate, Lock, Pager, Semaphore};

/// Pushes an entry without spinning, since fewer interleavings are explored when a thread yields.
fn push_entry<S: SyncPrimitive>(sync_primitive: &S, wait_queue: Pin<&WaitQueue>, opcode: Opcode) {
    wait_queue.construct(sync_primitive, opcode, false);
    let state = sync_primitive.state().load(Acquire);
    assert!(sync_primitive.try_push_wait_queue_entry(wait_queue, state, |_| true));
}

#[test]
fn lock_shared() {
    loom::model(|| {
        let lock = Arc::new(Lock::default());
        let check = Arc::new(AtomicBool::new(false));

        lock.lock_sync();

        let lock_clone = lock.clone();
        let check_clone = check.clone();
        let thread_1 = spawn(move || {
            assert!(lock_clone.share_sync());
            assert!(check_clone.load(Relaxed));
        });

        let lock_clone = lock.clone();
        let check_clone = check.clone();
        let thread_2 = spawn(move || {
            assert!(lock_clone.share_sync());
            assert!(check_clone.load(Relaxed));
        });

        check.store(true, Relaxed);
        assert!(lock.release_lock());
        assert!(thread_1.join().is_ok());
        assert!(thread_2.join().is_ok());
        assert!(lock.release_share());
        assert!(lock.release_share());
    });
}

#[test]
fn lock_exclusive() {
    loom::model(|| {
        let lock = Arc::new(Lock::default());
        let check = Arc::new(AtomicBool::new(false));

        lock.lock_sync();

        let lock_clone = lock.clone();
        let check_clone = check.clone();
        let thread_1 = spawn(move || {
            assert!(lock_clone.lock_sync());
            assert!(check_clone.load(Relaxed));
            assert!(lock_clone.release_lock());
        });

        let lock_clone = lock.clone();
        let check_clone = check.clone();
        let thread_2 = spawn(move || {
            assert!(lock_clone.lock_sync());
            assert!(check_clone.load(Relaxed));
            assert!(lock_clone.release_lock());
        });

        check.store(true, Relaxed);
        assert!(lock.release_lock());
        assert!(thread_1.join().is_ok());
        assert!(thread_2.join().is_ok());
    });
}

#[test]
fn share_poison() {
    loom::model(|| {
        let lock = Arc::new(Lock::default());

        lock.lock_sync();

        let lock_clone = lock.clone();
        let thread_1 = spawn(move || {
            assert!(!lock_clone.share_sync());
            assert!(lock_clone.is_poisoned(Relaxed));
        });

        let lock_clone = lock.clone();
        let thread_2 = spawn(move || {
            assert!(!lock_clone.share_sync());
            assert!(lock_clone.is_poisoned(Relaxed));
        });

        assert!(lock.poison_lock());
        assert!(thread_1.join().is_ok());
        assert!(thread_2.join().is_ok());
    });
}

#[test]
fn lock_poison() {
    loom::model(|| {
        let lock = Arc::new(Lock::default());

        lock.lock_sync();

        let lock_clone = lock.clone();
        let thread_1 = spawn(move || {
            assert!(lock_clone.lock_sync());
            assert!(lock_clone.poison_lock());
        });

        let lock_clone = lock.clone();
        let thread_2 = spawn(move || {
            if lock_clone.lock_sync() {
                assert!(lock_clone.release_lock());
            } else {
                assert!(lock_clone.is_poisoned(Relaxed));
            }
        });

        assert!(lock.release_lock());

        assert!(thread_1.join().is_ok());
        assert!(thread_2.join().is_ok());
        assert!(lock.is_poisoned(Relaxed));
    });
}

#[test]
fn poison_release() {
    loom::model(|| {
        let lock = Arc::new(Lock::default());
        assert!(lock.lock_sync());
        let mut pagers: Vec<_> = (0..3).map(|_| Box::pin(Pager::default())).collect();
        for pager in &mut pagers {
            assert!(lock.register_pager(&mut pager.as_mut(), Mode::Shared, true));
        }
        // Cancelling the oldest request links the others.
        drop(pagers.remove(0));
        let lock_clone = lock.clone();
        let poison = spawn(move || lock_clone.poison_lock());
        let released = lock.release_lock();
        assert_ne!(lock.is_poisoned(Relaxed), released);
        assert_ne!(poison.join().unwrap(), released);
        for pager in &mut pagers {
            assert_eq!(pager.as_mut().try_poll(), Ok(released));
        }
    });
}

#[test]
fn barrier() {
    loom::model(move || {
        let barrier = Arc::new(Barrier::with_count(2));
        let check = Arc::new(AtomicBool::new(false));
        let calls = Arc::new(AtomicUsize::new(0));

        let barrier_clone = barrier.clone();
        let check_clone = check.clone();
        let calls_clone = calls.clone();
        let thread = spawn(move || {
            if barrier_clone.wait_sync() {
                assert!(!check_clone.swap(true, Relaxed));
            }
            let begin_wait = || {
                calls_clone.fetch_add(1, Relaxed);
            };
            barrier_clone.wait_sync_with(begin_wait);
        });

        if barrier.wait_sync() {
            assert!(!check.swap(true, Relaxed));
        }
        barrier.wait_sync();
        assert!(thread.join().is_ok());
        assert!(check.load(Relaxed));
        assert!(calls.load(Relaxed) <= 1);
    });
}

#[test]
fn barrier_cancel_next_round() {
    loom::model(|| {
        let barrier = Arc::new(Barrier::with_count(2));
        let calls = Arc::new(AtomicUsize::new(0));
        let thread = {
            let barrier = barrier.clone();
            let calls = calls.clone();
            spawn(move || {
                barrier.wait_sync();
                let mut next = Box::pin(barrier.wait_async_with(|| {
                    calls.fetch_add(1, Relaxed);
                }));
                let mut cx = Context::from_waker(Waker::noop());
                assert!(next.as_mut().poll(&mut cx).is_pending());
                assert_eq!(calls.load(Relaxed), 1);
                drop(next);
            })
        };
        barrier.wait_sync();
        thread.join().unwrap();
        let expected = barrier.count(Relaxed);
        assert!(expected == 1 || expected == 2);
        let mut cx = Context::from_waker(Waker::noop());
        let mut first = Box::pin(barrier.wait_async());
        if expected == 1 {
            assert_eq!(first.as_mut().poll(&mut cx), Poll::Ready(true));
        } else {
            assert!(first.as_mut().poll(&mut cx).is_pending());
            let mut last = Box::pin(barrier.wait_async());
            assert_eq!(last.as_mut().poll(&mut cx), Poll::Ready(true));
            assert_eq!(first.as_mut().poll(&mut cx), Poll::Ready(false));
        }
        assert_eq!(barrier.count(Relaxed), expected);
    });
}

#[test]
fn barrier_cancel_detached() {
    // The unbounded model is too large.
    let mut builder = loom::model::Builder::new();
    builder.preemption_bound.get_or_insert(2);
    builder.check(|| {
        let barrier = Arc::new(Barrier::with_count(5));
        let mut cx = Context::from_waker(Waker::noop());
        let mut waiters: Vec<_> = (0..4).map(|_| Box::pin(barrier.wait_async())).collect();
        for waiter in &mut waiters {
            assert!(waiter.as_mut().poll(&mut cx).is_pending());
        }
        // Cancelling the oldest waiter links the others.
        drop(waiters.remove(0));
        let last = {
            let barrier = barrier.clone();
            spawn(move || assert!(barrier.wait_sync()))
        };
        while barrier.count(Relaxed) == 1 {
            yield_now();
        }
        // Push another entry, and cancel a waiter detached by the last arrival.
        let next = pin!(WaitQueue::default());
        push_entry(&*barrier, next.as_ref(), Opcode::Barrier(true));
        drop(waiters.remove(1));
        last.join().unwrap();
        for mut waiter in waiters {
            assert_eq!(waiter.as_mut().poll(&mut cx), Poll::Ready(false));
        }
        assert_eq!(barrier.count(Relaxed), 4);
    });
}

#[test]
fn semaphore_release_acquire() {
    loom::model(|| {
        let semaphore = Arc::new(Semaphore::default());
        let check = Arc::new(AtomicBool::new(false));

        semaphore.acquire_many_sync(Semaphore::MAX_PERMITS);

        let semaphore_clone = semaphore.clone();
        let check_clone = check.clone();
        let thread = spawn(move || {
            semaphore_clone.acquire_many_sync(9);
            assert!(check_clone.load(Relaxed));
        });

        check.store(true, Relaxed);
        assert!(semaphore.release_many(8));
        assert!(semaphore.release());
        assert!(thread.join().is_ok());
    });
}

#[test]
fn gate_enter() {
    loom::model(|| {
        let gate = Arc::new(Gate::default());
        let gate_clone = gate.clone();
        let thread = spawn(move || {
            assert_eq!(gate_clone.enter_sync(), Ok(gate::State::Controlled));
        });

        loop {
            if gate.permit() == Ok(1) {
                break;
            }
            yield_now();
        }
        assert!(thread.join().is_ok());
    });
}

#[test]
fn gate_seal() {
    loom::model(|| {
        let gate = Arc::new(Gate::default());
        let gate_clone = gate.clone();
        let thread = spawn(move || {
            assert_eq!(gate_clone.enter_sync(), Err(gate::Error::Sealed));
        });

        gate.seal();
        assert!(thread.join().is_ok());
    });
}

#[test]
fn drop_acquired_pager() {
    loom::model(|| {
        let semaphore = Arc::new(Semaphore::with_permits(0));
        let thread = {
            let mut pager = pin!(Pager::default());
            assert!(semaphore.register_pager(&mut pager, 9, true));
            let semaphore_clone = semaphore.clone();
            spawn(move || {
                assert!(semaphore_clone.release_many(Semaphore::MAX_PERMITS));
            })
        };
        assert!(thread.join().is_ok());
        assert_eq!(semaphore.available_permits(Relaxed), Semaphore::MAX_PERMITS);
    });
}

#[test]
fn drop_queued_pager_with_another_waiter() {
    loom::model(|| {
        let semaphore = Arc::new(Semaphore::default());
        semaphore.acquire_many_sync(Semaphore::MAX_PERMITS);
        let semaphore_clone = semaphore.clone();
        let thread = spawn(move || {
            semaphore_clone.acquire_many_sync(9);
        });
        {
            let mut pinned_pager = pin!(Pager::default());
            assert!(semaphore.register_pager(&mut pinned_pager, 11, false));
        }

        assert!(semaphore.release_many(Semaphore::MAX_PERMITS));
        assert!(thread.join().is_ok());
    });
}

#[test]
fn replace_waker() {
    #[derive(Default)]
    struct WakeCount(AtomicUsize);
    impl Wake for WakeCount {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Relaxed);
        }
        fn wake_by_ref(self: &Arc<Self>) {
            self.0.fetch_add(1, Relaxed);
        }
    }

    loom::model(|| {
        let lock = Arc::new(Lock::default());
        let published = Arc::new(AtomicBool::new(false));
        assert!(lock.lock_sync());
        let first = Arc::new(WakeCount::default());
        let second = Arc::new(WakeCount::default());
        let first_waker = Waker::from(first.clone());
        let second_waker = Waker::from(second.clone());
        let mut first_cx = Context::from_waker(&first_waker);
        let mut second_cx = Context::from_waker(&second_waker);
        let mut future = pin!(lock.lock_async());
        assert!(future.as_mut().poll(&mut first_cx).is_pending());
        assert!(future.as_mut().poll(&mut first_cx).is_pending());
        let release = {
            let lock = lock.clone();
            let published = published.clone();
            spawn(move || {
                published.store(true, Relaxed);
                assert!(lock.release_lock());
            })
        };
        let acquired = future.as_mut().poll(&mut second_cx).is_ready();
        release.join().unwrap();
        if !acquired {
            assert_eq!(future.as_mut().poll(&mut second_cx), Poll::Ready(true));
        }
        assert!(published.load(Relaxed));
        assert!(first.0.load(Relaxed) + second.0.load(Relaxed) >= 1);
        assert!(lock.release_lock());
    });
}

#[test]
fn cancel_oldest() {
    loom::model(|| {
        let lock = Arc::new(Lock::default());
        assert!(lock.share_sync());
        let mut writer = Box::pin(Pager::default());
        let mut reader = Box::pin(Pager::default());
        assert!(lock.register_pager(&mut writer.as_mut(), Mode::Exclusive, true));
        assert!(lock.register_pager(&mut reader.as_mut(), Mode::Shared, false));
        let release = {
            let lock = lock.clone();
            spawn(move || assert!(lock.release_share()))
        };
        drop(writer);
        release.join().unwrap();
        assert_eq!(reader.as_mut().try_poll(), Ok(true));
        assert!(lock.release_share());
        assert!(!lock.release_share());
    });
}

#[test]
fn wait_queue_completion_prepare() {
    loom::model(|| {
        let lock = Lock::new();
        let queue = Arc::new(WaitQueue::default());
        queue.pin().construct(&lock, Opcode::Exclusive, false);
        let helper_queue = queue.clone();
        let helper = spawn(move || {
            Entry::entry_ref(helper_queue.entry_ptr()).help_completion();
        });
        {
            let completion = pin!(Completion::new(0));
            assert_eq!(completion.as_ref().prepare(queue.entry_ptr()), 1);
            completion.as_ref().finish();
        }
        // The completion's stack frame is gone before joining the helper.
        helper.join().unwrap();
        assert_eq!(
            Entry::entry_ref(queue.entry_ptr()).try_consume_result(),
            Some(0)
        );
    });
}

#[test]
fn wait_queue_helper() {
    loom::model(|| {
        let lock = Lock::new();
        let first = Arc::new(WaitQueue::default());
        let second = Arc::new(WaitQueue::default());
        first.pin().construct(&lock, Opcode::Exclusive, false);
        second.pin().construct(&lock, Opcode::Exclusive, false);
        Entry::entry_ref(first.entry_ptr()).update_next_entry_anchor_ptr(second.anchor_ptr().0);
        let completion = pin!(Completion::new(0));
        assert_eq!(completion.as_ref().prepare(first.entry_ptr()), 2);
        let helper_queue = second.clone();
        let helper = spawn(move || {
            Entry::entry_ref(helper_queue.entry_ptr()).help_completion();
        });
        completion.as_ref().finish();
        helper.join().unwrap();
        assert_eq!(
            Entry::entry_ref(first.entry_ptr()).try_consume_result(),
            Some(0)
        );
        assert_eq!(
            Entry::entry_ref(second.entry_ptr()).try_consume_result(),
            Some(0)
        );
    });
}

#[test]
fn wait_queue_push() {
    loom::model(|| {
        let lock = Arc::new(Lock::default());
        assert!(lock.lock_sync());
        let mut first = Box::pin(Pager::default());
        let mut second = Box::pin(Pager::default());
        assert!(lock.register_pager(&mut first.as_mut(), Mode::Exclusive, false));
        assert!(lock.register_pager(&mut second.as_mut(), Mode::Exclusive, true));

        // Grant the first request and cache the head in the second entry.
        assert!(lock.release_lock());
        assert_eq!(first.as_mut().try_poll(), Ok(true));
        let push = {
            let lock = lock.clone();
            spawn(move || {
                assert!(lock.lock_sync());
                assert!(lock.release_lock());
            })
        };
        assert!(lock.release_lock());
        assert_eq!(second.as_mut().try_poll(), Ok(true));
        assert!(lock.release_lock());
        push.join().unwrap();
        assert!(lock.is_free(Relaxed));
    });
}

#[test]
fn wait_queue_cancel() {
    for cancel_tail in [false, true] {
        loom::model(move || {
            let lock = Arc::new(Lock::default());
            assert!(lock.lock_sync());
            let mut pagers: Vec<_> = (0..3).map(|_| Box::pin(Pager::default())).collect();
            for (i, pager) in pagers.iter_mut().enumerate() {
                assert!(lock.register_pager(&mut pager.as_mut(), Mode::Exclusive, i == 1));
            }

            // Grant the first request and cache the head in the tail entry.
            assert!(lock.release_lock());
            assert_eq!(pagers[0].as_mut().try_poll(), Ok(true));
            let release = {
                let lock = lock.clone();
                spawn(move || assert!(lock.release_lock()))
            };
            // Cancel the head, or the tail entry caching the head, while the queue is processed.
            drop(pagers.remove(if cancel_tail { 2 } else { 1 }));
            release.join().unwrap();
            assert_eq!(pagers[1].as_mut().try_poll(), Ok(true));
            assert!(lock.release_lock());
            assert!(lock.is_free(Relaxed));
        });
    }
}

#[test]
fn wait_queue_cancel_granted() {
    // The unbounded model is too large.
    let mut builder = loom::model::Builder::new();
    builder.preemption_bound.get_or_insert(2);
    for index in [1, 2] {
        builder.check(move || {
            let lock = Arc::new(Lock::default());
            assert!(lock.lock_sync());
            let mut pagers: Vec<_> = (0..4).map(|_| Box::pin(Pager::default())).collect();
            for pager in &mut pagers[..3] {
                assert!(lock.register_pager(&mut pager.as_mut(), Mode::Shared, false));
            }
            let release = {
                let lock = lock.clone();
                spawn(move || assert!(lock.release_lock()))
            };
            // Push another request, and cancel one of the requests being granted.
            push_entry(&*lock, pagers[3].wait_queue(), Opcode::Exclusive);
            drop(pagers.remove(index));
            release.join().unwrap();
            for pager in &mut pagers[..2] {
                assert_eq!(pager.as_mut().try_poll(), Ok(true));
                assert!(lock.release_share());
            }
            assert_eq!(pagers[2].as_mut().try_poll(), Ok(true));
            assert!(lock.release_lock());
            assert!(lock.is_free(Relaxed));
        });
    }
}

#[test]
fn wait_queue_cancel_poisoned() {
    loom::model(|| {
        let lock = Arc::new(Lock::default());
        assert!(lock.lock_sync());
        let mut pagers: Vec<_> = (0..5).map(|_| Box::pin(Pager::default())).collect();
        for pager in &mut pagers[..4] {
            assert!(lock.register_pager(&mut pager.as_mut(), Mode::Exclusive, true));
        }

        // Grant the first request and link the others.
        assert!(lock.release_lock());
        assert_eq!(pagers[0].as_mut().try_poll(), Ok(true));
        let poison = {
            let lock = lock.clone();
            spawn(move || assert!(lock.poison_lock()))
        };
        // Clear the poison, push another request, and cancel a poisoned one by overwriting it.
        while !lock.clear_poison() {
            assert!(lock.is_locked(Relaxed) || lock.is_poisoned(Relaxed));
            yield_now();
        }
        assert!(lock.try_lock().is_ok());
        push_entry(&*lock, pagers[4].wait_queue(), Opcode::Exclusive);
        pagers[2].set(Pager::default());
        poison.join().unwrap();
        assert_eq!(pagers[1].as_mut().try_poll(), Ok(false));
        assert_eq!(pagers[3].as_mut().try_poll(), Ok(false));
        assert!(lock.release_lock());
        assert_eq!(pagers[4].as_mut().try_poll(), Ok(true));
    });
}
