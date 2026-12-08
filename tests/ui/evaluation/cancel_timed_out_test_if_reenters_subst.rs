//@ print-mutations
//@ run: exit 3
//@ stdout
//@ stderr: empty
//@ mutation-operators: bool_expr_negate
//@ run-flags: -v --exhaustive

//! No thread can be stopped from outside, so a timed-out test thread is cancelled when it reenters a substitution point;
//! otherwise it would run on into the code of the next mutation, a mix of two mutants that changes over time.

use std::sync::atomic::{self, AtomicBool};

static FIRST_MUTATION_NOT_CANCELLED_AFTER_REENTRY: AtomicBool = AtomicBool::new(false);

fn needs_cancellation(in_new_thread: Option<()>) {
    // NOTE: The loop runs in a thread that the test starts, which the run must cancel with its test.
    //       A boxed job keeps the spawn out of the call graph, so that the mutations are not unsafe.
    if let Some(()) = in_new_thread {
        return std::thread::spawn(Box::new(|| needs_cancellation(None)) as Box<dyn FnOnce() + Send>).join().unwrap();
    }

    #[mutest::ignore]
    FIRST_MUTATION_NOT_CANCELLED_AFTER_REENTRY.store(false, atomic::Ordering::SeqCst);

    loop {
        // NOTE: The first mutation makes the loop endless; the sleep keeps it under the loop limit until the timeout.
        std::thread::sleep(std::time::Duration::from_millis(1));
        if true {
            // NOTE: A lingering thread that the run did not cancel runs the original code once the second mutation
            //       is active, and enters this block, which the assertion of the second mutation then sees.
            #[mutest::ignore]
            FIRST_MUTATION_NOT_CANCELLED_AFTER_REENTRY.store(true, atomic::Ordering::SeqCst);

            break;
        }
    }
}

#[test]
fn test1() {
    needs_cancellation(Some(()));
}

fn trigger_second_mutation() {
    // NOTE: This `if false` both triggers a second mutation (which we use to assert the cancellation),
    //       and ensures that the assertion does not happen during the profiling run.
    if false {
        assert_first_mutation_cancelled()
    }
}

#[mutest::skip]
fn assert_first_mutation_cancelled() {
    // NOTE: The assertion holds only if the first mutation was cancelled, so the second mutation, which ran
    //       with no interruption from the first, stays undetected.
    assert_eq!(false, FIRST_MUTATION_NOT_CANCELLED_AFTER_REENTRY.load(atomic::Ordering::SeqCst));
}

#[test]
fn test2() {
    trigger_second_mutation();
}
