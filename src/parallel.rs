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
