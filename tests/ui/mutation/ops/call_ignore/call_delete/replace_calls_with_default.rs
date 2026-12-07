//@ print-mutations
//@ build
//@ stdout
//@ stderr: empty
//@ mutation-operators: call_delete

#![allow(unused)]

struct S<T> {
    v: usize,
    t: T,
}

impl<T: Default> Default for S<T> {
    fn default() -> Self {
        Self { v: 0, t: Default::default() }
    }
}

fn f() {
    fn with_capacity(_: ()) -> S<usize> {
        S { v: 0, t: 1 }
    }

    let _ = (with_capacity(()), String::with_capacity(h(1_usize).v));

    fn h<T>(t: T) -> S<T> {
        S { v: 0, t }
    }

    let _ = h(1_i32);
    let _ = h(&mut false);
}

#[test]
fn test() {
    f();
}
