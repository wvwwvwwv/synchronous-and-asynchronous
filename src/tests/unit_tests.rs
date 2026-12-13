use std::cell::Cell;
use std::future::Future;
#[cfg(feature = "lock_api")]
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::pin::{Pin, pin};
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering::{Relaxed, Release};
use std::sync::{Arc, Barrier as ThreadBarrier, Mutex as StdMutex};
use std::task::{Context, Poll, Wake, Waker};
use std::thread;
use std::time::Duration;

#[cfg(feature = "lock_api")]
use futures::executor::block_on;

use crate::sync_primitive::SyncPrimitive;
use crate::wait_queue::WaitQueue;
use crate::{Barrier, Gate, Lock, Pager, Semaphore, gate, lock};
#[cfg(feature = "lock_api")]
use crate::{Mutex, RwLock, lock_async as lock_mutex_async, read_async, write_async};

fn join_threads(threads: Vec<thread::JoinHandle<()>>) {
    for thread in threads {
        thread.join().unwrap();
    }
}

async fn join_tasks(tasks: Vec<tokio::task::JoinHandle<()>>) {
    for task in tasks {
        task.await.unwrap();
    }
}

#[test]
fn future_sizes_and_debug_names() {
    assert_eq!(size_of::<Barrier>(), size_of::<usize>());
    let lock = Lock::default();
    let barrier = Barrier::default();
    let semaphore = Semaphore::default();
    let gate = Gate::default();

    for (name, size, limit) in [
        ("lock", size_of_val(&lock.lock_async()), 168),
        ("lock_with", size_of_val(&lock.lock_async_with(|| {})), 168),
        ("share", size_of_val(&lock.share_async()), 168),
        (
            "share_with",
            size_of_val(&lock.share_async_with(|| {})),
            168,
        ),
        ("barrier", size_of_val(&barrier.wait_async()), 208),
        (
            "barrier_with",
            size_of_val(&barrier.wait_async_with(|| {})),
            208,
        ),
        ("acquire", size_of_val(&semaphore.acquire_async()), 208),
        (
            "acquire_with",
            size_of_val(&semaphore.acquire_async_with(|| {})),
            208,
        ),
        (
            "acquire_many",
            size_of_val(&semaphore.acquire_many_async(1)),
            208,
        ),
        (
            "acquire_many_with",
            size_of_val(&semaphore.acquire_many_async_with(1, || {})),
            208,
        ),
        ("enter", size_of_val(&gate.enter_async()), 208),
        (
            "enter_with",
            size_of_val(&gate.enter_async_with(|| {})),
            208,
        ),
    ] {
        assert!(size <= limit, "{name}: {size} > {limit}");
    }

    assert!(format!("{:?}", Lock::default()).starts_with("Lock {"));
    assert!(format!("{:?}", Barrier::with_count(1)).starts_with("Barrier {"));
    assert!(format!("{:?}", Semaphore::default()).starts_with("Semaphore {"));
}

#[cfg_attr(miri, ignore = "Tokio is not compatible with Miri")]
#[tokio::test(flavor = "multi_thread", worker_threads = 16)]
async fn lock_async() {
    let num_tasks = 64;
    let check = Arc::new(AtomicUsize::new(0));
    let lock = Arc::new(Lock::default());

    lock.lock_async().await;
    check.fetch_add(usize::MAX, Relaxed);

    let mut tasks = Vec::new();
    for i in 0..num_tasks {
        let check = check.clone();
        let lock = lock.clone();
        tasks.push(tokio::spawn(async move {
            if i % 8 == 0 {
                assert!(lock.share_sync());
            } else {
                assert!(lock.share_async().await);
            }
            assert_ne!(check.fetch_add(1, Relaxed), usize::MAX);
            check.fetch_sub(1, Relaxed);
            assert!(lock.release_share());
            assert!(lock.share_async().await);
            assert!(lock.release_share());
        }));
    }

    tokio::time::sleep(Duration::from_millis(50)).await;
    check.fetch_sub(usize::MAX, Relaxed);
    assert!(lock.release_lock());

    join_tasks(tasks).await;

    assert_eq!(check.load(Relaxed), 0);

    lock.lock_async().await;
    assert!(lock.release_lock());
}

#[test]
fn lock_sync() {
    let num_threads = if cfg!(miri) {
        4
    } else {
        Lock::MAX_SHARED_OWNERS
    };
    let num_iters = if cfg!(miri) { 32 } else { 256 };
    let check = Arc::new(AtomicUsize::new(0));
    let lock = Arc::new(Lock::default());

    lock.lock_sync();
    check.fetch_add(usize::MAX, Relaxed);

    let mut threads = Vec::new();
    for _ in 0..num_threads {
        let check = check.clone();
        let lock = lock.clone();
        threads.push(thread::spawn(move || {
            for j in 0..num_iters {
                if j % 11 == 0 {
                    assert!(lock.lock_sync());
                    assert_eq!(check.fetch_add(usize::MAX, Relaxed), 0);
                    thread::sleep(Duration::from_micros(1));
                    check.fetch_sub(usize::MAX, Relaxed);
                    assert!(lock.release_lock());
                } else {
                    assert!(lock.share_sync());
                    assert!(check.fetch_add(1, Relaxed) < Lock::MAX_SHARED_OWNERS);
                    thread::sleep(Duration::from_micros(1));
                    check.fetch_sub(1, Relaxed);
                    assert!(lock.release_share());
                }
            }
        }));
    }

    thread::sleep(Duration::from_micros(1));
    check.fetch_sub(usize::MAX, Relaxed);
    assert!(lock.release_lock());

    join_threads(threads);

    assert_eq!(check.load(Relaxed), 0);
}

#[test]
fn lock_wait_queue() {
    let num_threads = 4;
    let mut semaphores = Vec::new();
    let check = Arc::new(AtomicUsize::new(0));
    let lock = Arc::new(Lock::default());

    lock.lock_sync();
    semaphores.resize_with(num_threads + 1, || Semaphore::with_permits(0));

    let mut threads = Vec::new();
    let semaphores = Arc::new(semaphores);
    for i in 0..num_threads {
        let semaphores = semaphores.clone();
        let check = check.clone();
        let lock = lock.clone();
        threads.push(thread::spawn(move || {
            semaphores[i].acquire_sync();
            lock.lock_sync_with(|| {
                semaphores[i + 1].release();
            });
            assert_eq!(check.fetch_add(1, Relaxed), i);
            lock.release_lock();
        }));
    }

    semaphores[0].release();
    semaphores[num_threads].acquire_sync();

    assert!(lock.release_lock());

    join_threads(threads);
}

