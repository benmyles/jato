//! Collect every worker before accepting a parallel check or write.
use std::thread::ScopedJoinHandle;

/// An empty lane can mean success (no differences, no stale outputs). A
/// missing lane must instead invalidate the operation. Join even the workers
/// after a failure so a second panic cannot escape through thread::scope.
pub fn join_all<T>(handles: Vec<ScopedJoinHandle<'_, T>>) -> Option<Vec<T>> {
    let mut results = Vec::with_capacity(handles.len());
    let mut failed = false;
    for handle in handles {
        match handle.join() {
            Ok(value) => results.push(value),
            Err(_) => failed = true,
        }
    }
    (!failed).then_some(results)
}

/// Run a check whose workers claim their own ranges from a shared queue.
/// The caller takes a share. If a helper cannot start, the other workers
/// still drain the queue. A panic can lose an already claimed range, so
/// discard the whole check on any panic, including one in the caller.
pub fn share<T: Send>(
    threads: usize,
    work: impl Fn() -> T + Sync + std::panic::RefUnwindSafe,
) -> Option<Vec<T>> {
    std::thread::scope(|scope| {
        let mut helpers = Vec::with_capacity(threads.saturating_sub(1));
        for _ in 1..threads {
            let Ok(worker) = std::thread::Builder::new().spawn_scoped(scope, &work) else {
                break;
            };
            helpers.push(worker);
        }
        let own = std::panic::catch_unwind(&work);
        let mut results = join_all(helpers)?;
        results.push(own.ok()?);
        Some(results)
    })
}

/// Make `count` things on several threads and take them on this one, one
/// after the other in their order. No more than `ahead` are begun beyond
/// the one that is taken next, so that few of them exist at a time. What
/// nobody has begun, or a helper gave up on, is made by the caller.
pub fn in_order<T: Send>(
    count: usize,
    threads: usize,
    ahead: usize,
    make: impl Fn(usize) -> T + Sync,
    mut take: impl FnMut(T),
) {
    use std::collections::BTreeMap;
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
    struct State<T> {
        next: usize,
        taken: usize,
        made: BTreeMap<usize, Option<T>>,
    }
    let state = Mutex::new(State {
        next: 0,
        taken: 0,
        made: BTreeMap::new(),
    });
    let changed = Condvar::new();
    let lock = || state.lock().unwrap_or_else(PoisonError::into_inner);
    let wait = |guard: MutexGuard<'_, State<T>>| {
        // Nothing here is left half done by a panic.
        drop(changed.wait(guard).unwrap_or_else(PoisonError::into_inner));
    };
    let help = || {
        loop {
            let at = loop {
                let mut now = lock();
                if now.next >= count {
                    return;
                }
                if now.next <= now.taken + ahead {
                    now.next += 1;
                    break now.next - 1;
                }
                wait(now);
            };
            let made = catch_unwind(AssertUnwindSafe(|| make(at))).ok();
            lock().made.insert(at, made);
            changed.notify_all();
        }
    };
    // Helpers wait for the caller to go on. Nobody may, if it panics.
    struct Leaving<F: Fn()>(F);
    impl<F: Fn()> Drop for Leaving<F> {
        fn drop(&mut self) {
            self.0();
        }
    }
    std::thread::scope(|scope| {
        let _leaving = Leaving(|| {
            lock().next = count;
            changed.notify_all();
        });
        for _ in 1..threads.min(count) {
            if std::thread::Builder::new()
                .spawn_scoped(scope, help)
                .is_err()
            {
                break;
            }
        }
        for at in 0..count {
            let made = loop {
                let mut now = lock();
                now.taken = at;
                if let Some(made) = now.made.remove(&at) {
                    break made;
                }
                if now.next == at {
                    now.next += 1;
                    break None;
                }
                wait(now);
            };
            changed.notify_all();
            take(made.unwrap_or_else(|| make(at)));
        }
    });
}

/// Preserve position when each worker supplies a consecutive slice.
pub fn join_chunks<T>(handles: Vec<ScopedJoinHandle<'_, Vec<T>>>) -> Option<Vec<T>> {
    let chunks = join_all(handles)?;
    let mut values = Vec::with_capacity(chunks.iter().map(Vec::len).sum());
    for chunk in chunks {
        values.extend(chunk);
    }
    Some(values)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;

    #[test]
    fn the_caller_checks_inputs_and_no_failed_range_counts_as_verified() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let caller = thread::current().id();
        let count = AtomicUsize::new(0);
        let workers = share(4, || {
            count.fetch_add(1, Ordering::Relaxed);
            thread::current().id()
        })
        .unwrap();
        assert_eq!(count.load(Ordering::Relaxed), workers.len());
        assert!(workers.contains(&caller));
        assert_eq!(share(1, || thread::current().id()).unwrap(), [caller]);
        assert!(share(3, || assert_ne!(thread::current().id(), caller)).is_none());
        assert!(share(3, || assert_eq!(thread::current().id(), caller)).is_none());
    }

    #[test]
    fn things_made_ahead_are_taken_in_order_by_the_caller() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::time::Duration;
        let caller = thread::current().id();
        for (count, threads, ahead) in [(0, 4, 4), (1, 4, 0), (100, 1, 8), (100, 4, 0), (300, 8, 8)]
        {
            let made = AtomicUsize::new(0);
            let mut taken = 0;
            in_order(
                count,
                threads,
                ahead,
                |at| {
                    if at % 7 == 0 {
                        thread::sleep(Duration::from_micros(300));
                    }
                    made.fetch_add(1, Ordering::SeqCst);
                    (at, thread::current().id())
                },
                |(at, _)| {
                    assert_eq!(thread::current().id(), caller);
                    assert_eq!(at, taken);
                    // The one that is taken, and those begun beyond it.
                    assert!(made.load(Ordering::SeqCst) <= taken + 1 + ahead.max(1));
                    taken += 1;
                },
            );
            assert_eq!((taken, made.into_inner()), (count, count));
        }
    }

    #[test]
    fn what_a_helper_gives_up_on_is_made_by_the_caller() {
        let caller = thread::current().id();
        let mut taken = Vec::new();
        in_order(
            40,
            4,
            8,
            |at| {
                assert!(at % 3 != 0 || thread::current().id() == caller, "gave up");
                at
            },
            |at| taken.push(at),
        );
        assert_eq!(taken, (0..40).collect::<Vec<_>>());
        // Helpers that wait for the caller are let go when it panics.
        let ended = std::panic::catch_unwind(|| {
            in_order(
                1000,
                4,
                2,
                |at| at,
                |at| assert!(at < 5, "the caller gave up"),
            );
        });
        assert!(ended.is_err());
    }

    #[test]
    fn failed_workers_cannot_report_a_clean_check_or_shift_positional_results() {
        for failures in [0, 1, 2] {
            let results = thread::scope(|scope| {
                join_chunks(
                    (0..4)
                        .map(|i| {
                            scope.spawn(move || {
                                assert!(i == 0 || i > failures, "injected worker failure");
                                vec![i]
                            })
                        })
                        .collect(),
                )
            });
            if failures == 0 {
                assert_eq!(results.unwrap(), [0, 1, 2, 3]);
            } else {
                assert!(results.is_none());
            }
        }
    }
}
