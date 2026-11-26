# `uplink` Architecture

## Status
Living document. Update this file in the same change whenever what is
forwarded or how a location is kept changes.

## Scope
`services/uplink` lets the HTJ2K editor work on a cloud relay while the
cameras' `full` tracks (about 150 to 190 Mbps each) stay on the on-site relay,
where `clip-export` renders from them. It forwards only what the editor reads
of each camera: the `proxy` track and the media timeline (`full_timeline`),
a few Mbps.

```mermaid
flowchart LR
  cam["ingest-gateway / OBS"] -- "full + proxy" --> site["on-site relay"]
  site -- "proxy, full_timeline" --> uplink
  uplink -- "same locations" --> cloud["cloud relay"]
  cloud --> editor["HTJ2K editor"]
  site -- "FETCH full" --> export["clip-export"]
```

A relay cascade does not cover this: cascaded relays share one Redis and dial
each other's inner port, which a site behind NAT does not expose. `uplink`
dials out to both relays as a client.

## Flow
1. `uplink` connects to both relays and watches the namespaces under
   `--namespace` on the on-site relay (SUBSCRIBE_NAMESPACE).
2. For each camera namespace published there, `CameraUplink` publishes the
   same namespace on the cloud relay (PUBLISH_NAMESPACE), so the editor's
   namespace watch finds the camera, and starts one `TrackCopyTask` per
   forwarded track.
3. A `TrackCopyTask` subscribes to its track from the start of the current
   group (Joining FETCH), registers the track with the cloud session's
   `Origin` and PUBLISHes it, and writes each object there.
4. When the camera's namespace is withdrawn or published again (a restarted
   publisher), its copies are aborted and its cloud namespace withdrawn; a
   namespace published again is forwarded anew.

`uplink` exits when either relay closes its session; a supervisor restarts
it, and the copies start again from each track's current group.

## Keeping locations
The editor cuts on a proxy location and `clip-export` FETCHes the same
location from `full`, which the ingest numbers alike, so a forwarded object
must keep its group and object id. The cloud `Origin` numbers a group's
objects itself, from 0, so `LocationKeeper` starts each group at the source's
group id (`GroupBoundary::At`) and writes the following objects within it
(`GroupBoundary::Within`). An object that would land elsewhere is skipped
with the rest of its group: one of a group joined after its first object,
one after a missing object, or one of a group not after the groups already
written. Status objects such as End of Group are not copied.

## Limits
- Both relays must accept the same namespace: the cameras' namespace is the
  one the editor names a segment by and `clip-export` FETCHes on site.
- The editor's full-size frame of a paused picture is not on the cloud
  relay, so the editor shows the proxy there.
- A camera's catalog is not forwarded; the editor does not read it.
