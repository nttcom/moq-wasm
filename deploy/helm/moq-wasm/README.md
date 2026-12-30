# moq-wasm Helm chart

Deploys MoQT [relays](../../../services/relay/README.md) with the [VTS](../../../services/vts/README.md) on Kubernetes. Recording, bots, temporary apps, ingest and observability are added with one value each.

| Component | Enabled by | Adds |
| --- | --- | --- |
| Relays, VTS | always | `<release>-relay` StatefulSet with one `LoadBalancer` Service per relay, `<release>-vts` Deployment |
| Redis | `relay.replicas` above `1`, or `relay.groups` | Route registry of cascading relays |
| [Recording](../../../services/recorder/README.md) | `recorder.enabled` | `recorder serve` API, and the `recorder` bot type |
| [Bots](../../../services/bot-dispatcher/README.md) | `recorder.enabled` or `bots.types` | `bot-dispatcher`, which starts each bot as a Job |
| [Temporary apps](../../../services/temporary-apps/README.md) | `temporaryApps.enabled` | Token issuer for `temp-…` apps, with a generated signing secret |
| [Ingest](../../../services/ingest-gateway/README.md) | `ingestGateway.enabled` | RTMP (TCP 1935), RTMPS (TCP 443) and SRT (UDP 9000) on a `LoadBalancer` Service |
| [Observability](../../../services/observability/README.md) | `observability.enabled` | Statistics API, ClickHouse, an OpenTelemetry collector the services export to, and HyperDX |
| [Qdrant](../../../docs/architecture/decisions/qdrant.md) | `qdrant.enabled` | Vector database for recording search, on a StatefulSet with a PVC |

[`values.yaml`](values.yaml) documents every value.

## Versions

Each release of the services is a `services-v<version>` tag. To run one, check out its tag, install the chart from there, and set `image.tag=<version>`. Only the relay and VTS images are published under `<version>`: if you enable another service or set your own `image.registry`, first build or mirror every image into your registry under that tag.

To move a running installation to a newer release:

