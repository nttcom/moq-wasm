# [S] Keep shared-address sessions when a relay joins or leaves

Next: on a GKE cluster, set `sessionAffinity: ClientIP` on the Service at `deploy/helm/moq-wasm/templates/relay.yaml:260`, add a relay while media flows, and check that old sessions stay while new ones reach the added relay.

## Goal

Adding or restarting a relay leaves the sessions of the other relays alone.
Measured on GKE: adding a second relay behind `relay.service.shared` stopped 6 of 8 tracks about 8 s later, because its load balancer does not track UDP connections under the default `sessionAffinity: None` and hashes them again when its relays change.

## Plan

One run with `ClientIP` lost nothing, but no new session reached the added relay, so it proves nothing yet.
Open question: `ClientIP` sends every client behind one address to one relay.
