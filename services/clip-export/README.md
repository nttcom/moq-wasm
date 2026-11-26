# clip-export

Composites a highlight out of cameras' HTJ2K `full` tracks on a relay:
segments with slow motion, zoom and crossfade or flash transitions, under
graphics, encoded to H.264 and played once as the live broadcast
`<--namespace>/<id>` (`anon/highlights/<id>` by default). The HTJ2K Editor
example (`examples/browser/examples/htj2k-editor`) drives it. OpenJPH 0.33
or later and GStreamer with x264 must be installed.

```shell
cargo run -p clip-export -- --moqt-url moqt://127.0.0.1:4433 --insecure-skip-tls-verify
curl -X POST http://127.0.0.1:8090/clips -H 'content-type: application/json' -d '{
  "segments": [
    {"camera": "anon/rtp/live/cam1", "start": {"group": 1, "object": 0}, "end": {"group": 3, "object": 29}},
    {"camera": "anon/rtp/live/cam2", "start": {"group": 2, "object": 0}, "end": {"group": 3, "object": 29},
     "speed": 0.5, "transition": {"kind": "crossfade", "frames": 15},
     "zoom": {"from": {"x": 0, "y": 0, "width": 1, "height": 1},
              "to": {"x": 0.25, "y": 0.25, "width": 0.5, "height": 0.5}}}
  ],
  "overlays": []
}'
curl http://127.0.0.1:8090/clips/1
```

A transition is `cut` (the default), `crossfade` or `flash`, each with its
length in frames; an overlay is `{x, y, width, height, rgba}` on the
1920x1080 output, its pixels straight-alpha RGBA in Base64. The clip waits
up to 10 minutes for a viewer and plays from the first one's subscription.

With `--publish-url`, the clip is played on another relay than the one the `full` tracks
are FETCHed from, such as a cloud relay that `uplink` feeds with the cameras'
proxies while `clip-export` and the `full` tracks stay on site.

With `--request-namespace <prefix>`, editors that cannot reach the HTTP API,
such as one on a cloud relay, send requests over MoQT instead: an editor
publishes `<prefix>/<editor>`/`requests`, each object one
`{"kind": "export", "job": "<id>", "program": {...}}` or
`{"kind": "replay", "job": "<id>"}`, and reads the states of its clips, with
their `job` and `namespace`, from `<prefix>/<editor>`/`status`.

`GET /clips/<id>` reports `exporting` with `rendered` and `total` frames,
then `ready`, `playing`, `done` or `failed`; `POST /clips/<id>/play` plays a
clip that is done again.
