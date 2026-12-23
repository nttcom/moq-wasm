# [XS] Compare the encrypted audio with the payload that was sent

Next: change `b"opus secret"` to `b"opus secret 2"` at `sdk/python/tests/test_e2ee.py:261`.

## Goal

`test_a_subscriber_without_the_key_receives_nothing_decodable` fails when the audio payload goes out in plaintext. The object it reads is the second push, `b"opus secret 2"`, so the assertion passes either way; only the header check on the next line can catch it.
