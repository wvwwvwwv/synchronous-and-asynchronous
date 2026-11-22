# Synchronous and Asynchronous Synchronization Primitives

[![Cargo](https://img.shields.io/crates/v/saa)](https://crates.io/crates/saa)
![Crates.io](https://img.shields.io/crates/l/saa)

Word-sized low-level synchronization primitives providing both asynchronous and synchronous interfaces.

## Features

- No heap allocation.
- No hidden global variables.
- Provides both asynchronous and synchronous interfaces.
- [`lock_api`](https://crates.io/crates/lock_api) support: `features = ["lock_api"]`.
- [`Loom`](https://github.com/tokio-rs/loom) support: `features = ["loom"]`.

## Lock

`saa::Lock` is a low-level shared-exclusive lock providing both asynchronous and synchronous interfaces. Synchronous locking methods such as `lock_sync` and `share_sync` can be used simultaneously with their asynchronous counterparts `lock_async` and `share_async`. `saa::Lock` implements an allocation-free fair wait queue shared between both synchronous and asynchronous methods. `try_lock`, `try_share`, and the `WaitExclusive`/`WaitShared` pager modes can bypass fair queuing.

```rust
use std::pin::pin;

use futures::executor::block_on;
use futures::future::join;
use futures::poll;

use saa::{Lock, TryLockError};

// At most `62` concurrent shared owners are allowed.
assert_eq!(Lock::MAX_SHARED_OWNERS, 62);

let lock = Lock::default();

assert!(lock.try_lock().is_ok());
assert_eq!(lock.try_lock(), Err(TryLockError::WouldBlock));
assert_eq!(lock.try_share(), Err(TryLockError::WouldBlock));

assert!(!lock.release_share());
assert!(lock.release_lock());

assert!(lock.lock_sync());

// `Lock` can be poisoned.
assert!(lock.poison_lock());
assert!(!lock.lock_sync());
assert!(lock.clear_poison());

block_on(async {
    assert!(lock.lock_sync());
    let mut share = pin!(lock.share_async());
    assert!(poll!(share.as_mut()).is_pending());
    let (acquired, released) = join(share, async { lock.release_lock() }).await;
    assert!(acquired);
    assert!(released);
    assert!(lock.release_share());

    assert!(lock.lock_sync());
    let mut acquire = pin!(lock.lock_async());
    assert!(poll!(acquire.as_mut()).is_pending());
    let (acquired, released) = join(acquire, async { lock.release_lock() }).await;
    assert!(acquired);
    assert!(released);
    assert!(lock.release_lock());
});
```

### [`lock_api`](https://crates.io/crates/lock_api) support

The `lock_api` feature is automatically disabled when the `loom` feature is enabled since `loom` atomic types cannot be instantiated in const contexts.

```rust
#[cfg(all(feature = "lock_api", not(feature = "loom")))]
use std::pin::pin;

#[cfg(all(feature = "lock_api", not(feature = "loom")))]
use futures::executor::block_on;
#[cfg(all(feature = "lock_api", not(feature = "loom")))]
use futures::future::join;
#[cfg(all(feature = "lock_api", not(feature = "loom")))]
use futures::poll;

#[cfg(all(feature = "lock_api", not(feature = "loom")))]
use saa::{Mutex, RwLock, lock_async, read_async, write_async};

#[cfg(all(feature = "lock_api", not(feature = "loom")))]
fn example() {
    let mutex: Mutex<usize> = Mutex::new(0);
    let rwlock: RwLock<usize> = RwLock::new(0);

    let mut mutex_guard = mutex.lock();
    assert_eq!(*mutex_guard, 0);
    *mutex_guard += 1;
    assert_eq!(*mutex_guard, 1);
    drop(mutex_guard);

    let mut write_guard = rwlock.write();
    assert_eq!(*write_guard, 0);
    *write_guard += 1;
    drop(write_guard);

    let read_guard = rwlock.read();
    assert_eq!(*read_guard, 1);
    drop(read_guard);

    block_on(async {
        let guard = mutex.lock();
        let mut acquire = pin!(lock_async(&mutex));
        assert!(poll!(acquire.as_mut()).is_pending());
        let (mutex_guard, ()) = join(acquire, async move { drop(guard); }).await;
        assert_eq!(*mutex_guard, 1);
        drop(mutex_guard);

        let guard = rwlock.read();
        let mut acquire = pin!(write_async(&rwlock));
        assert!(poll!(acquire.as_mut()).is_pending());
        let (mut write_guard, ()) = join(acquire, async move { drop(guard); }).await;
        assert_eq!(*write_guard, 1);
        *write_guard += 1;
        drop(write_guard);

        let guard = rwlock.write();
        let mut acquire = pin!(read_async(&rwlock));
        assert!(poll!(acquire.as_mut()).is_pending());
        let (read_guard, ()) = join(acquire, async move { drop(guard); }).await;
        assert_eq!(*read_guard, 2);
        drop(read_guard);
    });
}

#[cfg(all(feature = "lock_api", not(feature = "loom")))]
example();
```

## Barrier

`saa::Barrier` waits until a specified number of tasks or threads have arrived before releasing them. It can be reused; release does not guarantee simultaneous execution. A count of zero never completes a wait.

Cancelling a queued arrival keeps its contribution to the current round, but reduces the number of arrivals required by subsequent rounds. Cancellation before arrival, while waiting for a round reset, or after the round's queue is detached does not reduce the round size.

```rust
use std::sync::Arc;
use std::thread;

use saa::Barrier;

// At most `63` concurrent tasks or threads can be synchronized.
assert_eq!(Barrier::MAX_TASKS, 63);

let barrier = Arc::new(Barrier::with_count(8));

let mut threads = Vec::new();

for _ in 0..8 {
    let barrier = barrier.clone();
    threads.push(thread::spawn(move || {
        for _ in 0..4 {
            barrier.wait_sync();
        }
    }));
}

for thread in threads {
    thread.join().unwrap();
}
```

## Semaphore

`saa::Semaphore` is a synchronization primitive that allows a fixed number of tasks or threads to concurrently access a resource.

```rust
use std::pin::pin;

use futures::executor::block_on;
use futures::future::join;
use futures::poll;

use saa::Semaphore;

// At most `63` tasks or threads can hold permits concurrently.
assert_eq!(Semaphore::MAX_PERMITS, 63);

let semaphore = Semaphore::default();

semaphore.acquire_many_sync(Semaphore::MAX_PERMITS - 1);

assert!(semaphore.try_acquire());
assert!(!semaphore.try_acquire());

assert!(semaphore.release());
assert!(!semaphore.release_many(Semaphore::MAX_PERMITS));
assert!(semaphore.release_many(Semaphore::MAX_PERMITS - 1));

block_on(async {
    assert!(semaphore.acquire_many_sync(Semaphore::MAX_PERMITS));
    let mut acquire = pin!(semaphore.acquire_async());
    assert!(poll!(acquire.as_mut()).is_pending());
    let ((), released) = join(acquire, async { semaphore.release() }).await;
    assert!(released);
    assert!(semaphore.release_many(Semaphore::MAX_PERMITS));
});
```

## Gate

`saa::Gate` is an unbounded barrier that can be opened or sealed manually as needed.

```rust
use std::sync::Arc;
use std::thread;

use saa::Gate;
use saa::gate::State;

let gate = Arc::new(Gate::default());

let mut threads = Vec::new();

for _ in 0..4 {
    let gate = gate.clone();
    threads.push(thread::spawn(move || {
        assert_eq!(gate.enter_sync(), Ok(State::Controlled));
    }));
}

let mut count = 0;
while count != 4 {
    if let Ok(n) = gate.permit() {
        count += n;
    }
}

for thread in threads {
    thread.join().unwrap();
}
```

## Pager

`saa::Pager` enables waiting for a resource to become available from anywhere in the program. Polling consumes a ready result; re-register before polling again. Dropping a registered pager cancels its request and releases any unacknowledged acquisition. After acknowledging a lock or semaphore acquisition, release the resource explicitly.

```rust
use std::pin::pin;

use saa::{Gate, Pager};
use saa::gate::State;

let gate = Gate::default();

let mut pinned_pager = pin!(Pager::default());

assert!(gate.register_pager(&mut pinned_pager, true));
assert_eq!(gate.open().1, 1);

assert_eq!(pinned_pager.poll_sync(), Ok(State::Open));
```

## Notes

Using synchronous methods in an asynchronous context may lead to deadlocks. Consider a scenario where an asynchronous runtime uses two threads to execute three tasks.

* ThreadId(0): `task-0: share-waiting / pending` || `task-1: "synchronous"-lock-waiting`.
* ThreadId(1): `task-2: release-lock / ready: wake up task-0` -> `task-2: lock-waiting / pending`.

In this example, `task-0` has logically acquired a shared lock after `task-2` releases it; however, it may remain in the task queue indefinitely depending on the task scheduling policy.

## [Changelog](https://codeberg.org/wvwwvwwv/synchronous-and-asynchronous/src/branch/main/CHANGELOG.md)
