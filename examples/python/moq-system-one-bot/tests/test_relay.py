import argparse
import asyncio

import moq_wasm

from moq_system_one_bot import relay


class FakeSession:
    async def run(self, work):
        return await work

    async def close(self) -> None:
        pass


class FakeDispatcher:
    def __init__(self):
        self.issued = 0

    async def token(self) -> str:
        self.issued += 1
        return f"token-{self.issued}"

    async def token_to_reconnect(self, _current: str) -> str:
        return await self.token()

    async def refresh(self, _token: str) -> str:
        return await self.token()


async def test_each_connection_uses_a_new_token(monkeypatch):
    # Arrange: the first connection is refused, and the first session fails
    monkeypatch.setattr(relay, "RECONNECT_DELAY_SECONDS", 0)
    tokens = []

    async def connect(_url, *, token, **_options):
        tokens.append(token)
        if len(tokens) == 1:
            raise RuntimeError("refused")
        return FakeSession()

    monkeypatch.setattr(moq_wasm, "connect", connect)

    async def in_session(_session) -> None:
        if len(tokens) == 2:
            raise RuntimeError("session failed")

    # Act
    args = argparse.Namespace(relay_url="https://relay.test", insecure=False)
    await asyncio.wait_for(relay.stay_connected(args, FakeDispatcher(), in_session), 2)

    # Assert
    assert tokens == ["token-1", "token-2", "token-3"]
