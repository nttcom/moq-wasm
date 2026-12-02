import asyncio
from collections.abc import Callable

from moq_wasm._wait import wait


class Ended:
    def __init__(self) -> None:
        self._error: BaseException | None = None
        self._failure = False
        self._raised: Callable[[], None] | None = None
        self._event = asyncio.Event()

    @property
    def ended(self) -> bool:
        return self._error is not None

    @property
    def failed(self) -> bool:
        return self._failure

    def end(
        self, error: BaseException, *, failure: bool = True, raised: Callable[[], None] | None = None
    ) -> bool:
        assert not isinstance(error, asyncio.CancelledError), "a cancellation ends no handle"
        if self._error is None:
            self._error = error
            self._failure = failure
            self._raised = raised
            self._event.set()
            return True
        if error is self._error and self._raised is None:
            self._raised = raised
        return False

    def error(self) -> BaseException:
        assert self._error is not None, "the handle has not ended"
        if self._raised is not None:
            self._raised()
        return copied(self._error)

    async def until(self, awaited: asyncio.Future) -> None:
        ended = asyncio.ensure_future(self._event.wait())
        try:
            await wait([awaited, ended], return_when=asyncio.FIRST_COMPLETED)
        finally:
            ended.cancel()


def copied(error: BaseException) -> BaseException:
    """A copy of `error` to raise, of its type, with its arguments and attributes, such as a
    `RequestError`'s `code`, and `error` as its cause. Raising `error` itself again and again would
    add the raising frames to its traceback each time, which keeps them alive with it."""
    copy = type(error).__new__(type(error), *error.args)
    copy.__dict__.update(getattr(error, "__dict__", {}))
    copy.__cause__ = error
    return copy
