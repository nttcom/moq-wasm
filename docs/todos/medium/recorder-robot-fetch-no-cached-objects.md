# [S] Find why the recorder's FETCH of a robot track can find no cached objects

Next: rerun `node tests/browser-e2e/run-robot-teleop-e2e.mjs` on the moq-test VM under load until `examples/browser/tests/robot-teleop-e2e.spec.ts:100` fails, with relay and robot `DEBUG` logs, and note which track `services/recorder/src/relay.rs:144` (`fetch_cached`) asked for.

## Goal

`a MoQ room recording keeps the robot, the operator and the policy bot with their tracks` passes in every run.
On 2026-12-03 it failed once in CI: the robot's member ended with `peer rejected request 10 with InvalidRange: no cached objects in range`, so the recording failed. A rerun passed.

## Plan

Open question: did the robot's origin drop the objects `SUBSCRIBE_OK` reported as largest before the FETCH arrived (retention), or did the relay forward a FETCH for a range the robot never cached?
