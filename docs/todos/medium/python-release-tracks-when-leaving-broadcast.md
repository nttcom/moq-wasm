# [S] Release a broadcast's tracks before leaving it returns

Next: in `LocalBroadcast._leave` (`sdk/python/python/moq_wasm/media/_local_broadcast.py:329`), wait for each writer's pending release as line 342 does for the namespace.

## Goal

A Python app can enter a new broadcast on the same namespace right after `async with` ended. Today, when it left while tracks were still being registered, entering raises `RuntimeError: the session already publishes track ...` for a moment.
Leaving cancels the registrations, and `Session._release_track` (`sdk/python/python/moq_wasm/_session.py:646`) frees their names in a callback nobody waits for, although `__aexit__` documents that the namespace is free once leaving finished.
