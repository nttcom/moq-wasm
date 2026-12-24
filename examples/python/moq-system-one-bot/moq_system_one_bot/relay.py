import argparse
import asyncio
from collections.abc import Awaitable, Callable
from functools import partial

import aiohttp
import moq_wasm
from loguru import logger
from moq_bot_job.bot_job import BotDispatcher, BotJob
from moq_bot_job.identity_token import identity_token_from_arguments

from moq_system_one_bot.system_one_client import REQUEST_TIMEOUT

RECONNECT_DELAY_SECONDS = 2.0


async def stay_connected(
    args: argparse.Namespace, dispatcher: BotDispatcher, in_session: Callable[[moq_wasm.Session], Awaitable[None]]
) -> None:
    """Runs `in_session` on a relay session with the bot's token until it returns. Retries the first
    connection, and runs `in_session` again on a new session when `in_session` raises
    RuntimeError, each time with a new token. Raises what ended the session, such as `moq_wasm.ConnectionLost` or
    `moq_wasm.TokenExpired`."""
    token = await dispatcher.token()
    while True:
        try:
            session = await moq_wasm.connect(
                args.relay_url,
                verify_certificate=not args.insecure,
                token=token,
                refresh_token=dispatcher.refresh if token else None,
            )
        except RuntimeError as error:
            logger.warning(f"cannot connect to {args.relay_url}: {error}")
            await asyncio.sleep(RECONNECT_DELAY_SECONDS)
            token = await dispatcher.token_to_reconnect(token)
            continue
        logger.info(f"connected to {args.relay_url}")
        try:
            await session.run(in_session(session))
            return
        except RuntimeError as error:
            logger.warning(f"relay session failed: {error}")
        finally:
            await session.close()
        await asyncio.sleep(RECONNECT_DELAY_SECONDS)
        token = await dispatcher.token_to_reconnect(token)


async def run_in_room(
    args: argparse.Namespace,
    in_session: Callable[..., Awaitable[None]],
    job: BotJob,
    dispatcher: BotDispatcher,
) -> None:
    async with aiohttp.ClientSession(timeout=REQUEST_TIMEOUT) as http:
        identity_token = identity_token_from_arguments(args, http, args.system_one_url)
        await stay_connected(args, dispatcher, partial(in_session, args, http, identity_token, job))
