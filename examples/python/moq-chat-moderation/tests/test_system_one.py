import aiohttp
import pytest
from moq_bot_job.identity_token import IdentityToken
from moq_system_one_bot.system_one_status import SystemOneStatus
from moq_system_one_bot.testing import RecordingPublication

from moq_chat_moderation import system_one
from moq_chat_moderation.chat import Label
from moq_chat_moderation.system_one import SystemOneClient

LABELS = (Label("暴言", "相手を侮辱・攻撃・脅す"), Label("スパム", ""))


async def identity_token_value() -> str:
    return "identity-token"


@pytest.fixture
def no_retry_delay(monkeypatch):
    monkeypatch.setattr(system_one, "RETRY_SECONDS", 0)


async def test_label_probabilities_are_the_noul_answers_in_label_order(fake_system_one_server):
    # Arrange
    async with aiohttp.ClientSession() as session:
        client = SystemOneClient(session, fake_system_one_server.url, SystemOneStatus())

        # Act
        probabilities = await client.label_probabilities("you are an idiot", LABELS)

    # Assert
    assert probabilities == [0.9, 0.1]


async def test_request_asks_one_noul_per_label_without_credentials(fake_system_one_server):
    # Arrange
    async with aiohttp.ClientSession() as session:
        client = SystemOneClient(session, fake_system_one_server.url, SystemOneStatus())

        # Act
        await client.label_probabilities("you are an idiot", LABELS)

    # Assert
    [(authorization, request)] = fake_system_one_server.requests
    assert authorization is None
    assert request["state"] == "you are an idiot"
    assert request["questions"] == {
        "l0": {"type": "noul", "instructions": "このチャットメッセージは「暴言」（相手を侮辱・攻撃・脅す）に当てはまりますか？"},
        "l1": {"type": "noul", "instructions": "このチャットメッセージは「スパム」に当てはまりますか？"},
    }


async def test_request_carries_the_identity_token_as_bearer(fake_system_one_server):
    # Arrange
    async with aiohttp.ClientSession() as session:
        token = IdentityToken(identity_token_value)
        client = SystemOneClient(session, fake_system_one_server.url, SystemOneStatus(), token)

        # Act
        await client.label_probabilities("hello", LABELS)

    # Assert
    [(authorization, _)] = fake_system_one_server.requests
    assert authorization == "Bearer identity-token"


async def test_a_500_from_a_starting_system_one_is_asked_again(fake_system_one_server, no_retry_delay):
    # Arrange
    fake_system_one_server.failures = [500, 500]
    status = SystemOneStatus()
    publication = RecordingPublication()
    await status.publish_on(publication)
    async with aiohttp.ClientSession() as session:
        client = SystemOneClient(session, fake_system_one_server.url, status)

        # Act
        probabilities = await client.label_probabilities("you are an idiot", LABELS)

    # Assert: the status reads starting until the answer, not ready between the requests
    assert probabilities == [0.9, 0.1]
    assert len(fake_system_one_server.requests) == 3
    states = [(await publication.next_write())[1]["system_one"] for _ in range(3)]
    assert states == ["ready", "starting", "ready"]


@pytest.mark.parametrize(("failures", "requests"), [([500, 500], 2), ([422], 1)])
async def test_a_500_past_the_retries_and_any_other_status_raise(
    fake_system_one_server, no_retry_delay, monkeypatch, failures, requests
):
    # Arrange
    monkeypatch.setattr(system_one, "RETRIES", 1)
    fake_system_one_server.failures = list(failures)
    async with aiohttp.ClientSession() as session:
        client = SystemOneClient(session, fake_system_one_server.url, SystemOneStatus())

        # Act
        with pytest.raises(aiohttp.ClientResponseError) as raised:
            await client.label_probabilities("you are an idiot", LABELS)

    # Assert
    assert raised.value.status == failures[0]
    assert len(fake_system_one_server.requests) == requests
