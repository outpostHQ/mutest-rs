//@ build
//@ stderr: empty

#![feature(stdarch_arm_feature_detection)]

#[cfg(test)]
mod tests {
    // A `use` item whose `cfg` attribute holds keeps a synthetic trace attribute of the compiler.
    #[cfg(test)]
    use std::fmt::Write;

    thread_local! {
        static TLS: () = Default::default();
    }

    #[test]
    fn test_builtins() {
        println!("{:?}, {:?}, {:?}", 3, 2, Some(1));
        let _ = format!("abc.{}", 0);

        assert_eq!(1, 1);
        assert!(true, "assert macro");
        if false { unreachable!("unreachable macro"); }
        if false { panic!("panic macro"); }

        let _ = matches!(Some(1), None);

        let mut text = String::new();
        write!(text, "{}", 1).unwrap();
        assert_eq!("1", text);

        #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
        let _sse2 = is_x86_feature_detected!("sse2");
        #[cfg(target_arch = "arm")]
        let _aes = std::arch::is_arm_feature_detected!("aes");
        #[cfg(target_arch = "aarch64")]
        let _aes = std::arch::is_aarch64_feature_detected!("aes");
    }
}