#[test]
fn lock_sync_wait_and_poison() {
    let num_threads = if cfg!(miri) {
        4
    } else {
        Lock::MAX_SHARED_OWNERS
    };
    for poison in [false, true] {
        let barrier = Arc::new(Barrier::with_count(num_threads + 1));
        let lock = Arc::new(Lock::default());
        assert!(lock.lock_sync());

        let mut threads = Vec::new();
        for i in 0..num_threads {
            let barrier = barrier.clone();
            let lock = lock.clone();
            threads.push(thread::spawn(move || {
                let exclusive = i % 2 == 0;
                let begin_wait = || {
                    barrier.wait_sync();
                };
                let acquired = if exclusive {
                    lock.lock_sync_with(begin_wait)
                } else {
                    lock.share_sync_with(begin_wait)
                };
                assert_eq!(acquired, !poison);
                if acquired {
                    assert!(if exclusive {
                        lock.release_lock()
                    } else {
                        lock.release_share()
                    });
                } else {
                    assert!(lock.is_poisoned(Relaxed));
                }
            }));
        }

        barrier.wait_sync();
        assert!(if poison {
            lock.poison_lock()
        } else {
            lock.release_lock()
        });
        join_threads(threads);
        if poison {
            let mut waited = false;
            assert!(!lock.lock_sync());
            assert!(!lock.share_sync());
            assert!(!lock.lock_sync_with(|| waited = true));
            assert!(!lock.share_sync_with(|| waited = true));
            assert!(!waited);
            assert!(lock.clear_poison());
        }
        assert!(lock.lock_sync());
        assert!(lock.release_lock());
    }
}

#[cfg_attr(miri, ignore = "Tokio is not compatible with Miri")]
#[tokio::test(flavor = "multi_thread", worker_threads = 16)]
async fn lock_async_wait_and_poison() {
    let num_tasks = 8;
    for poison in [false, true] {
        let waiting = Arc::new(AtomicUsize::new(num_tasks));
        let lock = Arc::new(Lock::default());
        assert!(lock.lock_sync());

        let mut tasks = Vec::new();
        for i in 0..num_tasks {
            let waiting = waiting.clone();
            let lock = lock.clone();
            tasks.push(tokio::spawn(async move {
                let exclusive = i % 2 == 0;
                let begin_wait = || {
                    waiting.fetch_sub(1, Relaxed);
                };
                let acquired = if exclusive {
                    lock.lock_async_with(begin_wait).await
                } else {
                    lock.share_async_with(begin_wait).await
                };
                assert_eq!(acquired, !poison);
                if acquired {
                    assert!(if exclusive {
                        lock.release_lock()
                    } else {
                        lock.release_share()
                    });
                } else {
                    assert!(lock.is_poisoned(Relaxed));
                }
            }));
        }

        while waiting.load(Relaxed) != 0 {
            tokio::task::yield_now().await;
        }
        assert!(if poison {
            lock.poison_lock()
        } else {
            lock.release_lock()
        });
        join_tasks(tasks).await;
        if poison {
            let mut waited = false;
            assert!(!lock.lock_async().await);
            assert!(!lock.share_async().await);
            assert!(!lock.lock_async_with(|| waited = true).await);
            assert!(!lock.share_async_with(|| waited = true).await);
            assert!(!waited);
            assert!(lock.clear_poison());
        }
        assert!(lock.lock_async().await);
        assert!(lock.release_lock());
    }
}

#[cfg_attr(miri, ignore = "Tokio is not compatible with Miri")]
#[tokio::test(flavor = "multi_thread", worker_threads = 16)]
async fn lock_pager() {
    let num_tasks = 8;
    let num_iters = 64;
    for wait_only in [false, true] {
        let check = Arc::new(AtomicUsize::new(0));
        let lock = Arc::new(Lock::default());
        let mut threads = Vec::new();
        let mut tasks = Vec::new();
        for i in 0..num_tasks {
            let check = check.clone();
            let lock = lock.clone();
            if i % (if wait_only { 4 } else { 2 }) == 0 {
                tasks.push(tokio::spawn(async move {
                    let mut pager = pin!(Pager::default());
                    for j in 0..num_iters {
                        let mode = if wait_only && j % 7 == 0 {
                            lock::Mode::Exclusive
                        } else {
                            lock::Mode::Shared
                        };
                        assert!(lock.register_pager(&mut pager, mode, false));
                        assert_eq!(pager.poll_async().await, Ok(true));
                        check.fetch_add(1, Relaxed);
                        assert!(if mode == lock::Mode::Exclusive {
                            lock.release_lock()
                        } else {
                            lock.release_share()
                        });
                    }
                }));
            } else {
                threads.push(thread::spawn(move || {
                    let mut pager = pin!(Pager::default());
                    let mode = if wait_only {
                        lock::Mode::WaitShared
                    } else {
                        lock::Mode::Exclusive
                    };
                    for _ in 0..num_iters {
                        assert!(lock.register_pager(&mut pager, mode, true));
                        assert_eq!(pager.poll_sync(), Ok(true));
                        check.fetch_add(1, Relaxed);
                        if !wait_only {
                            assert!(lock.release_lock());
                        }
                    }
                }));
            }
        }
        join_threads(threads);
        join_tasks(tasks).await;
        assert_eq!(check.load(Relaxed), num_iters * num_tasks);
    }
}

#[test]
fn lock_pager_wait() {
    let lock = Lock::default();

    assert!(lock.try_lock().is_ok());
    let mut pinned_pager_1 = pin!(Pager::default());
    let mut pinned_pager_2 = pin!(Pager::default());
    let mut pinned_pager_3 = pin!(Pager::default());
    assert!(lock.register_pager(&mut pinned_pager_1, lock::Mode::Shared, false));
    assert!(lock.register_pager(&mut pinned_pager_2, lock::Mode::WaitExclusive, false));
    assert!(lock.register_pager(&mut pinned_pager_3, lock::Mode::Exclusive, false));
    assert!(lock.release_lock());
    assert_eq!(pinned_pager_1.try_poll(), Ok(true));
    assert!(pinned_pager_2.try_poll().is_err());
    assert!(pinned_pager_3.try_poll().is_err());

    assert!(lock.release_share());
    assert_eq!(pinned_pager_2.try_poll(), Ok(true));
    assert_eq!(pinned_pager_3.try_poll(), Ok(true));

    assert!(lock.register_pager(&mut pinned_pager_2, lock::Mode::WaitShared, false));
    assert!(pinned_pager_2.try_poll().is_err());
    assert!(lock.poison_lock());
    assert_eq!(pinned_pager_2.try_poll(), Ok(false));
}

