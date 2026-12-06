//@ run: exit 2
//@ stderr: empty

//! Unmutated, the recursion needs well under the 2 MiB stack of a libtest thread; mutated, each frame keeps the locals of each substitution.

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
