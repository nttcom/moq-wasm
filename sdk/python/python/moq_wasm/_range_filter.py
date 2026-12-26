from collections.abc import Sequence
from dataclasses import dataclass
from typing import Literal


@dataclass(frozen=True)
class ObjectProperty:
    """The integer value of the object property `property_type`, which is even. An object
    without the property does not pass the filter."""

    property_type: int


@dataclass(frozen=True)
class RangeFilter:
    """A Range Filter (draft-23 §3.3.2): an object passes it when one of `ranges` holds the value
    named by `on`, both ends included; a `None` end means no upper bound. Filters with one
    `set_id` must all pass (AND); an object is sent when one set passes (OR). `"priority"` is the
    Publisher Priority (0-255).

    Keyframes only, for a thumbnail: `RangeFilter(on="object_id", ranges=[(0, 0)])`.

    Only audio at least `-L` dBov loud: one filter on the LOC AUDIO_LEVEL property, whose low 7
    bits are the level (0 loudest) and 0x80 the voice bit:
    `RangeFilter(on=ObjectProperty(0x0C), ranges=[(0, L), (0x80, 0x80 + L)])`. A relay cannot see
    AUDIO_LEVEL on an end-to-end encrypted track.

    A subscribe or fetch with filters needs draft-23 (offer it with `versions`) and a relay that
    allows them; otherwise it raises `RequestError` with `RequestErrorCode.NOT_SUPPORTED`.
    """

    on: Literal["subgroup_id", "object_id", "priority"] | ObjectProperty
    ranges: Sequence[tuple[int, int | None]]
    set_id: int = 0
