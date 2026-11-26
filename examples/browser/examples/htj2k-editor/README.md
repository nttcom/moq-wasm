# HTJ2K Editor

A proof of concept of live highlight editing for sports broadcasts over MoQT:
cameras send uncompressed video, an editor in the browser cuts highlights
across camera angles while the match is live, and the highlight is
composited in the cloud and played out as H.264.

```mermaid
flowchart LR
  cam["cameras<br/>RFC 4175 (ST 2110-20)"] --> ingest["ingest-gateway --features htj2k<br/>HTJ2K full + 1/4 proxy"]
  ingest --> relay["relay<br/>disk cache, FETCH"]
  relay -- "proxy: SUBSCRIBE / FETCH<br/>full: FETCH a paused frame" --> editor["HTJ2K Editor<br/>OpenJPH WebAssembly"]
  editor -- "program: segments, effects, graphics" --> export["clip-export"]
  relay -- "FETCH full" --> export
  export -- "H.264, played once" --> relay
  relay --> player["LivePlayer"]
```

- Each camera is the broadcast `anon/rtp/live/cam<N>` with a 1080p `full`
  track (about 150 Mbps) and a 480x270 `proxy` track (about 1 to 3 Mbps)
  that share group and object ids, so a frame picked on the proxy is the
  same frame on `full`. The editor plays the proxies and fetches a `full`
  frame only when paused.
- `clip-export` FETCHes the segments' `full` frames, composites slow
  motion, zoom, transitions and the graphics at 1080p, encodes H.264 and
  plays the highlight once as `anon/highlights/<id>` when a viewer
  subscribes.

## Run

```shell
scripts/htj2k-editor-demo.sh
```

The script builds what it needs, starts a VTS, a relay with a disk cache,
`ingest-gateway`, `clip-export`, the examples' web server and two test-pattern
cameras, and opens Chrome with the relay's certificate trusted. Ctrl-C stops
everything. Real cameras (macOS) are named by their AVFoundation device
names:

```shell
HTJ2K_DEMO_CAMERAS="OBSBOT Meet 2 StreamCamera;test" scripts/htj2k-editor-demo.sh
```

With `HTJ2K_DEMO_EDGE=1` the demo runs as a site and a cloud: the cameras'
relay holds the `full` tracks on site, where `clip-export` renders, and the
editor works on a second relay that [`uplink`](../../../../services/uplink/README.md)
feeds with the proxies and timelines only. The editor then sends its exports
over MoQT, since a `clip-export` on site has no address the browser reaches,
and the H.264 highlight is played on the cloud relay.

It needs OpenJPH 0.33 or later, Emscripten, GStreamer with x264 and, for real
cameras, ffmpeg. Logs and the relay cache go to `target/htj2k-demo/`. A 1080p
frame is 4 MB sent in one burst; if `ingest-gateway` fails to bind, raise
`kern.ipc.maxsockbuf` (macOS) or `net.core.rmem_max` (Linux).

## Editing

1. Pick a moment on the timeline: each camera has a row of thumbnails on one
   wallclock axis, so the same moment of every angle lines up.
2. Mark IN and OUT, then Enter adds that range of the camera on the source
   monitor. Switch angles with the number keys and press Enter again to add
   the same moment from another camera.
3. Set each segment's speed, zoom and transition; draw a zoom rect on the
   source monitor with Z first.
4. Edit the graphics, preview the program with P, export with E.

| Key             | Action                                            |
| --------------- | ------------------------------------------------- |
| Space           | Play / pause (pausing shows the full 1080p frame) |
| J / K / L       | Back 5 s and play / pause / play                  |
| ← / → , ⇧← / ⇧→ | One frame, one second                             |
| ⇧L              | Back to live                                      |
| I / O           | Mark IN / OUT, by wallclock                       |
| 1–9             | Switch camera at the same moment                  |
| Enter           | Add IN–OUT of the current camera to the sequence  |
| Z / Esc         | Draw or toggle the zoom rect / clear it           |
| S / T           | Cycle the selected segment's speed / transition   |
| Delete          | Remove the selected segment                       |
| P / E           | Preview / export                                  |
| + / −           | Zoom the timeline                                 |

## Limits

- A highlight is played once, live, and can be played again from the
  editor; it is not published as seekable VOD.
- The editor reaches back as far as the relay's cache: an hour with the
  demo's disk cache.
- Video only; the cameras carry no audio.
- The editor needs Chrome trusting the relay's certificate, which the demo
  script arranges.
- The Export setting is `clip-export`'s HTTP API (`http(s)://…`) or, for a
  `clip-export` taking requests over MoQT (`--request-namespace`), that
  namespace prefix on the editor's relay.
- On a cloud relay fed by `uplink` there is no `full` track, so a paused
  frame stays at proxy size.
