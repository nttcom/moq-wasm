import asyncio
import base64
import json
import logging
import time
from collections.abc import Awaitable, Callable
from dataclasses import dataclass
from typing import TypeVar

from moq_wasm._errors import SessionEnded
from moq_wasm._once import retrieve

logger = logging.getLogger("moq_wasm")

T = TypeVar("T")

REFRESH_MARGIN_SECONDS = 5 * 60
RETRY_SECONDS = 30.0
MIN_RETRY_SECONDS = 1.0
REFRESH_TIMEOUT_SECONDS = 30.0

RefreshToken = Callable[[str], Awaitable[str]]


def unix_time() -> float:
    return time.time()


@dataclass(frozen=True)
class TokenClaims:
    app_id: str
    expires_at: float | None


def read_claims(token: str) -> TokenClaims:
    try:
        payload = token.split(".")[1]
        claims = json.loads(base64.urlsafe_b64decode(payload + "=" * (-len(payload) % 4)))
        return TokenClaims(app_id=claims["appId"], expires_at=claims.get("exp"))
    except (IndexError, KeyError, TypeError, ValueError) as error:
        raise ValueError(f"not a token with an appId claim: {error}") from error


class TokenExpired(SessionEnded):
    """The session's token expired before `refresh_token` returned a later one."""


class TokenKeeper:
    def __init__(self, token: str, refresh: RefreshToken):
        self.token = token
        self._claims = read_claims(token)
        self._refresh = refresh
        self._refresh_at = self._due(self._claims)
        self._calls: set[asyncio.Task] = set()

    @property
    def app_id(self) -> str:
        return self._claims.app_id

    async def keep_fresh(self, hand_over: Callable[[str], Awaitable[None]]) -> None:
        while self._refresh_at is not None:
            await asyncio.sleep(max(self._refresh_at - unix_time(), 0))
            await self._renew(hand_over)

    def runs(self, task: asyncio.Task | None) -> bool:
        return task in self._calls

    async def stop(self, sparing: asyncio.Task | None = None) -> None:
        calls = [call for call in self._calls if call is not sparing]
        for call in calls:
            if not call.cancelling():
                call.cancel()
        if calls:
            await asyncio.wait(calls)

    async def _renew(self, hand_over: Callable[[str], Awaitable[None]]) -> None:
        expires_at = self._claims.expires_at
        assert expires_at is not None
        while True:
            left = expires_at - unix_time()
            if left <= 0:
                raise TokenExpired(f"app {self.app_id}: the token expired")
            deadline = asyncio.get_running_loop().time() + min(REFRESH_TIMEOUT_SECONDS, left)
            try:
                token = await self._call(lambda: self._refresh(self.token), deadline, "refresh_token")
                if not isinstance(token, str):
                    raise TypeError(f"refresh_token returned {type(token).__name__}, not a str")
                claims = self._later(read_claims(token))
                await self._call(lambda: hand_over(token), deadline, "handing the token over")
                self._claims = claims
                self.token = token
                self._refresh_at = self._due(claims)
                return
            except Exception as error:
                left = expires_at - unix_time()
                if left <= 0:
                    raise TokenExpired(f"app {self.app_id}: the token expired: {error!r}") from error
                logger.warning("app %s: cannot refresh the token yet: %r", self.app_id, error)
                await asyncio.sleep(min(max(min(RETRY_SECONDS, left / 2), MIN_RETRY_SECONDS), left))

    async def _call(self, call: Callable[[], Awaitable[T]], deadline: float, what: str) -> T:
        loop = asyncio.get_running_loop()
        task = asyncio.ensure_future(_started_before(deadline, call, what))
        self._calls.add(task)
        task.add_done_callback(self._calls.discard)
        task.add_done_callback(retrieve)
        await asyncio.wait([task], timeout=max(deadline - loop.time(), 0))
        if not task.done():
            task.cancel()
            raise TimeoutError(f"{what} did not return before its deadline")
        if loop.time() >= deadline:
            raise TimeoutError(f"{what} returned past its deadline")
        if task.cancelled():
            raise RuntimeError(f"{what} was cancelled")
        return task.result()

    def _later(self, claims: TokenClaims) -> TokenClaims:
        if claims.app_id != self._claims.app_id:
            raise ValueError(f"the refreshed token is of app {claims.app_id}")
        current = self._claims.expires_at
        if claims.expires_at is not None and current is not None and claims.expires_at <= current:
            raise ValueError("the refreshed token does not expire later than the current one")
        return claims

    @staticmethod
    def _due(claims: TokenClaims) -> float | None:
        if claims.expires_at is None:
            return None
        lifetime = max(claims.expires_at - unix_time(), 0)
        return claims.expires_at - min(REFRESH_MARGIN_SECONDS, lifetime / 2)


async def _started_before(deadline: float, call: Callable[[], Awaitable[T]], what: str) -> T:
    if asyncio.get_running_loop().time() >= deadline:
        raise TimeoutError(f"{what} did not start before its deadline")
    return await call()
