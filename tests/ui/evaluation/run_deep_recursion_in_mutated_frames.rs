//@ run: exit 2
//@ stderr: empty

//! From `opt-level=1`, substitutions share stack slots, so the recursion fits the 2 MiB stack of a test thread; overflow checks stay on.

fn nest(rest: &[u8], w: u64) -> u64 {
    let Some((_, rest)) = rest.split_first() else { return w };
    let a = w * 3 + 1;
    let b = a % 7 + w / 2;
    nest(rest, (a ^ b) & 0xff)
}

#[test]
fn test() {
    assert!(nest(&[0; 4_000], 1) < 256);
}

#[test] #[should_panic] fn overflow_checks_stay_on() { nest(&[0], u64::MAX); }
