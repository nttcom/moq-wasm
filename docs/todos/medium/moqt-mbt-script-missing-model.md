# [XS] Fail the model replay script when a model file does not exist

Next: check that `$file` is readable before the loop that ends at `docs/architecture/moqt/models/mbt.sh:34`.

## Goal

`mbt.sh missing.qnt` exits non-zero. Today `awk` fails inside the process substitution, whose status `set -e` does not see, so the script replays nothing and exits 0.
