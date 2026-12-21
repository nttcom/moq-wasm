import numpy as np

from moq_meeting_transcriber.audio import SAMPLE_RATE
from moq_meeting_transcriber.kanaria import chunks

LONGEST = 59 * SAMPLE_RATE
SHORTEST = 9 * SAMPLE_RATE // 100


def speech(seconds: float) -> np.ndarray:
    return np.random.default_rng(0).uniform(-0.5, 0.5, round(seconds * SAMPLE_RATE)).astype(np.float32)


def test_an_utterance_the_model_takes_whole_stays_one_chunk():
    # Arrange
    samples = speech(59)

    # Act
    pieces = chunks(samples)

    # Assert
    assert len(pieces) == 1
    assert np.array_equal(pieces[0], samples)


def test_a_long_utterance_splits_into_chunks_the_model_takes():
    # Arrange
    samples = speech(150)

    # Act
    pieces = chunks(samples)

    # Assert
    assert len(pieces) == 3
    assert all(SHORTEST <= len(piece) <= LONGEST for piece in pieces)
    assert np.array_equal(np.concatenate(pieces), samples)


def test_the_cut_falls_in_a_quiet_gap_near_the_limit():
    # Arrange
    samples = speech(70)
    gap = slice(55 * SAMPLE_RATE, 55 * SAMPLE_RATE + SAMPLE_RATE // 20)
    samples[gap] = 0

    # Act
    pieces = chunks(samples)

    # Assert
    assert len(pieces) == 2
    assert gap.start <= len(pieces[0]) < gap.stop


def test_a_quiet_end_does_not_leave_a_chunk_below_the_model_card_minimum():
    # Arrange: a quiet tail sits inside the last 0.09 s the cut must leave
    samples = speech(59.02)
    samples[-SAMPLE_RATE // 20 :] = 0

    # Act
    pieces = chunks(samples)

    # Assert
    assert len(pieces) == 2
    assert len(pieces[-1]) >= SHORTEST
    assert np.array_equal(np.concatenate(pieces), samples)