1. Read [UPGRADING.md](../../UPGRADING.md).
2. If `relay.image.tag`, or the `image.tag` of a relay group in use, is empty, set it to the tag those relays run now. Otherwise the new `image.tag` restarts them in place.
3. Upgrade the chart with the new `image.tag`.
4. Move the relays as in [Updating the relays without downtime](#updating-the-relays-without-downtime).

## Install

1. Relay and VTS images (linux/amd64 only) are published to GHCR as `ghcr.io/nttcom/moq-wasm/relay:master` and `ghcr.io/nttcom/moq-wasm/vts:master`. The defaults use them, so skip this step unless you enable other services or want your own build. `master` moves with every push; pin production with `image.tag=<full commit SHA>`, which is published for every master commit. `image.registry` applies to every service, so enabling another service means building or mirroring the relay and VTS into your registry too. Build and push the images of the services you enable as `<registry>/<service>:<tag>`. VTS, temporary apps, bot-dispatcher, and observability share [`docker/rust-service.Dockerfile`](../../../docker/rust-service.Dockerfile) with `--build-arg PACKAGE=<service> --build-arg PORT=<port>`; the other services use `services/<service>/Dockerfile` (the relay with `--build-arg RELAY_BUILD_PROFILE=release`). Set `image.registry` and `image.tag` when you use your own images.
2. Create the auth Secret: an `apps.json` registry with an `isRelay` app, and a relay token signed by it without `--relay-id` so all relays share it.

   ```shell
   AUTH_TOKEN_SECRET=<relay app secret> cargo run -p auth-token --features cli -- \
     --app-id <relay app id> --publish "" --subscribe "" --ttl 365d > relay-token
   kubectl create secret generic moq-wasm-auth --from-file=apps.json --from-file=relay-token
   ```

3. Create a `kubernetes.io/tls` Secret with a certificate that names the relays, and point the names at the LoadBalancers' IPs.
4. Install:

   ```shell
   helm install moqt deploy/helm/moq-wasm \
     --set relay.tls.secretName=<tls secret> \
     --set 'relay.publicHost=relay-$(POD_INDEX).example.com:443'
   kubectl get service -l app.kubernetes.io/instance=moqt   # EXTERNAL-IP of each relay
   ```

Without `relay.tls.secretName` the relays serve a self-signed certificate: clients must skip certificate verification (e.g. `moq-cli --insecure`) and browsers cannot connect.

Set `net.core.rmem_max` to at least `8388608` on the nodes that run relays. They ask for an 8 MiB UDP receive buffer, and a smaller limit caps it, so datagrams drop under load. The chart does not change node settings. A capped relay logs `UDP receive buffer smaller than requested` at startup.

To renew the certificate, update the Secret. The relays and `ingest-gateway` serve it to new connections within a few minutes, without a restart.

To renew the relay token before it expires, mint a new one as in step 2, update the Secret, and restart the relays, which read it only at startup:

```shell
kubectl create secret generic moq-wasm-auth --from-file=apps.json --from-file=relay-token \
  --dry-run=client -o yaml | kubectl apply -f -
kubectl rollout restart statefulset -l app.kubernetes.io/instance=moqt,app.kubernetes.io/name=relay
```

An expired token keeps open sessions but stops new connections between relays. Relays with more than one replica or group log `WARN` daily from 30 days before the expiry and `ERROR` from the moment it passes, and export `relay.token.expires_in`.

## Relays

- Clients and GOAWAY name one relay, so each relay has a `LoadBalancer` Service of its own (`<release>-relay-<n>`). Change the count with `relay.replicas`, not `kubectl scale`.
- `relay.service.shared.enabled` adds `<release>-relay`, one more `LoadBalancer` over all relays: the address clients start from. `relay.service.shared.group` narrows it to one relay group.
- On GKE you can add, remove, or restart relays behind the shared address while clients are connected: sessions on the other relays continue. The exception is changing `relay.replicas` between 1 and 2 without `relay.groups`: it adds or removes Redis, which restarts the relay that stays.
- The shared address picks a relay by the client's IP address (`sessionAffinity: ClientIP`). New sessions from one address, such as an office NAT, therefore all go to one relay, and more relays do not spread them.
- Relays dial each other on the Pod network under in-cluster names. The inner port therefore serves a self-signed certificate that the chart generates once (`<release>-relay-inner-tls`), whatever certificate the client port serves.
- A `LoadBalancer` that carries UDP and TCP on one port needs platform support. `relay.service.annotations` defaults to what GKE needs.
- Each relay runs on a node of its own, so losing a node stops one relay. The cluster needs a node per relay. Set `relay.minZones` to spread them over zones too. `relay.nodeSelector` picks the nodes of the main group; changing it restarts that group's running relays, so change it on a group with 0 replicas.
- A PodDisruptionBudget lets node upgrades and drains evict one relay at a time.
- `relay.diskCache.bytes` above 0 caches client payloads on a disk per relay (`RELAY_DISK_CACHE_BYTES`). The disk is 1 GiB larger than the cap, comes from the default StorageClass unless `relay.diskCache.storageClassName` names one, and is deleted with the Pod.

## Updating the relays without downtime

`relay.groups` runs more relays beside the main group (`relay.replicas`, `relay.image.tag`, `relay.nodeSelector`) in the same mesh. Each group has its own StatefulSet (`<release>-relay-<group>`), image tag, `publicHost`, `nodeSelector` and `LoadBalancer` Services, and shares every other relay value.

To move the relays to a new image:

1. Add a group on the new image and wait until its relays are ready. With `relay.replicas: 1`, the first group also adds Redis, which restarts the main relay once.

   ```yaml
   relay:
     groups:
       next:
         replicas: 3
         image:
           tag: <new tag>
         publicHost: relay-next-$(POD_INDEX).example.com:443
         service:
           loadBalancerIPs: [...]
   ```

2. In one `helm upgrade`, set `relay.service.shared.group: next`, `relay.replicas: 0` and `relayUrl`, whose default names `<release>-relay-0`. The old relays drain: GOAWAY sends their clients to the new relays.

   Do not switch the shared address in an upgrade of its own. The old relays keep running then and send no GOAWAY, while the load balancer stops forwarding the sessions open through that address, so their clients reconnect only after the idle timeout (up to 30 s).

   Update while few clients are connected: for about 10 s after the switch, new connections through the shared address take several seconds or fail.

The next update goes the other way:

1. Set `relay.image.tag` and `relay.replicas`, and wait until the main relays are ready.
2. In one `helm upgrade`, set `relay.service.shared.group: main` and the group's `replicas` to 0.

## Recording and bots

`bot-dispatcher` starts a bot by creating a Job from the manifest of its type and appending the bot's arguments. The bot gets its key from a Secret that the Job owns, so both go an hour after the bot ends.

- `recorder.store` is where recordings go. The recording Jobs, the API and the Jobs it starts read and write it, so it is an object store (`gs://…`) or, with `recorder.existingClaim`, a volume every Pod can mount (`file:///recordings/store/`).
- A bot of your own is one entry of `bots.types` with its image. Its `args` follow the image's entrypoint, or start with the program when the image has none.
- Bots reach a relay at `relayUrl`. Set it to a name the relays' certificate carries.
- A bot type with a `launcher` runs outside the cluster: `{kind: cloud-run-service, url: …}` sends each bot to a Cloud Run service (see the bot-dispatcher README). Such bots call back at `botDispatcher.publicUrl`, which must then be a URL they reach, such as the `botDispatcher` ingress host. Their ID token's service account goes in `botDispatcher.env.BOT_DISPATCHER_JOB_SERVICE_ACCOUNT`.
- Access to cloud services comes from the service accounts: annotate them through `vts.serviceAccount`, `botDispatcher.serviceAccount`, `recorder.serviceAccount`, `recorder.bot.serviceAccount`, `ingestGateway.serviceAccount` and each bot type's `serviceAccount`. Every bot type runs as an account of its own.
- `recorder serve` starts the composite, transcribe and visual index Jobs; they run as `<release>-recorder` with it (`recorder.serviceAccount`). The `recorder` bot records as `<release>-bot-recorder` (`recorder.bot.serviceAccount`), which has no right in the cluster and calls the API for everything but its uploads, on port `8097` of the `recorder` Service, which the Ingress does not route.
- With a `gs://` store, the account of `recorder.bot.serviceAccount` needs no role on the bucket: the API writes the recording's state and hands the bot a short-lived token for the objects of that one recording. The API's account (`recorder.serviceAccount`) needs what it has for the whole store, the bucket needs uniform bucket-level access, and the API must reach `sts.googleapis.com` (the Security Token Service API).
- Upgrading: run the chart and images of the same version; where the two are upgraded apart, upgrade the recorder API before or with the bot. [UPGRADING.md](../../UPGRADING.md) lists what one release needs beyond that.

## Observability

With `observability.enabled` the services export to the collector, which writes to ClickHouse; rows expire after seven days. HyperDX must sit behind an authenticating proxy: its first visitor creates the team, so do not expose it bare; annotate `hyperdx.service` for the proxy and set `hyperdx.url` to its URL (the default only works through `kubectl port-forward service/<release>-hyperdx 8080`). To let services outside the cluster export OTLP to the collector, set `collector.service.type` to `LoadBalancer` and the other `collector.service` fields as needed.

To keep a collector you already run, leave `observability.enabled` off and set `observability.otlpEndpoint`: the services export there instead. Counters are then cumulative; if your backend needs the increase since the last export instead, as the chart's HyperDX does, set `observability.otlpMetricsTemporality` to `delta`.

### What to alert on

The chart creates no alerts; set these in HyperDX or your own monitoring.

| Condition | Meaning | Check first |
| --- | --- | --- |
| `dependency.calls` with `outcome=error`, by `dependency` | A dependency is unreachable or failing: `vts` (token verification), `redis` (relay route registry), `relay` (dial of another relay), `object_store` (recording upload), `job_launcher` (bot and follow-up Jobs). A call given up before an answer counts here too | That dependency's Pods or service, then the `ERROR` and `WARN` logs of the service that counted it |
| `dependency.calls` with `outcome=refused` rising, by `dependency`; any for `relay` | A dependency answered no: invalid tokens (`vts`), missing permission (`object_store`), any 4xx to a launch (`job_launcher`: missing permission, quota or a name conflict), a refused relay token (`relay`: the relays cannot reach each other) | Whether clients send expired tokens; the calling service account's permissions; the Job quota; the relay token of the relay that dialed and how the dialed relay verifies it |
| `relay.token.expires_in` below 2592000 (30 days; the unit is seconds) | The relay token expires soon; below 0, relays cannot connect to each other | Renew it as under [Install](#install) |
| `relay.process.rss` near the relay's memory request or limit | The node may evict or OOM-kill the relay | `relay.cache.payload` and `relay.client_sessions`; `relay.resources` |
| `relay.draining` stays 1 | A relay is shutting down but has not exited | That Pod's status and logs |
| Certificate near expiry, probed from outside the cluster | Browsers will stop connecting | Whatever renews `relay.tls.secretName` |
| No metrics arriving from the relays | The relays, the collector or ClickHouse are down, so none of the above can fire | `kubectl get pods`, then the collector's logs |

## Ingest

- RTMPS on TCP 443 serves the certificate of `relay.tls.secretName`, so that certificate must also name the host publishers push to, such as `rtmps://ingest.example.com/<namespace>`. Without the Secret only RTMP and SRT run.
- Plaintext RTMP on TCP 1935 sends stream keys and their tokens unencrypted. Once publishers use RTMPS, close it with `ingestGateway.rtmp.enabled: false`.

## Limiting bots and recordings

`maxRunning` limits each bot type, and `maxRunningPerApp` (half of it, rounded up, when unset) one app's share, where all temporary apps count as one, but not the composite, transcribe and visual index Jobs or the total. `jobs.quota` limits what all these Jobs request together; the relays and the services are not counted. While the quota is full, a composite, transcribe or visual index Job waits for room, and a bot that cannot start within 5 minutes is reported as `failed`.

## HTTP services

`ingress.enabled` renders one Ingress with a rule per host under `ingress.hosts`. Browsers call `recorder`, `temporaryApps` and `observability`; app servers outside the cluster call `botDispatcher`.

`temporaryApps` limits tokens and bot launches per client address. Behind a proxy it reads that address from `X-Forwarded-For`, so set `temporaryApps.trustedProxyHops` to the number of proxies that append to the header (GKE Ingress: 2). With `ingress.hosts.temporaryApps` set, the chart does not render while the value is below 1.

`observability` limits browser telemetry per client address the same way. Set `observability.trustedProxyHops` to the number of proxies in front of it (default 2, GKE Ingress).

## Limitations

- The Secrets the chart generates (inner certificate, temporary-app secret, ClickHouse password, HyperDX secret) are read back from the cluster on upgrade. A tool that renders the chart without reaching the cluster makes new ones every time.
- Signed download URLs of recordings need a `gs://` store.
- `bot-dispatcher` keeps its records on a volume unless `botDispatcher.store` names an object store, and then runs as one replica.
- Qdrant is a derived index with no backups; losing its volume needs a reindex from the transcripts.
