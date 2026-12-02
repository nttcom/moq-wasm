import asyncio


async def read(iterator):
    return await anext(iterator)


def cancel_as_it_resumes(task: asyncio.Task) -> asyncio.Future[None]:
    loop = asyncio.get_running_loop()
    cancelled = loop.create_future()

    def poll() -> None:
        waiting_on = task._fut_waiter
        if task.done():
            cancelled.set_exception(AssertionError("the task finished before it was cancelled"))
        elif waiting_on is not None and waiting_on.done():
            task.cancel()
            cancelled.set_result(None)
        else:
            loop.call_soon(poll)

    loop.call_soon(poll)
    return cancelled
