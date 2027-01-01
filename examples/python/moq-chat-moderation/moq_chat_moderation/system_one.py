import asyncio

import aiohttp
from loguru import logger
from moq_system_one_bot import system_one_client

from moq_chat_moderation.chat import Label

# A System One starting from zero instances can answer 500. A chat message is judged only once, so it
# is asked again up to RETRIES times: the waits alone add up to the 6 minutes the startup probe lets the
# service take to start, and the time the requests take comes on top.
RETRY_SECONDS = 5.0
RETRIES = 72


def question_id(label: int) -> str:
    return f"l{label}"


def label_question(label: Label) -> dict:
    # Asked in Japanese: on Japanese chat and labels, d1-2B separated spam from ordinary chat better than
    # with the same question in English.
    meaning = f"（{label.description}）" if label.description else ""
    return {"type": "noul", "instructions": f"このチャットメッセージは「{label.name}」{meaning}に当てはまりますか？"}


class SystemOneClient(system_one_client.SystemOneClient):
    async def label_probabilities(self, text: str, labels: tuple[Label, ...]) -> list[float]:
        """Probabilities in the order of `labels`."""
        request = {
            "state": text,
            "questions": {question_id(index): label_question(label) for index, label in enumerate(labels)},
        }
        # Held across the retries, so the status does not read ready between two of them.
        async with self._status.request():
            answers = await self._ask_again_on_500(request)
        return [float(answers[question_id(index)]["noul"]) for index in range(len(labels))]

    async def _ask_again_on_500(self, request: dict) -> dict:
        for _ in range(RETRIES):
            try:
                return await self.ask(request)
            except aiohttp.ClientResponseError as error:
                if error.status != 500:
                    raise
                logger.info(f"System One answered 500; asking again in {RETRY_SECONDS}s")
            await asyncio.sleep(RETRY_SECONDS)
        return await self.ask(request)
