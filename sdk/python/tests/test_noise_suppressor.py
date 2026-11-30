import numpy as np
import pytest

from moq_wasm._native import NoiseSuppressor
from moq_wasm.codecs import OpusDecoder, OpusEncoder

SAMPLE_RATE = 48_000


def fan_noise(seconds: float, channels: int = 1) -> bytes:
    """Low-passed noise, like a fan's, as 16-bit interleaved PCM at 48 kHz."""
    white = np.random.default_rng(1).uniform(-0.5, 0.5, (int(seconds * SAMPLE_RATE), channels))
    low_passed = np.zeros_like(white)
    for index in range(1, len(white)):
        low_passed[index] = 0.96 * low_passed[index - 1] + 0.1 * white[index]
    return (low_passed * 32_767).astype(np.int16).tobytes()


def energy(pcm: bytes) -> float:
    return float(np.square(np.frombuffer(pcm, np.int16).astype(np.float64)).sum())


def test_each_channel_comes_out_denoised_a_frame_behind():
    # Arrange
    suppressor = NoiseSuppressor(2)
    noise = fan_noise(2, channels=2)

    # Act
    denoised = suppressor.process(noise)

    # Assert: the first frame is silent, and both channels of the second second are 10 dB quieter
    samples = np.frombuffer(denoised, np.int16).reshape(-1, 2)
    original = np.frombuffer(noise, np.int16).reshape(-1, 2)
    assert len(denoised) == len(noise)
    assert not samples[: NoiseSuppressor.LATENCY_SAMPLES].any()
    for channel in range(2):
        assert energy(samples[SAMPLE_RATE:, channel].tobytes()) < energy(original[SAMPLE_RATE:, channel].tobytes()) / 10


def test_more_than_two_channels_are_refused():
    # Act / Assert
    with pytest.raises(ValueError):
        NoiseSuppressor(3)


def test_pcm_of_no_whole_frames_is_refused():
    # Act / Assert: 6 bytes are one and a half stereo frames
    with pytest.raises(ValueError):
        NoiseSuppressor(2).process(bytes(6))


def test_the_encoder_with_noise_suppression_sends_quieter_noise_for_as_long():
    # Arrange
    noise = fan_noise(1)
    plain = OpusEncoder()
    suppressing = OpusEncoder(noise_suppression=True)

    # Act
    plain_packets = [*plain.encode(noise, SAMPLE_RATE), *plain.finish()]
    suppressed_packets = [*suppressing.encode(noise, SAMPLE_RATE), *suppressing.finish()]

    # Assert: the finish pushes the suppressor's last 10 ms out, one packet more after a second that fills 50
    decoded = [b"".join(map(OpusDecoder(SAMPLE_RATE).decode, packets)) for packets in (plain_packets, suppressed_packets)]
    assert len(suppressed_packets) == len(plain_packets) + 1
    assert energy(decoded[1]) < energy(decoded[0]) / 10


def test_the_encoder_counts_the_suppressor_latency_as_held_until_it_finishes():
    # Arrange
    encoder = OpusEncoder(noise_suppression=True)
    plain = OpusEncoder()
    noise = fan_noise(0.1)

    # Act
    encoder.encode(noise, SAMPLE_RATE)
    plain.encode(noise, SAMPLE_RATE)
    held = encoder.held_micros - plain.held_micros
    encoder.finish()

    # Assert
    assert held == 10_000
    assert encoder.held_micros == 0
