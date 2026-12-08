//@ run: exit 3
//@ stdout
//@ stderr: empty
//@ mutation-operators: bool_expr_negate
//@ run-flags: -v

//! A mutant that makes a loop endless times out at the loop limit, long before its timeout, also in a thread the test starts.
//! A loop that runs as long under a mutant as in the reference run, past the 2^24 iterations of any loop, goes on.

fn digits(mut i: u64) -> u32 {
    let mut turns = 0;
    for turn in 0..1_u64 << 25 { turns ^= turn; }
    let mut n = 0;
    // NOTE: The first mutation makes the loop endless.
    while i > 0 { n += 1; i /= 10; }
    // NOTE: The second mutation is detected after the long loop.
    if turns == 0 { n += 1; }
    n
}

#[test]
fn test() {
    // NOTE: A boxed job keeps the spawn out of the call graph, so that the mutations are not unsafe.
    assert_eq!(std::thread::spawn(Box::new(|| digits(0)) as Box<dyn FnOnce() -> u32 + Send>).join().unwrap(), 1);
}
