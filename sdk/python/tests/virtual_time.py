import asyncio
import selectors
import threading
import time


class _Selector(selectors.DefaultSelector):
    def __init__(self, loop: "VirtualTimeLoop"):
        super().__init__()
        self._loop = loop

    def select(self, timeout: float | None = None):
        ready = super().select(0)
        if ready or (timeout is not None and timeout <= 0):
            return ready
        if timeout is None or self._loop.running_jobs > 0:
            return super().select(None)
        self._loop.advance(timeout)
        return []


class VirtualTimeLoop(asyncio.SelectorEventLoop):
    def __init__(self):
        self._now = 0.0
        self._epoch = time.time()
        self.running_jobs = 0
        super().__init__(_Selector(self))

    def time(self) -> float:
        return self._now

    def unix_time(self) -> float:
        return self._epoch + self._now

    def advance(self, seconds: float) -> None:
        self._now += seconds

    def run_in_executor(self, executor, func, *args):
        self.running_jobs += 1
        future = super().run_in_executor(executor, func, *args)
        future.add_done_callback(self._job_ended)
        return future

    async def shutdown_default_executor(self, *args) -> None:
        # `*args`: Python 3.12 added the `timeout` parameter.
        self.running_jobs += 1
        try:
            await super().shutdown_default_executor(*args)
        finally:
            self.running_jobs -= 1

    def sleep_in_job(self, seconds: float) -> None:
        woken = threading.Event()

        def wake() -> None:
            self.running_jobs += 1
            woken.set()

        def sleep() -> None:
            self.running_jobs -= 1
            self.call_later(seconds, wake)

        self.call_soon_threadsafe(sleep)
        woken.wait()

    def _job_ended(self, _: asyncio.Future) -> None:
        self.running_jobs -= 1
