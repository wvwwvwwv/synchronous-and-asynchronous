use std::pin::pin;
use std::time::Instant;

use criterion::{Criterion, criterion_group, criterion_main};
use saa::{Pager, Semaphore};

fn acquire_release(c: &mut Criterion) {
    c.bench_function("Semaphore: acquire-release", |b| {
        b.iter(|| {
            let semaphore = Semaphore::default();
            semaphore.acquire_sync();
            assert!(semaphore.release());
        });
    });
}

fn acquire_acquire_release_release(c: &mut Criterion) {
    c.bench_function("Semaphore: acquire-acquire-release-release", |b| {
        b.iter(|| {
            let semaphore = Semaphore::default();
            semaphore.acquire_sync();
            semaphore.acquire_sync();
            assert!(semaphore.release());
            assert!(semaphore.release());
        });
    });
}

fn acquire_many_release_many(c: &mut Criterion) {
    c.bench_function("Semaphore: acquire-many-release-many", |b| {
        b.iter(|| {
            let semaphore = Semaphore::default();
            semaphore.acquire_many_sync(11);
            assert!(semaphore.release_many(11));
        });
    });
}

fn register_drop_pager(c: &mut Criterion) {
    c.bench_function("Semaphore: register-drop-pager", |b| {
        b.iter_custom(|iters| {
            let semaphore = Semaphore::default();
            assert!(semaphore.acquire_many_sync(Semaphore::MAX_PERMITS));
            let mut waiting = pin!(Pager::default());
            assert!(semaphore.register_pager(&mut waiting, 1, true));
            let start = Instant::now();
            for _ in 0..iters {
                // Queue another pager and cancel it by dropping it.
                let mut cancelled = pin!(Pager::default());
                assert!(semaphore.register_pager(&mut cancelled, 1, false));
            }
            let elapsed = start.elapsed();
            assert!(semaphore.release());
            assert_eq!(waiting.poll_sync(), Ok(()));
            assert!(semaphore.release_many(Semaphore::MAX_PERMITS));
            elapsed
        });
    });
}

criterion_group!(
    semaphore,
    acquire_release,
    acquire_acquire_release_release,
    acquire_many_release_many,
    register_drop_pager,
);
criterion_main!(semaphore);
