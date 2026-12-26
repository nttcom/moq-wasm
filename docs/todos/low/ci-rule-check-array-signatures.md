# [XS] Find Rust functions with an array type in their signature

Next: in `rust_functions` (`.github/scripts/check-repo-rules.py:276`), skip a `;` inside brackets when looking for the end of a signature, and add a case to `.github/scripts/test_check_repo_rules.py`.

## Goal

A function on a paused clock whose signature has a type such as `[u8; 4]` passes the fixed-wait rule. Today the `;` makes the script take it for a declaration without a body, so its `sleep` is reported.
