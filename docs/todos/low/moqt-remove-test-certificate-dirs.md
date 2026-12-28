# [XS] Delete the certificate directory of each moqt test

Next: return a guard from `crates/moqt/src/modules/test_support.rs:140` that removes the directory `unique_cert_dir` names when the test ends.

## Goal

`cargo test -p moqt` leaves no `moqt-test-*` directory in the system temp directory.
Today every test that starts a server leaves one; a shared build machine had about 120,000 of them.
