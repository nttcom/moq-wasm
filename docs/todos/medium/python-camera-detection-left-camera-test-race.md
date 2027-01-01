# [XS] Make the camera-left test wait for the first picture request

Next: in `examples/python/moq-camera-detection/tests/test_detector.py` (`test_a_camera_that_left_is_asked_for_no_more_pictures`), call `camera_left` once a `UserImageRequestFrame` was pushed, not 0.15 s after the start.

## Goal

The test passes however slowly the pipeline starts. In CI it saw no request (`assert 0 == 1`): the camera left 100 ms after the prompt was read, which is `SAMPLE_INTERVAL_SECONDS`.