type BarrierWait<'b> = Pin<Box<dyn Future<Output = bool> + 'b>>;

fn barrier_waiters<'b>(
    barrier: &'b Barrier,
    count: usize,
    locked: bool,
    cx: &mut Context<'_>,
) -> Vec<BarrierWait<'b>> {
    let state = SyncPrimitive::state(barrier);
    if locked {
        state.store(
            state
                .load(Relaxed)
                .map_addr(|addr| addr | WaitQueue::LOCKED_FLAG),
            Release,
        );
    }
    let waiters = (0..count)
        .map(|_| {
            let mut waiter: BarrierWait<'b> = Box::pin(barrier.wait_async());
            assert!(waiter.as_mut().poll(cx).is_pending());
            waiter
        })
        .collect();
    if locked {
        state.store(
            state
                .load(Relaxed)
                .map_addr(|addr| addr & !WaitQueue::LOCKED_FLAG),
            Release,
        );
    }
    waiters
}

fn finish_barrier_round(barrier: &Barrier, waiters: Vec<BarrierWait<'_>>, cx: &mut Context<'_>) {
    assert!(barrier.wait_sync());
    for mut waiter in waiters {
        assert_eq!(waiter.as_mut().poll(cx), Poll::Ready(false));
    }
}

#[test]
fn barrier_cancellation() {
    let mut cx = Context::from_waker(Waker::noop());
    for (queued, cancelled, index) in [(1, 1, 0), (2, 1, 0), (2, 1, 1), (2, 2, 0)] {
        let barrier = Barrier::with_count(3);
        let mut waiters = barrier_waiters(&barrier, queued, true, &mut cx);
        for _ in 0..cancelled {
            drop(waiters.remove(index));
        }
        assert_eq!(barrier.count(Relaxed), 3 - queued);
        waiters.extend(barrier_waiters(&barrier, 2 - queued, false, &mut cx));
        finish_barrier_round(&barrier, waiters, &mut cx);
        let reduced = 3 - cancelled;
        assert_eq!(barrier.count(Relaxed), reduced);
        let next = barrier_waiters(&barrier, reduced - 1, false, &mut cx);
        finish_barrier_round(&barrier, next, &mut cx);
        assert_eq!(barrier.count(Relaxed), reduced);
    }

    let barrier = Barrier::with_count(3);
    let mut waiters = barrier_waiters(&barrier, 2, false, &mut cx);
    assert!(barrier.wait_sync());
    drop(waiters.remove(0));
    assert_eq!(waiters[0].as_mut().poll(&mut cx), Poll::Ready(false));
    assert_eq!(barrier.count(Relaxed), 3);

    let barrier = Barrier::with_count(0);
    let mut waiters = barrier_waiters(&barrier, 1, true, &mut cx);
    let calls = Cell::new(0);
    let mut waiting = Box::pin(barrier.wait_async_with(|| calls.set(calls.get() + 1)));
    assert!(waiting.as_mut().poll(&mut cx).is_pending());
    assert!(waiting.as_mut().poll(&mut cx).is_pending());
    assert_eq!(calls.get(), 1);
    drop(waiting);
    assert_eq!(barrier.count(Relaxed), 0);
    assert!(waiters[0].as_mut().poll(&mut cx).is_pending());
}

#[test]
fn barrier_sync() {
    let num_threads = if cfg!(miri) { 4 } else { Barrier::MAX_TASKS };
    let num_iters = if cfg!(miri) { 2 } else { 8 };
    let barrier = Arc::new(Barrier::with_count(num_threads));

    let mut threads = Vec::new();
    for _ in 0..num_threads {
        let barrier = barrier.clone();
        threads.push(thread::spawn(move || {
            for _ in 0..num_iters {
                debug_assert!(barrier.count(Relaxed) <= num_threads);
                barrier.wait_sync();
            }
            debug_assert!(barrier.count(Relaxed) <= num_threads);
        }));
    }

    join_threads(threads);
    assert_eq!(barrier.count(Relaxed), num_threads);
}

#[cfg_attr(miri, ignore = "Tokio is not compatible with Miri")]
#[tokio::test(flavor = "multi_thread", worker_threads = 16)]
async fn semaphore_async() {
    let num_tasks = 64;
    let check = Arc::new(AtomicUsize::new(0));
    let waiting = Arc::new(AtomicUsize::new(num_tasks));
    let semaphore = Arc::new(Semaphore::default());

    assert!(semaphore.acquire_many_sync(Semaphore::MAX_PERMITS));
    check.fetch_add(Semaphore::MAX_PERMITS, Relaxed);

    let mut tasks = Vec::new();
    for i in 0..num_tasks {
        let check = check.clone();
        let waiting = waiting.clone();
        let semaphore = semaphore.clone();
        tasks.push(tokio::spawn(async move {
            let permits = if i % 7 == 3 { 1 } else { 7 };
            let begin_wait = || {
                waiting.fetch_sub(1, Relaxed);
            };
            if permits == 1 {
                semaphore.acquire_async_with(begin_wait).await;
            } else {
                assert!(semaphore.acquire_many_async_with(permits, begin_wait).await);
            }
            assert!(check.fetch_add(permits, Relaxed) + permits <= Semaphore::MAX_PERMITS);
            check.fetch_sub(permits, Relaxed);
            assert!(semaphore.release_many(permits));

            if i % 8 == 0 {
                semaphore.acquire_sync();
            } else {
                semaphore.acquire_async().await;
            }
            assert!(check.fetch_add(1, Relaxed) < Semaphore::MAX_PERMITS);
            check.fetch_sub(1, Relaxed);
            assert!(semaphore.release());
        }));
    }

    // Every callback must run before releasing permits; do not rely on a startup sleep.
    while waiting.load(Relaxed) != 0 {
        tokio::task::yield_now().await;
    }
    check.fetch_sub(Semaphore::MAX_PERMITS - 11, Relaxed);
    assert!(semaphore.release_many(Semaphore::MAX_PERMITS - 11));

    tokio::time::sleep(Duration::from_millis(25)).await;
    check.fetch_sub(11, Relaxed);
    assert!(semaphore.release_many(11));

    join_tasks(tasks).await;
    assert_eq!(check.load(Relaxed), 0);
    assert!(semaphore.acquire_many_async(Semaphore::MAX_PERMITS).await);
    assert!(semaphore.release_many(Semaphore::MAX_PERMITS));
}

