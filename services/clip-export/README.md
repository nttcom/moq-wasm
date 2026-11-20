# clip-export

Cuts a clip out of a camera's HTJ2K `full` track on a relay, re-encodes it to
H.264 and plays it once as the live broadcast `<camera namespace>/clips/<id>`.
The HTJ2K Editor example (`examples/browser/examples/htj2k-editor`) drives
it. GStreamer with the OpenJPEG plugin (OpenJPEG 2.5 or later, for HTJ2K) and
x264 must be installed.

```shell
cargo run -p clip-export -- --moqt-url moqt://127.0.0.1:4433 --insecure-skip-tls-verify
curl -X POST http://127.0.0.1:8090/clips -H 'content-type: application/json' \
  -d '{"namespace":"anon/rtp/live/cam1","start":{"group":1,"object":0},"end":{"group":3,"object":29}}'
curl http://127.0.0.1:8090/clips/1
```

The clip waits up to 10 minutes for a viewer and plays from the first
one's subscription.
