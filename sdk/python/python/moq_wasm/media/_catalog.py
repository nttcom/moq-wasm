import base64
import binascii
from dataclasses import dataclass, field
from typing import Any, Literal

from moq_wasm._native import parse_catalog, select_catalog_track

CATALOG_TRACK_NAME = "catalog"


@dataclass(frozen=True)
class CatalogTrack:
    """A track of an MSF catalog (draft-ietf-moq-msf-02 §5.2); `fields` holds every field as it
    was written, including those without an attribute here."""

    name: str
    namespace: list[str] | None = None
    role: str | None = None
    packaging: str | None = None
    codec: str | None = None
    bitrate: int | None = None
    width: int | None = None
    height: int | None = None
    framerate: float | None = None
    samplerate: int | None = None
    fields: dict[str, Any] = field(default_factory=dict, compare=False, repr=False)

    @classmethod
    def from_json(cls, track: dict[str, Any]) -> "CatalogTrack":
        namespace = track.get("namespace")
        return cls(
            name=track["name"],
            namespace=namespace.split("/") if namespace else None,
            role=track.get("role"),
            packaging=track.get("packaging"),
            codec=track.get("codec"),
            bitrate=track.get("bitrate"),
            width=track.get("width"),
            height=track.get("height"),
            framerate=track.get("framerate"),
            samplerate=track.get("samplerate"),
            fields=track,
        )


@dataclass(frozen=True)
class Catalog:
    """An independent draft-02 MSF catalog; `fields` holds every field of its root as it was
    written, `tracks` and `initDataList` included."""

    tracks: list[CatalogTrack]
    fields: dict[str, Any] = field(default_factory=dict, compare=False, repr=False)

    @classmethod
    def parse(cls, payload: bytes) -> "Catalog":
        """Raises ValueError for what `moq_wasm.parse_catalog` refuses."""
        document = parse_catalog(payload)
        return cls([CatalogTrack.from_json(track) for track in document["tracks"]], document)

    def init_data(self, track: CatalogTrack) -> bytes | None:
        """The initialization data `track`'s `initRef` points at in this catalog's `initDataList`
        (draft-ietf-moq-msf-02 §5.1.7, §5.2.14), such as an AAC AudioSpecificConfig or a CMAF
        initialization segment, decoded from Base64. None for a track without `initRef`, one whose
        entry this catalog lacks, and one of the `track-property` or `object-property` types, whose
        data the track or its objects carry instead. Raises ValueError when an `inline` entry's data
        is not Base64."""
        init_ref = track.fields.get("initRef")
        entries = self.fields.get("initDataList")
        if init_ref is None or not isinstance(entries, list):
            return None
        for entry in entries:
            if isinstance(entry, dict) and entry.get("id") == init_ref:
                if entry.get("type") != "inline":
                    return None
                try:
                    return base64.b64decode(entry.get("data", ""), validate=True)
                except (binascii.Error, TypeError) as error:
                    raise ValueError(f"initialization data {init_ref!r} is not Base64: {error}") from None
        return None

    def select(
        self,
        *,
        role: str | None = None,
        packaging: str | None = None,
        codec: str | None = None,
        prefer: Literal["lowest_bitrate", "highest_bitrate"] | None = None,
    ) -> CatalogTrack | None:
        """The track whose fields match those given, the first in the catalog or the one `prefer`
        names. `codec` matches the codec string or its first element: `"avc1"` matches
        `"avc1.42e01f"`. A track without a bitrate, which draft-ietf-moq-msf-02 requires only of
        audio and video, counts as the highest."""
        index = select_catalog_track(
            [(track.role, track.packaging, track.codec, track.bitrate) for track in self.tracks],
            role=role,
            packaging=packaging,
            codec=codec,
            prefer=prefer,
        )
        return None if index is None else self.tracks[index]