#[test]
fn semaphore_sync() {
    let num_threads = if cfg!(miri) {
        4
    } else {
        Semaphore::MAX_PERMITS
    };
    let num_iters = if cfg!(miri) { 32 } else { 256 };
    let check = Arc::new(AtomicUsize::new(0));
    let barrier = Arc::new(ThreadBarrier::new(num_threads + 1));
    let semaphore = Arc::new(Semaphore::default());

    assert!(semaphore.acquire_many_sync(Semaphore::MAX_PERMITS));
    check.fetch_add(Semaphore::MAX_PERMITS, Relaxed);

    let mut threads = Vec::new();
    for i in 0..num_threads {
        let check = check.clone();
        let barrier = barrier.clone();
        let semaphore = semaphore.clone();
        threads.push(thread::spawn(move || {
            for j in 0..num_iters {
                let permits = if j == 0 {
                    if i % 7 == 3 { 1 } else { 3 }
                } else {
                    i + 1
                };
                if j == 0 {
                    let begin_wait = || {
                        barrier.wait();
                    };
                    if permits == 1 {
                        semaphore.acquire_sync_with(begin_wait);
                    } else {
                        assert!(semaphore.acquire_many_sync_with(permits, begin_wait));
                    }
                } else {
                    assert!(semaphore.acquire_many_sync(permits));
                }
                assert!(check.fetch_add(permits, Relaxed) + permits <= Semaphore::MAX_PERMITS);
                thread::sleep(Duration::from_micros(1));
                check.fetch_sub(permits, Relaxed);
                assert!(semaphore.release_many(permits));
            }
        }));
    }

    barrier.wait();
    check.fetch_sub(Semaphore::MAX_PERMITS, Relaxed);
    assert!(semaphore.release_many(Semaphore::MAX_PERMITS));

    join_threads(threads);
    assert_eq!(check.load(Relaxed), 0);
}

#[cfg_attr(miri, ignore = "Tokio is not compatible with Miri")]
#[tokio::test(flavor = "multi_thread", worker_threads = 16)]
async fn semaphore_pager() {
    let num_tasks = 8;
    let num_iters = 64;
    let check = Arc::new(AtomicUsize::new(0));
    let semaphore = Arc::new(Semaphore::default());

    let mut threads = Vec::new();
    let mut tasks = Vec::new();
    for i in 0..num_tasks {
        let check = check.clone();
        let semaphore = semaphore.clone();
        if i % 2 == 0 {
            tasks.push(tokio::spawn(async move {
                let mut pinned_pager = pin!(Pager::default());
                assert!(!semaphore.register_pager(&mut pinned_pager, usize::MAX, false));
                for _ in 0..num_iters {
                    semaphore.register_pager(&mut pinned_pager, Semaphore::MAX_PERMITS, false);
                    assert_eq!(pinned_pager.poll_async().await, Ok(()));
                    check.fetch_add(1, Relaxed);
                    assert!(semaphore.release_many(Semaphore::MAX_PERMITS));
                }
            }));
        } else {
            threads.push(thread::spawn(move || {
                let mut pinned_pager = pin!(Pager::default());
                assert!(!semaphore.register_pager(&mut pinned_pager, usize::MAX, true));
                for _ in 0..num_iters {
                    semaphore.register_pager(&mut pinned_pager, Semaphore::MAX_PERMITS, true);
                    assert_eq!(pinned_pager.poll_sync(), Ok(()));
                    check.fetch_add(1, Relaxed);
                    assert!(semaphore.release_many(Semaphore::MAX_PERMITS));
                }
            }));
        }
    }

    join_threads(threads);
    join_tasks(tasks).await;

    assert_eq!(check.load(Relaxed), num_iters * num_tasks);
}

#[cfg_attr(miri, ignore = "Tokio is not compatible with Miri")]
#[tokio::test(flavor = "multi_thread", worker_threads = 16)]
async fn gate_async_and_pager() {
    for (num_tasks, num_iters, pager_mode) in [(64, 256, false), (8, 64, true)] {
        gate_workload(num_tasks, num_iters, pager_mode).await;
    }
}

#[test]
fn gate_sync() {
    let num_threads = if cfg!(miri) { 4 } else { 16 };
    let num_iters = if cfg!(miri) { 32 } else { 256 };
    let gate = Arc::new(Gate::default());

    let mut threads = Vec::new();
    for _ in 0..num_threads {
        let gate = gate.clone();
        threads.push(thread::spawn(move || {
            for _ in 0..num_iters {
                assert_eq!(gate.enter_sync(), Ok(gate::State::Controlled));
            }
        }));
    }

    let mut granted = 0;
    while granted != num_iters * num_threads {
        if let Ok(n) = gate.permit() {
            granted += n;
        }
    }
    assert_eq!(granted, num_iters * num_threads);

    join_threads(threads);
}

#[test]
fn gate_state_and_reset() {
    let mut cx = Context::from_waker(Waker::noop());
    for state in [gate::State::Open, gate::State::Sealed] {
        let gate = Gate::default();
        let expected = if state == gate::State::Open {
            gate.open();
            Ok(gate::State::Open)
        } else {
            gate.seal();
            Err(gate::Error::Sealed)
        };
        assert_eq!(gate.enter_sync(), expected);
        assert_eq!(
            pin!(gate.enter_async()).as_mut().poll(&mut cx),
            Poll::Ready(expected)
        );
        let mut waited = false;
        assert_eq!(gate.enter_sync_with(|| waited = true), expected);
        assert!(!waited);
        {
            let mut entering = pin!(gate.enter_async_with(|| waited = true));
            assert_eq!(entering.as_mut().poll(&mut cx), Poll::Ready(expected));
        }
        assert!(!waited);
        assert_eq!(gate.reset(), Some(state));
        assert_eq!(gate.state(Relaxed), gate::State::Controlled);
        assert_eq!(gate.reset(), None);
        let mut pager = pin!(Pager::default());
        assert!(gate.register_pager(&mut pager, true));
        assert_eq!(pager.try_poll(), Err(gate::Error::NotReady));
        assert_eq!(gate.permit(), Ok(1));
        assert_eq!(pager.poll_sync(), Ok(gate::State::Controlled));
    }
}

