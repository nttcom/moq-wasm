# Upgrading the services

What an operator of the [services](../services/README.md) and the [Helm chart](helm/moq-wasm/README.md) must do or know to move to a newer release. Newest first.

- A release is a `services-v<version>` tag: take the chart from that tag and set `image.tag=<version>`.
- When you skip releases, apply every section between your version and the new one, oldest first.
- Released sections are only added, never rewritten.

General procedures: [updating the relays without downtime](helm/moq-wasm/README.md#updating-the-relays-without-downtime).

## Unreleased

- Breaking: before upgrading a release that has a shared address, check its affinity with `kubectl get service <release>-relay -o jsonpath='{.spec.sessionAffinity}'`. If it prints `None`, the new chart changes it to `ClientIP`, which stops most sessions opened through the shared address about 25 s later. Make that change in the upgrade that drains the old relays, in either direction of [updating the relays without downtime](https://github.com/nttcom/moq-wasm/blob/master/deploy/helm/moq-wasm/README.md#updating-the-relays-without-downtime): do step 1 with the chart version already installed and with `relay.service.shared.group` naming the group that serves now (`main` if it was empty), and switch to the new chart in step 2.
- Recording with a `gs://` store: remove the bot account's role on the bucket only after the bots of the previous version have ended (up to 2 h 15 min). To roll back, give the role back first, then roll back both images.
- Relays from before [#3151](https://github.com/nttcom/moq-wasm/pull/3151) that stop at the same time name each other as the relay to move to, which cuts part of their sessions. The relays being stopped decide this, so the first update from such a version is still affected.
