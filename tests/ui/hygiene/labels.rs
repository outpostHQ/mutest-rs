//@ build
//@ stderr: empty

#![feature(decl_macro)]

macro lifetime_hygiene($f:ident<$a:lifetime>) {
    #[allow(unused_lifetimes, dead_code)]
    fn $f<$a, 'a>() {
        let _: &'_ () = &();
        let _: &'static str = "";
    }
}

lifetime_hygiene!(f<'a>);

#[cfg(test)]
mod tests {
    #[test]
    fn test_label_hygiene() {
        macro label_hygiene($label:tt) {
            'label: loop {
                if false { continue 'label; }
                break $label;
            }
        }

        'label: loop {
            label_hygiene!('label);
        }
    }
}