async fn gate_workload(num_tasks: usize, num_iters: usize, pager_mode: bool) {
    let check = Arc::new(AtomicUsize::new(0));
    let mut granted = 0;
    let gate = Arc::new(Gate::default());
    let mut threads = Vec::new();
    let mut tasks = Vec::new();
    for i in 0..num_tasks {
        let check = check.clone();
        let gate = gate.clone();
        if pager_mode && i % 2 != 0 {
            threads.push(thread::spawn(move || {
                let mut pager = pin!(Pager::default());
                for _ in 0..num_iters {
                    assert!(gate.register_pager(&mut pager, true));
                    assert_eq!(pager.poll_sync(), Ok(gate::State::Controlled));
                    check.fetch_add(1, Relaxed);
                }
            }));
        } else {
            tasks.push(tokio::spawn(async move {
                let mut pager = pin!(Pager::default());
                for _ in 0..num_iters {
                    let result = if pager_mode {
                        assert!(gate.register_pager(&mut pager, false));
                        pager.poll_async().await
                    } else {
                        gate.enter_async().await
                    };
                    assert_eq!(result, Ok(gate::State::Controlled));
                    check.fetch_add(1, Relaxed);
                }
            }));
        }
    }

    while granted != num_iters * num_tasks {
        let permitted = gate.permit().unwrap();
        granted += permitted;
        if permitted == 0 {
            tokio::task::yield_now().await;
        }
    }
    join_threads(threads);
    join_tasks(tasks).await;
    assert_eq!(check.load(Relaxed), num_iters * num_tasks);
    assert_eq!(granted, num_iters * num_tasks);
}

#[test]
fn pager_drop() {
    for is_sync in [false, true] {
        let lock = Lock::default();
        assert!(lock.lock_sync());
        thread::scope(|scope| {
            scope.spawn(|| {
                assert!(lock.lock_sync());
                assert!(lock.release_lock());
            });
            scope.spawn(|| {
                assert!(lock.share_sync());
                assert!(lock.release_share());
            });
            {
                let mut pager = pin!(Pager::default());
                assert!(lock.register_pager(&mut pager, lock::Mode::Exclusive, is_sync));
            }
            assert!(lock.release_lock());
        });
        assert!(lock.is_free(Relaxed));

        for mode in [lock::Mode::Exclusive, lock::Mode::Shared] {
            let mut pager = pin!(Pager::default());
            assert!(lock.register_pager(&mut pager, mode, is_sync));
        }
        assert!(lock.is_free(Relaxed));

        assert!(lock.try_lock().is_ok());
        {
            let mut pager = pin!(Pager::default());
            assert!(lock.register_pager(&mut pager, lock::Mode::Exclusive, is_sync));
            assert!(lock.poison_lock());
            assert!(lock.clear_poison());
            assert!(lock.try_lock().is_ok());
        }
        assert!(lock.is_locked(Relaxed));
        assert!(lock.release_lock());

        let semaphore = Semaphore::with_permits(0);
        thread::scope(|scope| {
            scope.spawn(|| {
                assert!(semaphore.acquire_many_sync(9));
                assert!(semaphore.release_many(9));
            });
            {
                let mut pager = pin!(Pager::default());
                assert!(semaphore.register_pager(&mut pager, 11, is_sync));
            }
            assert!(semaphore.release_many(Semaphore::MAX_PERMITS));
        });
        {
            let mut pager = pin!(Pager::default());
            assert!(semaphore.register_pager(&mut pager, 9, is_sync));
        }
        assert_eq!(semaphore.available_permits(Relaxed), Semaphore::MAX_PERMITS);
    }
}

#[cfg_attr(miri, ignore = "Tokio is not compatible with Miri")]
#[tokio::test(flavor = "multi_thread", worker_threads = 16)]
async fn lock_chaos() {
    let num_tasks = Lock::MAX_SHARED_OWNERS;
    let num_iters = 2048;
    let check = Arc::new(AtomicUsize::new(0));
    let lock = Arc::new(Lock::default());

    let mut threads = Vec::new();
    let mut tasks = Vec::new();
    for i in 0..num_tasks {
        let check = check.clone();
        let lock = lock.clone();
        if i % 2 == 0 {
            tasks.push(tokio::spawn(async move {
                for j in 0..num_iters {
                    if j % 11 == 0 {
                        assert!(lock.lock_async().await);
                        assert_eq!(check.fetch_add(usize::MAX, Relaxed), 0);
                        check.fetch_sub(usize::MAX, Relaxed);
                        assert!(lock.release_lock());
                    } else {
                        assert!(lock.share_async().await);
                        assert!(check.fetch_add(1, Relaxed) < Lock::MAX_SHARED_OWNERS);
                        check.fetch_sub(1, Relaxed);
                        assert!(lock.release_share());
                    }
                }
            }));
        } else {
            threads.push(thread::spawn(move || {
                for j in 0..num_iters {
                    if j % 7 == 3 {
                        let mut pinned_pager = pin!(Pager::default());
                        lock.register_pager(&mut pinned_pager, lock::Mode::Exclusive, j % 2 == 0);
                    } else if j % 11 == 0 {
                        assert!(lock.lock_sync());
                        assert_eq!(check.fetch_add(usize::MAX, Relaxed), 0);
                        check.fetch_sub(usize::MAX, Relaxed);
                        assert!(lock.release_lock());
                    } else {
                        assert!(lock.share_sync());
                        assert!(check.fetch_add(1, Relaxed) < Lock::MAX_SHARED_OWNERS);
                        check.fetch_sub(1, Relaxed);
                        assert!(lock.release_share());
                    }
                }
            }));
        }
    }

    join_threads(threads);
    join_tasks(tasks).await;

    assert!(!lock.is_poisoned(Relaxed));
    assert_eq!(check.load(Relaxed), 0);
}

#[cfg_attr(miri, ignore = "Tokio is not compatible with Miri")]
#[tokio::test(flavor = "multi_thread", worker_threads = 16)]
async fn barrier_chaos() {
    let num_tasks = 16;
    let num_iters = 2048;
    let check = Arc::new(AtomicUsize::new(0));
    let barrier = Arc::new(Barrier::with_count(num_tasks));

    let mut threads = Vec::new();
    let mut tasks = Vec::new();
    for i in 0..num_tasks {
        let check = check.clone();
        let barrier = barrier.clone();
        if i % 2 == 0 {
            tasks.push(tokio::spawn(async move {
                for i in 0..num_iters {
                    debug_assert_eq!(check.load(Relaxed), i);
                    if barrier.wait_async().await {
                        check.fetch_add(1, Release);
                    }
                    barrier.wait_async().await;
                }
            }));
        } else {
            threads.push(thread::spawn(move || {
                for i in 0..num_iters {
                    debug_assert_eq!(check.load(Relaxed), i);
                    if barrier.wait_sync() {
                        check.swap(i + 1, Release);
                    }
                    barrier.wait_sync();
                }
            }));
        }
    }

    join_threads(threads);
    join_tasks(tasks).await;

    assert_eq!(check.load(Relaxed), num_iters);
}

