//! Every error a declaration reports at compile time, as the compiler shows
//! it: one case per file under `compile-fail/`, beside the output it expects.
//! `TRYBUILD=overwrite cargo test -p arora-module --test compile_fail`
//! rewrites the expected output after a deliberate change.

#[test]
fn declaration_errors() {
    let cases = trybuild::TestCases::new();
    cases.compile_fail("tests/compile-fail/*.rs");
    // These errors quote the operating system, and expect Unix's wording.
    #[cfg(unix)]
    cases.compile_fail("tests/compile-fail/unix/*.rs");
}
