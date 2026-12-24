# [XS] State or enforce the chat moderation retry bound

Next: correct the comment at `examples/python/moq-chat-moderation/moq_chat_moderation/system_one.py:10`, or stop on a deadline instead of a count.

## Goal

"About 6 minutes" is not an upper bound: 72 retries count attempts, and each adds its own request time to the 5 s wait, so later chat messages can wait longer.
