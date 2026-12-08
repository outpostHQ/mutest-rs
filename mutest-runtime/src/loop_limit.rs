//! The loop limit: after the reference run, a run of a loop of mutated code that passes a hundred times the longest run of
//! that loop in the reference run, and 2^24 iterations more, ends its test as timed out, before an endless loop fills the memory.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicU8, Ordering::Relaxed};
use std::thread;

/// One loop: one more than the exponent of the largest power of two of iterations that one of its runs reached in the
/// reference run, or zero.
#[derive(Debug, Default)]
pub struct LoopRecord(AtomicU8);

impl LoopRecord {
    pub const fn new() -> Self { Self(AtomicU8::new(0)) }
}

/// The loops of the crate, from the end of the reference run on; until then, the loops record their runs.
static LIMITED: OnceLock<&'static [LoopRecord]> = OnceLock::new();

/// A run of a loop may take this many times the iterations of its record, and `SLACK` iterations more.
const FACTOR: u64 = 100;
const SLACK: u64 = 1 << 24;

/// Counts an iteration of a run of the loop of `record`, and tells whether the test of this thread goes on.
/// Inlined even in unoptimized builds, as each iteration of a loop of mutated code calls it.
#[inline(always)]
pub fn loop_goes_on(runs: &mut u64, record: &'static LoopRecord) -> bool {
    *runs = runs.wrapping_add(1);
    if runs.is_power_of_two() { reached(*runs, record, LIMITED.get().is_some()); }
    crate::is_test_thread_active()
}

/// A run of a loop reached `runs` iterations, a power of two: the reference run records it, and a later run checks it.
#[cold]
fn reached(runs: u64, record: &LoopRecord, limited: bool) {
    let limit = limit(record.0.load(Relaxed));
    if !limited { record.0.fetch_max((runs.trailing_zeros() as u8).saturating_add(1), Relaxed); } else if runs > limit && !thread::panicking() { stop(limit) }
}

/// Ends a run of a loop past its `limit`, and its test as timed out, wherever the panic of this thread goes.
pub(crate) fn stop(limit: u64) -> ! {
    crate::test_runner::pass_loop_limit();
    panic!("a run of a loop passed the loop limit of {limit} iterations")
}

/// The iterations that one run of a loop may take.
fn limit(record: u8) -> u64 {
    record.checked_sub(1).map_or(0, |exp| 1u64 << exp).saturating_mul(FACTOR).saturating_add(SLACK)
}

/// Ends the reference run: from now on, the runs of `loops` are held to their limits. A process that did not run the
/// reference run takes the records of the process that did, as `recorded` wrote them.
pub(crate) fn limit_loops(loops: &'static [LoopRecord], recorded: Option<&str>) {
    for (record, exp) in loops.iter().zip(recorded.into_iter().flat_map(str::bytes)) { record.0.store(exp.saturating_sub(b'0').min(64), Relaxed); }
    let _ = LIMITED.set(loops);
}

/// The records of the loops, one character each, once the runs of the loops are held to their limits.
pub(crate) fn recorded() -> Option<String> {
    LIMITED.get().map(|loops| loops.iter().map(|record| char::from(b'0'.saturating_add(record.0.load(Relaxed)))).collect())
}

#[cfg(test)]
mod tests {
    use std::panic;

    use super::*;

    #[test]
    fn a_run_may_take_a_hundred_times_its_record_and_2_to_the_24_iterations_more() {
        assert_eq!([0, 1, 11, 64].map(limit), [SLACK, 100 + SLACK, 102_400 + SLACK, u64::MAX]);
    }

    #[test]
    fn the_reference_run_records_the_longest_run_and_a_later_run_past_its_limit_panics() {
        let record = LoopRecord::new();
        for runs in [4, 1 << 10, 2] { reached(runs, &record, false); }
        assert_eq!(record.0.load(Relaxed), 11);
        reached(1 << 16, &record, true);
        reached(SLACK, &LoopRecord::new(), true);
        let stopped = panic::catch_unwind(|| reached(1 << 25, &record, true)).unwrap_err();
        assert_eq!(stopped.downcast_ref::<String>().map(String::as_str), Some("a run of a loop passed the loop limit of 16879616 iterations"));
        assert_eq!(record.0.load(Relaxed), 11);
    }

    #[test]
    fn another_process_takes_the_records_of_the_reference_run() {
        let loops: &'static [LoopRecord] = Box::leak(Box::new([LoopRecord::new(), LoopRecord::new(), LoopRecord::new()]));
        let (mut runs, mut other) = (0, 0);
        assert!((0..5).all(|_| loop_goes_on(&mut runs, &loops[1])) && loop_goes_on(&mut other, &loops[2]));
        limit_loops(loops, None);
        assert_eq!(recorded().as_deref(), Some("031"));
        let taken: &'static [LoopRecord] = Box::leak(Box::new([LoopRecord::new(), LoopRecord::new()]));
        limit_loops(taken, Some("3z"));
        assert_eq!(taken.iter().map(|record| record.0.load(Relaxed)).collect::<Vec<_>>(), [3, 64]);
    }
}
