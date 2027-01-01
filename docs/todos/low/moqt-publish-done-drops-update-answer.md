# [S] Answer a REQUEST_UPDATE that an early PUBLISH_DONE leaves pending

Next: at `crates/moqt/src/modules/moqt/version/draft18/request_streams/incoming.rs:223`, keep the task's pending update answers until the PUBLISH is answered, not returning at once.

## Goal

A PUBLISH, REQUEST_UPDATE and PUBLISH_DONE that all arrive before PUBLISH_OK is written still give the update its REQUEST_OK (draft-18 §10.9 has no exception).
Today the task returns and drops the answer. Only another implementation's publisher would notice; no media is lost.
