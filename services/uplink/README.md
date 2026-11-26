# uplink

Forwards each camera's HTJ2K `proxy` track and media timeline from an
on-site relay to a cloud relay at the same group and object ids, so the HTJ2K
editor (`examples/browser/examples/htj2k-editor`) works on the cloud relay
while the `full` tracks stay on site for `clip-export`. Design:
[architecture.md](../../docs/architecture/uplink/architecture.md).

```shell
cargo run -p uplink -- \
  --source-url moqt://127.0.0.1:4433 \
  --target-url https://relay.example.com:4433 \
  --namespace anon/rtp/live
```

Every camera namespace published under `--namespace` on the source relay is
published under the same namespace on the target relay, with its `proxy` and
`full_timeline` tracks. The token in `MOQT_AUTH_TOKEN` goes to both relays. The process exits
when either relay closes its session; run it under a supervisor that restarts
it.
