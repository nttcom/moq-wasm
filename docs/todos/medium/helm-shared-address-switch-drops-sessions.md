# [M] Move the shared relay address to another group without dropping sessions

Next: on a GKE cluster, set `relay.service.shared.group` to empty (both groups) while media flows through the shared address, set the old group's replicas to 0, then name the new group, and count the frames that arrive.

## Goal

A client connected through `relay.service.shared` keeps its session when an update moves to the other group (`deploy/helm/moq-wasm/README.md`, step 2).
Today the selector change (`deploy/helm/moq-wasm/templates/relay.yaml:282`) cuts it: on GKE no packet reached the old relay any more, and publisher and subscriber reconnected only after their idle timeout (up to 30 s).

## Plan

A client connected to a relay's own address moved by GOAWAY without a gap when that relay stopped, so the old group should drain before the shared address leaves it.
Open question: whether a stopping relay still gets the packets of its shared-address sessions, and which relay new sessions reach meanwhile.
