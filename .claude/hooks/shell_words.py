"""Splits a shell command line for the PreToolUse hooks."""

import shlex

# Words after which the command they precede still runs.
PREFIX_WORDS = {"if", "then", "elif", "else", "while", "until", "do", "!", "{", "time"}


def command_words(words):
    """Drops the leading reserved words, and the `-p` of `time -p`."""
    start = 0
    while start < len(words) and (words[start] in PREFIX_WORDS or words[start - 1 : start + 1] == ["time", "-p"]):
        start += 1
    return words[start:]


def simple_commands(command):
    lexer = shlex.shlex(command, posix=True, punctuation_chars=";&|()\n")
    lexer.whitespace = " \t\r"
    lexer.commenters = ""
    lexer.whitespace_split = True
    try:
        tokens = list(lexer)
    except ValueError:
        return
    words = []
    for token in [*tokens, ";"]:
        if token.strip(";&|()\n"):
            words.append(token)
        else:
            if command_words(words):
                yield command_words(words)
            words = []
