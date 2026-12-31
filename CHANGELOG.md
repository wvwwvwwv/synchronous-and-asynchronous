# Changelog

## 5.7.0

* Identical to 5.6.12, version bumped since changes in 5.6.12 semantically alter internal behavior.

## 5.6.12

* More protection against misused primitives in unsafe code: [`#11`](https://codeberg.org/wvwwvwwv/synchronous-and-asynchronous/pulls/11) by [`earnifysu`](https://github.com/earnifysu).

## 5.6.11

* Fix a null-pointer dereference: [`#10`](https://codeberg.org/wvwwvwwv/synchronous-and-asynchronous/pulls/10) by [`earnifysu`](https://github.com/earnifysu).
* Optimize `Future` cancellation: [`#9`](https://codeberg.org/wvwwvwwv/synchronous-and-asynchronous/pulls/9) by [`earnifysu`](https://github.com/earnifysu).

## 5.6.10

* Minimize spin-backoff in a wait queue.

## 5.6.9

* Reduce asynchronous spin-backoff from 32us to 1us.

## 5.6.8

* Optimize wait queue handling: [`#8`](https://codeberg.org/wvwwvwwv/synchronous-and-asynchronous/pulls/8) by [`earnifysu`](https://github.com/earnifysu).

## 5.6.7 

* Fix `Future` cancellation deadlocks when a waker notification or `Waker::drop` cancels another waiter.

## 5.6.6

* More const functions.

## 5.6.5

* Fix `Barrier` future cancellation behavior.
* Allow `Barrier` counts to decrease after cancellation.
* Harden `Waker` panic handling.
* Minor doc updates.

## 5.6.4

* Minor doc updates.

## 5.6.3

* Fix `Gate::reset` to restore the controlled state.
* Fix pager cancellation cleanup after failed acquisition.

## 5.6.2

* More aggressive use of the wait queue.

## 5.6.1

* Refactor the spin-backoff code.

## 5.6.0

* API update: `Lock::try_*` methods return `Result<(), TryLockError>`.

## 5.5.2

* Minor doc updates.

## 5.5.1

* Better OOM handling.

## 5.5.0

* Switch to a duration-based spin-backoff implementation.

## 5.4.10

* Micro-adjustment to lock waiting conditions.

## 5.4.7 - 5.4.9

* Optimize `Pager`.

## 5.4.6

* Add support for `MIRIFLAGS="-Zmiri-strict-provenance"`.

## 5.4.4 - 5.4.5

* Optimize result polling by using `spin_loop()`.

## 5.4.3

* Use `spin_loop()`.

## 5.4.2

* Migrate to [`codeberg`](https://codeberg.org/wvwwvwwv/synchronous-and-asynchronous).

## 5.4.1

* Optimize `Future` sizes.

## 5.4.0

* Add support for [`lock_api`](https://crates.io/crates/lock_api) to `Lock`.

## 5.3.3

* Minor optimization.

## 5.3.2

* Optimize `Lock::try_*` methods.

## 5.3.1

* Micro-optimization.

## 5.3.0

* API update: remove the `Config` API.
* Adjust the spin-backoff strategy to outperform `std::sync::Mutex` when mildly contended.

## 5.2.0

* API update: add `Config`.

## 5.1.0

* API update: add `Barrier`.

## 5.0.0

* Separate `lock::Mode::Wait` into `WaitExclusive` and `WaitShared`.

## 4.4.0

* Add `lock::Mode::Wait`.

## 4.3.2

* Minor `Future` size reduction.

## 4.3.1

* Fix a bug in `Pager::try_poll`.

## 4.3.0

* Remove `Pager::is_sync`.
* All `Pager` methods need a pinned reference.
* `Pager::poll*` methods return the result only once, and further calls without re-registering the `Pager` will return an error.

## 4.2.0

* Remove the 128B alignment requirement for `WaitQueue`.

## 4.1.0

* API update for the `Pager` API: `Pager` is now explicitly `!Unpin`, and `poll_async` replaces direct `await` calls.

## 4.0.0

* Add the `Pager` API for all synchronization primitives.
* `Semaphore::acquire_many*` methods return `false` if the specified count is greater than the maximum allowed.

## 3.3.0

* Reduce the size of asynchronous tasks in general.

## 3.2.1

* Minor optimization.

## 3.2.0

* Remove internal use of `Mutex` in the wait queue.

## 3.1.0

* Add `gate::Pager::try_poll`.

## 3.0.4

* Inline trivial methods.

## 3.0.2 - 3.0.3

* Fix the `failure` load ordering when the lock is deliberately poisoned, the gate is open/sealed, or the semaphore is closed after an event.

## 3.0.1

* Minor improvements to documentation and metadata.

## 3.0.0

* Add a poisoned state to `saa::Lock`.
* Add `*_with` methods for notifying when a thread enters a wait queue.

## 2.0.0

* New synchronization primitive: `saa::Gate`.

## 1.1.0

* Fix a hang issue when an asynchronous task is dropped before completion.
* Work in progress: `saa::Gate`.

## 1.0.1

* Minor optimization.

## 1.0.0

* Stabilize.

## 0.4.0

* Update API.

## 0.3.0

* Stabilize.

## 0.2.0

* Update API.

## 0.1.0

* Initial release.