#[cfg_attr(miri, ignore = "Tokio is not compatible with Miri")]
#[tokio::test(flavor = "multi_thread", worker_threads = 16)]
async fn semaphore_chaos() {
    let num_tasks = Semaphore::MAX_PERMITS;
    let num_iters = 2048;
    let check = Arc::new(AtomicUsize::new(0));
    let semaphore = Arc::new(Semaphore::default());

    let mut threads = Vec::new();
    let mut tasks = Vec::new();
    for i in 0..num_tasks {
        let check = check.clone();
        let semaphore = semaphore.clone();
        if i % 2 == 0 {
            tasks.push(tokio::spawn(async move {
                assert!(!semaphore.acquire_many_async(usize::MAX).await);
                for _ in 0..num_iters {
                    assert!(semaphore.acquire_many_async(i + 1).await);
                    assert!(check.fetch_add(i + 1, Relaxed) + i < Semaphore::MAX_PERMITS);
                    check.fetch_sub(i + 1, Relaxed);
                    assert!(semaphore.release_many(i + 1));
                }
            }));
        } else {
            threads.push(thread::spawn(move || {
                assert!(!semaphore.acquire_many_sync(usize::MAX));
                for j in 0..num_iters {
                    if j % 7 == 1 {
                        let mut pinned_pager = pin!(Pager::default());
                        assert!(semaphore.register_pager(&mut pinned_pager, 27, j % 2 == 0));
                    } else {
                        assert!(semaphore.acquire_many_sync(i + 1));
                        assert!(check.fetch_add(i + 1, Relaxed) + i < Semaphore::MAX_PERMITS);
                        check.fetch_sub(i + 1, Relaxed);
                        assert!(semaphore.release_many(i + 1));
                    }
                }
            }));
        }
    }

    join_threads(threads);
    join_tasks(tasks).await;

    assert_eq!(check.load(Relaxed), 0);
}

#[cfg_attr(miri, ignore = "Tokio is not compatible with Miri")]
#[tokio::test(flavor = "multi_thread", worker_threads = 16)]
async fn gate_chaos() {
    let num_tasks = 16;
    let num_iters = 2048;
    let check = Arc::new(AtomicUsize::new(0));
    let mut granted = 0;
    let gate = Arc::new(Gate::default());

    let mut threads = Vec::new();
    let mut tasks = Vec::new();
    for i in 0..num_tasks {
        let check = check.clone();
        let gate = gate.clone();
        if i % 2 == 0 {
            tasks.push(tokio::spawn(async move {
                for _ in 0..num_iters {
                    match gate.enter_async().await {
                        Ok(_) => {
                            check.fetch_add(1, Relaxed);
                        }
                        Err(gate::Error::Sealed) => break,
                        Err(e) => assert_eq!(e, gate::Error::SpuriousFailure),
                    }
                }
            }));
        } else {
            threads.push(thread::spawn(move || {
                for j in 0..num_iters {
                    if j % 7 == 5 {
                        let mut pinned_pager = pin!(Pager::default());
                        if i % 3 == 0 {
                            assert!(gate.register_pager(&mut pinned_pager, false));
                        } else {
                            assert!(gate.register_pager(&mut pinned_pager, true));
                            if pinned_pager.try_poll().is_ok() {
                                assert_eq!(
                                    pinned_pager.poll_sync(),
                                    Err(gate::Error::NotRegistered)
                                );
                            }
                        }
                    } else {
                        match gate.enter_sync() {
                            Ok(_) => {
                                check.fetch_add(1, Relaxed);
                            }
                            Err(gate::Error::Sealed) => break,
                            Err(e) => assert_eq!(e, gate::Error::SpuriousFailure),
                        }
                    }
                }
            }));
        }
    }

    while granted < num_iters / 2 {
        if let Ok(n) = gate.permit() {
            granted += n;
        }
    }
    gate.seal();

    join_threads(threads);
    join_tasks(tasks).await;

    assert!(check.load(Relaxed) <= granted);
}

#[cfg(feature = "lock_api")]
#[test]
fn poisoned_raw_lock() {
    let mutex = Mutex::new(0);
    unsafe {
        assert!(mutex.raw().lock_sync());
        assert!(mutex.raw().poison_lock());
    }
    assert!(catch_unwind(AssertUnwindSafe(|| mutex.lock())).is_err());
    assert!(catch_unwind(AssertUnwindSafe(|| { block_on(lock_mutex_async(&mutex)) })).is_err());

    let rwlock = RwLock::new(0);
    unsafe {
        assert!(rwlock.raw().lock_sync());
        assert!(rwlock.raw().poison_lock());
    }
    assert!(catch_unwind(AssertUnwindSafe(|| rwlock.read())).is_err());
    assert!(catch_unwind(AssertUnwindSafe(|| rwlock.write())).is_err());
    assert!(catch_unwind(AssertUnwindSafe(|| { block_on(read_async(&rwlock)) })).is_err());
    assert!(catch_unwind(AssertUnwindSafe(|| { block_on(write_async(&rwlock)) })).is_err());
}

type Request = Pin<Box<dyn Future<Output = ()> + Send>>;
type Case = (Request, Request, Box<dyn FnOnce()>, Box<dyn FnOnce()>);

/// Cancels another waiter from a notification callback or its destructor.
struct CancelOther {
    victim: StdMutex<Option<Request>>,
    cancelled: Arc<AtomicUsize>,
    on_drop: bool,
}

impl CancelOther {
    #[inline]
    fn cancel(&self) {
        let victim = self.victim.lock().unwrap().take();
        if let Some(victim) = victim {
            drop(victim);
            self.cancelled.fetch_add(1, Relaxed);
        }
    }
}

impl Wake for CancelOther {
    #[inline]
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    #[inline]
    fn wake_by_ref(self: &Arc<Self>) {
        if !self.on_drop {
            self.cancel();
        }
    }
}

impl Drop for CancelOther {
    #[inline]
    fn drop(&mut self) {
        if self.on_drop {
            self.cancel();
        }
    }
}

#[inline]
fn pending(mut request: Request, cx: &mut Context<'_>) -> Request {
    assert!(request.as_mut().poll(cx).is_pending());
    request
}

