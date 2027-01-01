"""Splits a shell command line for the PreToolUse hooks."""

import re
import shlex

# Words after which the command they precede still runs.
PREFIX_WORDS = {"if", "then", "elif", "else", "while", "until", "do", "!", "{", "time"}
OPERATOR = re.compile(r"&&|\|\||;;|[;&|()\n]")


def command_words(words):
    """Drops the leading reserved words, and the `-p` of `time -p`."""
    start = 0
    while start < len(words) and (words[start] in PREFIX_WORDS or words[start - 1 : start + 1] == ["time", "-p"]):
        start += 1
    return words[start:]


def commands_and_operators(command):
    """Yields (words, operator) in order; `words` is empty between two operators."""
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
            for operator in OPERATOR.findall(token):
                yield words, operator
                words = []


def simple_commands(command):
    for words, _ in commands_and_operators(command):
        if command_words(words):
            yield command_words(words)
