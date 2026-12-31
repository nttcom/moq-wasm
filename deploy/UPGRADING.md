# Upgrading the services

What an operator of the [services](../services/README.md) and the [Helm chart](helm/moq-wasm/README.md) must do or know to move to a newer release. Newest first.

- [Versions](helm/moq-wasm/README.md#versions) tells how to install a release and how to move to one.
- Apply every section after the version you run, up to and including the new one, oldest first.
- Released sections are only added, never rewritten.
- The notes start with the first tagged release. From an older commit, also read the commit log up to it.

## Unreleased

- Breaking: before upgrading an installation that has a shared address, check its affinity with `kubectl get service <release>-relay -o jsonpath='{.spec.sessionAffinity}'`. If it prints `None`, the new chart changes it to `ClientIP`, which stops most sessions opened through the shared address about 25 s later. Make that change in the upgrade that drains the old relays: add the group of new relays with the chart already installed and with `relay.service.shared.group` naming the group that serves now (`main` if it was empty), then switch to the new chart in the upgrade that moves the shared address and sets the old group's replicas to 0.
- Breaking: upgrade the recorder API (`recorder serve`) before or with the `recorder` bot. With a `gs://` store the bot's account (`recorder.bot.serviceAccount`) no longer needs a role on the bucket, but the API's account (`recorder.serviceAccount`) does. Remove the bot account's role only after the bots of the previous version have ended (up to 2 h 15 min). To roll back, give the role back first, then roll back both images.
- Breaking: with `ingress.hosts.temporaryApps`, set `temporaryApps.trustedProxyHops` to the number of proxies in front of the service. The chart does not render while it is 0, the default.
- `maxRunning` of a bot type no longer goes to one app alone: an app may run half of it, rounded up. Set `maxRunningPerApp` to give one app more.
- Relays from before [#3151](https://github.com/nttcom/moq-wasm/pull/3151) that stop at the same time name each other as the relay to move to, which cuts part of their sessions. The relays being stopped decide this, so the first update from such a version is still affected.