fn lock_case(poison: bool, sync_victim: bool, finished: &Arc<AtomicUsize>) -> Case {
    let lock = Arc::new(Lock::new());
    assert!(lock.lock_sync());
    let victim_lock = lock.clone();
    let notifier_lock = lock.clone();
    let complete_lock = lock.clone();
    let finished = finished.clone();
    (
        Box::pin(async move {
            if sync_victim {
                let mut pager = pin!(Pager::default());
                assert!(victim_lock.register_pager(&mut pager, lock::Mode::Shared, true));
                // Cancellation drops a synchronous entry without consuming its granted result.
                std::future::pending::<()>().await;
            } else {
                assert_eq!(victim_lock.share_async().await, !poison);
                if !poison {
                    assert!(victim_lock.release_share());
                }
            }
        }),
        Box::pin(async move {
            assert_eq!(notifier_lock.share_async().await, !poison);
            if !poison {
                assert!(notifier_lock.release_share());
            }
            finished.fetch_add(1, Relaxed);
        }),
        Box::new(move || {
            assert!(if poison {
                complete_lock.poison_lock()
            } else {
                complete_lock.release_lock()
            });
        }),
        Box::new(move || {
            if poison {
                assert!(lock.is_poisoned(Relaxed));
                assert!(lock.clear_poison());
            }
            assert!(lock.is_free(Relaxed));
            assert!(!lock.release_share());
        }),
    )
}

#[test]
fn cancel_completed_acquisition() {
    for shared in [false, true] {
        for poison in [false, true] {
            let lock = Lock::new();
            assert!(lock.lock_sync());
            let mut acquire: Pin<Box<dyn Future<Output = bool> + '_>> = if shared {
                Box::pin(lock.share_async())
            } else {
                Box::pin(lock.lock_async())
            };
            let mut cx = Context::from_waker(Waker::noop());
            assert!(acquire.as_mut().poll(&mut cx).is_pending());
            if poison {
                assert!(lock.poison_lock());
            } else {
                assert!(lock.release_lock());
            }
            drop(acquire);
            if poison {
                assert!(lock.clear_poison());
            }
            assert!(lock.is_free(Relaxed));
            assert!(lock.lock_sync());
            assert!(lock.release_lock());
        }
    }
}

#[test]
fn concurrent_cancellation() {
    for _ in 0..if cfg!(miri) { 2 } else { 64 } {
        let lock = Arc::new(Lock::new());
        assert!(lock.lock_sync());
        let mut first = Box::pin(Pager::default());
        let mut second = Box::pin(Pager::default());
        let mut survivor = Box::pin(Pager::default());
        for pager in [&mut first, &mut second, &mut survivor] {
            assert!(lock.register_pager(&mut pager.as_mut(), lock::Mode::Shared, false));
        }
        let release = {
            let lock = lock.clone();
            thread::spawn(move || assert!(lock.release_lock()))
        };
        drop(first);
        drop(second);
        release.join().unwrap();
        assert_eq!(survivor.as_mut().try_poll(), Ok(true));
        assert!(lock.release_share());
        assert!(!lock.release_share());
        assert!(lock.is_free(Relaxed));
    }
}

#[test]
fn unbounded_gate() {
    let count = if cfg!(miri) { 4 } else { 4096 };
    let gate = Arc::new(Gate::new());
    let victim_gate = gate.clone();
    let mut noop_cx = Context::from_waker(Waker::noop());
    let victim = pending(
        Box::pin(async move {
            let _ = victim_gate.enter_async().await;
        }),
        &mut noop_cx,
    );
    let mut pagers: Vec<_> = (0..count).map(|_| Box::pin(Pager::default())).collect();
    for pager in &mut pagers {
        assert!(gate.register_pager(&mut pager.as_mut(), false));
    }
    let cancelled = Arc::new(AtomicUsize::new(0));
    let waker = Waker::from(Arc::new(CancelOther {
        victim: StdMutex::new(Some(victim)),
        cancelled: cancelled.clone(),
        on_drop: false,
    }));
    let mut notifier = Box::pin(gate.enter_async());
    assert!(
        notifier
            .as_mut()
            .poll(&mut Context::from_waker(&waker))
            .is_pending()
    );
    assert_eq!(gate.permit(), Ok(count + 2));
    assert_eq!(cancelled.load(Relaxed), 1);
    assert!(notifier.as_mut().poll(&mut noop_cx).is_ready());
    for pager in &mut pagers {
        assert!(pager.as_mut().try_poll().is_ok());
    }
    assert_eq!(gate.permit(), Ok(0));
}

#[test]
fn mixed_completion() {
    for modes in [
        [true; 5],
        [false; 5],
        [true, false, true, false, true],
        [false, true, false, true, false],
    ] {
        let lock = Lock::new();
        assert!(lock.lock_sync());
        let mut pagers: Vec<_> = modes.iter().map(|_| Box::pin(Pager::default())).collect();
        for (pager, is_sync) in pagers.iter_mut().zip(modes) {
            assert!(lock.register_pager(&mut pager.as_mut(), lock::Mode::Shared, is_sync));
        }
        assert!(lock.release_lock());
        for pager in &mut pagers {
            assert_eq!(pager.as_mut().try_poll(), Ok(true));
            assert!(lock.release_share());
        }
        assert!(lock.is_free(Relaxed));
        assert!(!lock.release_share());

        let semaphore = Semaphore::with_permits(0);
        let mut pagers: Vec<_> = modes.iter().map(|_| Box::pin(Pager::default())).collect();
        for (pager, is_sync) in pagers.iter_mut().zip(modes) {
            assert!(semaphore.register_pager(&mut pager.as_mut(), 1, is_sync));
        }
        assert!(semaphore.release_many(modes.len()));
        for pager in &mut pagers {
            assert_eq!(pager.as_mut().try_poll(), Ok(()));
        }
        assert_eq!(semaphore.available_permits(Relaxed), 0);
        assert!(semaphore.release_many(modes.len()));
        assert_eq!(semaphore.available_permits(Relaxed), modes.len());
    }
}

