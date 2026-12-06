//@ build
//@ stderr: empty

#![feature(decl_macro)]

#![allow(unused)]

pub(crate) type Result<T, E = ()> = ::std::result::Result<T, E>;

macro m() {
    struct A;
    trait I {
        fn f(&self) -> A { A }
    }
    impl I for () {
        fn f(&self) -> A { A }
    }
}

// A constructor named through a type alias.
macro type_dependent() {
    fn g() -> crate::Result<()> {
        crate::Result::Ok(())
    }
}

type_dependent!();

// A constructor whose generic argument is a type of the macro.
macro generic_arg() {
    struct S;
    let _ = core::marker::PhantomData::<S>;
}

fn f() {
    m!();
}

#[test]
fn test() {
    generic_arg!();
}
