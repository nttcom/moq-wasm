# [XS] Delete the certificate directory of each broadcast and robotics test

Next: remove the directory made at `crates/broadcast/src/test_support.rs:126` and `crates/robotics/src/robot/test_support.rs:101` when the test ends, as `temporary_cert_dir` in `crates/moqt/src/modules/test_support.rs` does.

## Goal

`cargo test -p broadcast -p robotics` leaves no `broadcast-test-*` or `robotics-test-*` directory in the system temp directory.