#[test]
fn mixed_poison_and_gate_completion() {
    for modes in [
        [true; 5],
        [false; 5],
        [true, false, true, false, true],
        [false, true, false, true, false],
    ] {
        let lock = Lock::new();
        assert!(lock.lock_sync());
        let mut pagers: Vec<_> = modes.iter().map(|_| Box::pin(Pager::default())).collect();
        for (pager, is_sync) in pagers.iter_mut().zip(modes) {
            assert!(lock.register_pager(&mut pager.as_mut(), lock::Mode::Shared, is_sync));
        }
        assert!(lock.poison_lock());
        for pager in &mut pagers {
            assert_eq!(pager.as_mut().try_poll(), Ok(false));
        }
        assert!(lock.clear_poison());
        assert!(lock.is_free(Relaxed));

        for action in 0..4 {
            let gate = Gate::new();
            let mut pagers: Vec<_> = modes.iter().map(|_| Box::pin(Pager::default())).collect();
            for (pager, is_sync) in pagers.iter_mut().zip(modes) {
                assert!(gate.register_pager(&mut pager.as_mut(), is_sync));
            }
            let (count, expected) = match action {
                0 => (gate.permit().unwrap(), Ok(gate::State::Controlled)),
                1 => (gate.reject().unwrap(), Err(gate::Error::Rejected)),
                2 => (gate.seal().1, Err(gate::Error::Sealed)),
                _ => (gate.open().1, Ok(gate::State::Open)),
            };
            assert_eq!(count, modes.len());
            for pager in &mut pagers {
                assert_eq!(pager.as_mut().try_poll(), expected);
            }
        }
    }
}

#[test]
fn cancel_sync_poison_notification() {
    for on_drop in [false, true] {
        let finished = Arc::new(AtomicUsize::new(0));
        let cancelled = Arc::new(AtomicUsize::new(0));
        let (victim, notifier, complete, check) = lock_case(true, true, &finished);
        let mut cx = Context::from_waker(Waker::noop());
        let victim = pending(victim, &mut cx);
        let waker = Waker::from(Arc::new(CancelOther {
            victim: StdMutex::new(Some(victim)),
            cancelled: cancelled.clone(),
            on_drop,
        }));
        let mut notifier = pending(notifier, &mut Context::from_waker(&waker));
        drop(waker);
        complete();
        assert_eq!(cancelled.load(Relaxed), 1);
        assert!(notifier.as_mut().poll(&mut cx).is_ready());
        assert_eq!(finished.load(Relaxed), 1);
        drop(notifier);
        check();
    }
}

#[test]
fn mixed_barrier_completion() {
    for num_threads in [1, 2] {
        let barrier = Arc::new(Barrier::with_count(5));
        let ready = Arc::new(ThreadBarrier::new(num_threads + 1));
        let threads: Vec<_> = (0..num_threads)
            .map(|_| {
                let barrier = barrier.clone();
                let ready = ready.clone();
                thread::spawn(move || {
                    assert!(!barrier.wait_sync_with(|| {
                        ready.wait();
                    }));
                })
            })
            .collect();
        let mut cx = Context::from_waker(Waker::noop());
        let waiters = barrier_waiters(&barrier, 4 - num_threads, false, &mut cx);
        ready.wait();
        finish_barrier_round(&barrier, waiters, &mut cx);
        join_threads(threads);
        assert_eq!(barrier.count(Relaxed), 5);
    }
}

#[test]
fn cancel_recursive() {
    for primitive in [
        "lock",
        "mixed",
        "poison",
        "semaphore",
        "gate",
        "reject",
        "seal",
        "open",
        "barrier",
    ] {
        for on_drop in [false, true] {
            let mut noop_cx = Context::from_waker(Waker::noop());
            let finished = Arc::new(AtomicUsize::new(0));
            let cancelled = Arc::new(AtomicUsize::new(0));
            let (victim, notifier, complete, check): Case = match primitive {
                "lock" | "poison" | "mixed" => {
                    lock_case(primitive == "poison", primitive == "mixed", &finished)
                }
                "semaphore" => {
                    let semaphore = Arc::new(Semaphore::with_permits(0));
                    let victim_semaphore = semaphore.clone();
                    let notifier_semaphore = semaphore.clone();
                    let complete_semaphore = semaphore.clone();
                    let finished = finished.clone();
                    (
                        Box::pin(async move {
                            victim_semaphore.acquire_async().await;
                            assert!(victim_semaphore.release());
                        }),
                        Box::pin(async move {
                            notifier_semaphore.acquire_async().await;
                            assert!(notifier_semaphore.release());
                            finished.fetch_add(1, Relaxed);
                        }),
                        Box::new(move || assert!(complete_semaphore.release_many(2))),
                        Box::new(move || assert_eq!(semaphore.available_permits(Relaxed), 2)),
                    )
                }
                "gate" | "reject" | "seal" | "open" => {
                    let gate = Arc::new(Gate::new());
                    let victim_gate = gate.clone();
                    let notifier_gate = gate.clone();
                    let complete_gate = gate.clone();
                    let finished = finished.clone();
                    let rejected = primitive == "reject" || primitive == "seal";
                    (
                        Box::pin(async move {
                            let _ = victim_gate.enter_async().await;
                        }),
                        Box::pin(async move {
                            assert_eq!(notifier_gate.enter_async().await.is_err(), rejected);
                            finished.fetch_add(1, Relaxed);
                        }),
                        Box::new(move || match primitive {
                            "gate" => assert_eq!(complete_gate.permit(), Ok(2)),
                            "reject" => assert_eq!(complete_gate.reject(), Ok(2)),
                            "seal" => assert_eq!(complete_gate.seal().1, 2),
                            "open" => assert_eq!(complete_gate.open().1, 2),
                            _ => unreachable!(),
                        }),
                        Box::new(move || assert_eq!(gate.open().1, 0)),
                    )
                }
                "barrier" => {
                    let barrier = Arc::new(Barrier::with_count(3));
                    let victim_barrier = barrier.clone();
                    let notifier_barrier = barrier.clone();
                    let complete_barrier = barrier.clone();
                    let finished = finished.clone();
                    (
                        Box::pin(async move {
                            assert!(!victim_barrier.wait_async().await);
                        }),
                        Box::pin(async move {
                            assert!(!notifier_barrier.wait_async().await);
                            finished.fetch_add(1, Relaxed);
                        }),
                        Box::new(move || assert!(complete_barrier.wait_sync())),
                        Box::new(move || assert_eq!(barrier.count(Relaxed), 3)),
                    )
                }
                _ => panic!("unknown primitive: {primitive}"),
            };
            let victim = pending(victim, &mut noop_cx);
            let waker = Waker::from(Arc::new(CancelOther {
                victim: StdMutex::new(Some(victim)),
                cancelled: cancelled.clone(),
                on_drop,
            }));
            let mut notifier = pending(notifier, &mut Context::from_waker(&waker));

            // The notification now holds the only reference to `CancelOther`.
            drop(waker);
            complete();
            assert_eq!(cancelled.load(Relaxed), 1);
            assert!(notifier.as_mut().poll(&mut noop_cx).is_ready());
            assert_eq!(finished.load(Relaxed), 1);
            drop(notifier);
            check();
        }
    }
}
