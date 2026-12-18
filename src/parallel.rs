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
