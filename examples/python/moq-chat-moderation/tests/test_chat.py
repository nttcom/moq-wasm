import json

import pytest

from moq_chat_moderation.chat import MAX_LABELS, ChatMessage, Label


LOCATION = (1790000000000000, 0)


def payload(body: object) -> bytes:
    return json.dumps(body).encode()


def test_chat_object_carries_its_text_and_labels_at_its_location():
    body = {"text": "こんにちは", "labels": [{"name": "喜", "description": "喜んでいる、うれしい"}]}

    chat = ChatMessage.parse(payload(body), LOCATION)

    assert (chat.text, chat.labels, chat.location) == (
        "こんにちは",
        (Label("喜", "喜んでいる、うれしい"),),
        (1790000000000000, 0),
    )


def test_chat_without_labels_is_a_chat():
    chat = ChatMessage.parse(payload({"text": "hello", "labels": []}), LOCATION)

    assert chat.labels == ()


@pytest.mark.parametrize(
    "body",
    [
        "hello",
        {"text": "", "labels": []},
        {"text": "hello"},
        {"text": "hello", "labels": [{"name": "", "description": ""}]},
        {"text": "hello", "labels": [{"name": "a" * 21, "description": ""}]},
        {"text": "hello", "labels": [{"name": "a", "description": "a" * 101}]},
        {"text": "hello", "labels": [{"name": "a", "description": ""}, {"name": "a", "description": "b"}]},
        {"text": "hello", "labels": [{"name": f"l{index}", "description": ""} for index in range(MAX_LABELS + 1)]},
    ],
)
def test_invalid_chat_is_rejected(body):
    with pytest.raises(ValueError):
        ChatMessage.parse(payload(body), LOCATION)


def test_object_without_utf8_text_is_rejected():
    with pytest.raises(ValueError):
        ChatMessage.parse(b"\xff\xfe", LOCATION)
