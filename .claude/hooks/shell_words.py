"""Splits a shell command line for the PreToolUse hooks."""

import shlex


def simple_commands(command):
    """Yields the words of each simple command in `command`, and nothing if it does not lex."""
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
        elif words:
            yield words
            words = []
