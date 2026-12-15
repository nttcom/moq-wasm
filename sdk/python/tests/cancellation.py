import asyncio
from collections.abc import Awaitable, Generator
from typing import Any, Generic, TypeVar

T = TypeVar("T")


async def read(iterator):
    return await anext(iterator)


class CancellableTask(Generic[T]):
    """A task that `cancel_as_it_resumes` cancels once the future it is waiting on finishes,
    before it resumes."""

    def __init__(self, awaitable: Awaitable[T]):
        self._armed = False
        self._waiting: asyncio.Future[Any] | None = None
        self._cancelled: asyncio.Future[None] = asyncio.get_running_loop().create_future()
        self.task: asyncio.Task[T] = asyncio.create_task(self._run(awaitable))
        self.task.add_done_callback(self._finished)

    async def _run(self, awaitable: Awaitable[T]) -> T:
        return await _Forward(awaitable, self._wait)

    def _wait(self, awaited: asyncio.Future[Any]) -> asyncio.Future[Any]:
        proxy = asyncio.get_running_loop().create_future()
        self._waiting = awaited

        def settled(_: asyncio.Future[Any]) -> None:
            if self._armed:
                self._cancel()
                return
            if proxy.done():
                return
            if awaited.cancelled():
                proxy.cancel()
            elif (failure := awaited.exception()) is not None:
                proxy.set_exception(failure)
            else:
                proxy.set_result(awaited.result())

        awaited.add_done_callback(settled)
        return proxy

    def cancel_as_it_resumes(self) -> asyncio.Future[None]:
        self._armed = True
        if self._waiting is not None and self._waiting.done():
            self._cancel()
        return self._cancelled

    def _cancel(self) -> None:
        self._armed = False
        if self._cancelled.done():
            return
        if self.task.done():
            self._finished(self.task)
            return
        self._cancelled.set_result(None)
        self.task.cancel()

    def _finished(self, _: asyncio.Task[T]) -> None:
        if not self._cancelled.done():
            self._cancelled.set_exception(AssertionError("the task finished before it was cancelled"))


class _Forward(Generic[T]):
    """Awaits an awaitable, replacing each future it waits on with one from `waiting`."""

    def __init__(self, awaitable: Awaitable[T], waiting: Any):
        self._awaitable = awaitable
        self._waiting = waiting

    def __await__(self) -> Generator[Any, Any, T]:
        inner = self._awaitable.__await__()
        thrown: BaseException | None = None
        value: Any = None
        while True:
            try:
                if thrown is not None:
                    error, thrown = thrown, None
                    yielded = inner.throw(error)
                else:
                    yielded = inner.send(value)
            except StopIteration as stop:
                return stop.value
            value = None
            try:
                if isinstance(yielded, asyncio.Future):
                    value = yield from self._waiting(yielded).__await__()
                else:
                    value = yield yielded
            except BaseException as error:
                thrown = error
