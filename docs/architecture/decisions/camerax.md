# CameraX for Android Camera Capture (`moqwasm`)

**Status:** Accepted (2026-12-28)

## What

Add CameraX 1.6.2 (`camera-core`, `camera-camera2`, `camera-lifecycle`) to `moqwasm` and implement `CameraSource` on CameraX `Preview` feeding a small GL step that rotates and draws to the H.264 encoder's Surface and an optional preview `VideoOutput`.

## Context

`CameraSource` must deliver camera frames upright for the current display orientation without an Activity or view controller ([mobile/sdk.md](../mobile/sdk.md)). CameraX handles device quirks, camera selection and lifecycle binding, and its `Preview` use case can render into a `SurfaceTexture` owned by the SDK's GL thread. The app supplies its optional preview Surface through `VideoOutput`.

## Alternatives

- **Camera2 directly:** More device-quirk code for stream configuration, lifecycle and format selection; CameraX's `camera2` backend still uses Camera2 underneath.
- **`MediaProjection` or an Activity-owned preview view:** Needs an Activity or UI framework, forbidden by the design.
- **ImageAnalysis with YUV-to-RGB conversion:** Copies every frame through CPU or shader conversion; `Preview` already produces GPU buffers for the encoder Surface.

## Decision

Use CameraX 1.6.2 with a `Preview` use case, a private `LifecycleRegistry` owner managed by `CameraSource`, `ResolutionSelector` and `setTargetFrameRate` for the requested size and rate, and a GL external-texture shader in `VideoRenderer` that adds the display rotation, from `CameraInfo.getSensorRotationDegrees`, to the camera's texture transform. `CameraSource` checks the `CAMERA` permission in `start` and reports missing permission or camera errors as a thrown `MoqException` or a `SourceState.Failed` state.
