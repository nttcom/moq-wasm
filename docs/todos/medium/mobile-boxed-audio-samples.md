# [M] Pass audio samples to Kotlin without boxing each one

Next: count the allocations of a stereo player on a device (`Debug.getMemoryInfo` or the Android Studio profiler) while it renders through `PlayerEngine::render_audio` (`sdk/mobile/src/player/mod.rs`).

## Goal

`render_audio` and `push_audio` cross into Kotlin as `List<Float>`, one boxed object per sample, on the urgent audio thread. Passing little-endian bytes (`Vec<u8>`: `ByteArray`, `Data`) allocates less.

## Plan

Change it only if the measurement shows the drop. Wrap the bytes so that the public Swift and Kotlin functions keep `[Float]` and `FloatArray`.
