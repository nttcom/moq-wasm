# [XS] Retry a `check.sh` instance that finds the Apalache port taken

Next: in `docs/architecture/moqt/models/check.sh:21`, retry an instance whose output has `Failed to bind to address 0.0.0.0/0.0.0.0:8822`.

## Goal

A `check.sh` run never reports `got error` for an instance that passes alone. On 2026-12-17, two of three runs of `check.sh track_follower.qnt` failed one instance this way: the previous instance's Apalache server still held port 8822.
