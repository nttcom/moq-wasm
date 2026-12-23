# [XS] Fix the error log message in `NamespaceRoutes::withdraw_track`

Next: change `"failed to register track route"` at `services/relay/src/modules/cascading/namespace_routes.rs:195` to `"failed to withdraw track route"` (or `"failed to reconcile track route"`).

## Goal

A failure during track-route withdrawal logs the operation that failed. Today `withdraw_track` (lines 185-198), called from withdrawal and cleanup paths, logs `"failed to register track route"` when `reconcile_track` returns an error.
