from __future__ import annotations

import asyncio
import logging
from collections.abc import Callable
from dataclasses import dataclass
from typing import TYPE_CHECKING

from moq_wasm import _native

if TYPE_CHECKING:
    from moq_wasm._session import Session

logger = logging.getLogger("moq_wasm")


@dataclass(frozen=True)
class KeyRotationNeeded:
    """A track whose encrypted blocks reached 75% of the AEAD limit for `key_id`."""

    key_id: int
    namespace: list[str]
    track_name: str


class KeyRing:
    """End-to-end encryption keys for a broadcast or remote broadcast.

    Create with `KeyRing.with_send_key(key_id, key)` to publish and decrypt, or `KeyRing.receive_only()`
    to decrypt. Rotate by adding the new key on every endpoint, then switching the publisher's send key
    with `set_send_key`; the old key can be removed once no longer needed. Requires MoQT draft-18.
    """

    _handle: _native.KeyRing
    _rotation_tasks: set[asyncio.Task[None]]

    def __init__(self) -> None:
        raise TypeError("use KeyRing.with_send_key() or KeyRing.receive_only()")

    @classmethod
    def _from_handle(cls, handle: _native.KeyRing) -> KeyRing:
        ring = object.__new__(cls)
        ring._handle = handle
        ring._rotation_tasks = set()
        return ring

    @classmethod
    def with_send_key(cls, key_id: int, key: bytes) -> KeyRing:
        """Create a key set whose active send key is `key` (16 bytes) under `key_id`.

        Raises ValueError for a key of another length.
        """
        return cls._from_handle(_native.KeyRing.with_send_key(key_id, key))

    @classmethod
    def receive_only(cls) -> KeyRing:
        return cls._from_handle(_native.KeyRing.receive_only())

    def add_key(self, key_id: int, key: bytes) -> None:
        """Add or replace a 16-byte decryption key without changing the active send key.

        Raises ValueError for another length.
        """
        self._handle.add_key(key_id, key)

    def set_send_key(self, key_id: int) -> None:
        """Switch the active send key to a key already in the set.

        Raises ValueError for an unknown `key_id`.
        """
        self._handle.set_send_key(key_id)

    def remove_key(self, key_id: int) -> None:
        """Remove a retired key.

        Raises ValueError for the active send key or an unknown `key_id`.
        """
        self._handle.remove_key(key_id)

    def on_key_rotation_needed(self, callback: Callable[[KeyRotationNeeded], None]) -> Callable[[], None]:
        """Call `callback` once per track and key when encryption reaches 75% of the AEAD limit.

        Call it inside a running event loop (`RuntimeError` otherwise). A callback that refers to the
        ring keeps it alive until the returned function is called.

        Returns a callable that stops the subscription.
        """
        if not callable(callback):
            raise TypeError(f"callback must be callable: {callback!r}")
        loop = asyncio.get_running_loop()
        watch = self._handle.rotation_watch()
        tasks = self._rotation_tasks
        task = loop.create_task(_deliver_rotations(watch, callback))
        tasks.add(task)

        def finished(task: asyncio.Task[None]) -> None:
            tasks.discard(task)
            if not task.cancelled():
                task.exception()

        task.add_done_callback(finished)

        def unsubscribe() -> None:
            task.cancel()

        return unsubscribe


async def _deliver_rotations(
    watch: _native.KeyRotationWatch, callback: Callable[[KeyRotationNeeded], None]
) -> None:
    while True:
        event = await watch.next()
        if event is None:
            return
        key_id, namespace, track_name = event
        try:
            callback(KeyRotationNeeded(key_id, list(namespace), track_name))
        except Exception:
            logger.exception("key rotation callback failed")


def key_handle(keys: KeyRing | None) -> _native.KeyRing | None:
    if keys is None:
        return None
    if not isinstance(keys, KeyRing):
        raise TypeError(f"keys must be a KeyRing: {keys!r}")
    return keys._handle


def validate_key_ring(session: Session, keys: KeyRing | None) -> None:
    key_handle(keys)
    if keys is not None and session._native.version not in ("draft-18", "draft-23"):
        raise ValueError(
            "end-to-end encryption requires MoQT draft-18; "
            f"the session negotiated {session._native.version}"
        )
