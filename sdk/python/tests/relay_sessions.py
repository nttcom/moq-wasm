import asyncio
import uuid

import moq_wasm
from moq_wasm.media import MediaSource

TIMEOUT_SECONDS = 10
TRACK = "timeline"


def room() -> list[str]:
    return ["anon", f"room-{uuid.uuid4().hex[:8]}"]


async def within(awaitable):
    return await asyncio.wait_for(awaitable, TIMEOUT_SECONDS)


async def connect(relay_url: str) -> moq_wasm.Session:
    return await moq_wasm.connect(relay_url, verify_certificate=False)


async def wanted(media: MediaSource, track_name: str) -> None:
    while True:
        demand = await media.demand_change()
        if (demand.track_name, demand.wanted) == (track_name, True):
            return


async def close_all(*sessions: moq_wasm.Session) -> None:
    for session in sessions:
        await session.close()


async def publisher_with_track(relay_url: str, namespace: list[str]):
    session = await connect(relay_url)
    track = await session.publish_track(namespace, TRACK, retention_seconds=60)
    await session.announce(namespace)
    return session, track
