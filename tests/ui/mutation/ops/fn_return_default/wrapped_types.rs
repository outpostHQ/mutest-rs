//@ print-mutations
//@ build
//@ stdout
//@ stderr: empty
//@ mutation-operators: fn_return_default

// The crate does not name `std`, so no returned value may name it.
#![no_std]
extern crate alloc;
use alloc::{string::String, vec, vec::Vec};

// `Result` does not implement `Default`, so its `Ok` variant is returned instead.
fn a_result(name: &str) -> Result<String, String> {
    Ok(String::from(name))
}

fn a_unit_result(x: u32) -> Result<(), String> {
    let _ = x;
    Ok(())
}

// The inner type's own values are wrapped in turn, rather than only its default.
fn a_result_bool(x: u32) -> Result<bool, String> {
    Ok(x > 2)
}

fn an_option(x: u32) -> Option<u32> {
    Some(x)
}

fn a_vec(x: u32) -> Vec<u32> {
    vec![x]
}

struct NoDefault(u32);

// Nothing can be returned without running the body, so the function is left alone.
fn no_default(x: u32) -> NoDefault {
    NoDefault(x)
}

#[test]
fn test() {
    assert_eq!(a_result("a").unwrap(), "a");
    assert!(a_unit_result(1).is_ok());
    assert!(a_result_bool(3).unwrap());
    assert_eq!(an_option(1), Some(1));
    assert_eq!(a_vec(1), vec![1]);
    assert_eq!(no_default(1).0, 1);
}
