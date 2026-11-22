use std::pin::pin;
use std::sync::Arc;
use std::sync::atomic::Ordering::Relaxed;
use std::task::{Context, Poll, Wake, Waker};

use loom::sync::atomic::{AtomicBool, AtomicUsize};
use loom::thread::{spawn, yield_now};

use crate::gate;
use crate::lock::Mode;
use crate::{Barrier, Gate, Lock, Pager, Semaphore};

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
fn barrier() {
    for is_sync in [false, true] {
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
                if is_sync {
                    barrier_clone.wait_sync_with(begin_wait);
                } else {
                    let mut next = pin!(barrier_clone.wait_async_with(begin_wait));
                    let mut cx = Context::from_waker(Waker::noop());
                    while next.as_mut().poll(&mut cx).is_pending() {
                        assert_eq!(calls_clone.load(Relaxed), 1);
                        yield_now();
                    }
                }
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
fn barrier_cancel_during_completion() {
    for count in [3, 4] {
        loom::model(move || {
            let barrier = Arc::new(Barrier::with_count(count));
            let arrived = Arc::new(AtomicBool::new(false));
            let cancel = Arc::new(AtomicBool::new(false));
            let thread = {
                let barrier = barrier.clone();
                let arrived = arrived.clone();
                let cancel = cancel.clone();
                spawn(move || {
                    let mut first = Box::pin(barrier.wait_async());
                    let mut cx = Context::from_waker(Waker::noop());
                    assert!(first.as_mut().poll(&mut cx).is_pending());
                    arrived.store(true, std::sync::atomic::Ordering::Release);
                    while !cancel.load(std::sync::atomic::Ordering::Acquire) {
                        yield_now();
                    }
                    drop(first);
                })
            };
            while !arrived.load(std::sync::atomic::Ordering::Acquire) {
                yield_now();
            }
            let mut cx = Context::from_waker(Waker::noop());
            let mut second = Box::pin(barrier.wait_async());
            assert!(second.as_mut().poll(&mut cx).is_pending());
            cancel.store(true, std::sync::atomic::Ordering::Release);
            let mut third = Box::pin(barrier.wait_async());
            let mut last = Box::pin(barrier.wait_async());
            let result = if count == 4 {
                assert!(third.as_mut().poll(&mut cx).is_pending());
                thread.join().unwrap();
                assert_eq!(barrier.count(Relaxed), 1);
                last.as_mut().poll(&mut cx)
            } else {
                let result = last.as_mut().poll(&mut cx);
                thread.join().unwrap();
                result
            };
            assert_eq!(result, Poll::Ready(true));
            assert_eq!(second.as_mut().poll(&mut cx), Poll::Ready(false));
            let next_count = barrier.count(Relaxed);
            if count == 4 {
                assert_eq!(third.as_mut().poll(&mut cx), Poll::Ready(false));
                assert_eq!(next_count, 3);
            } else {
                // Cancellation before detachment shrinks the next round; cancellation afterward does not.
                assert!(next_count == 2 || next_count == 3);
            }
        });
    }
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
            assert!(semaphore.register_pager(&mut pager, 9, false));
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
        assert!(lock.register_pager(&mut writer.as_mut(), Mode::Exclusive, false));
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
