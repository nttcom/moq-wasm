#!/usr/bin/env python3
"""Stop hook: asks for a Japanese reply when the last human message is Japanese.

Ignores injected user entries, stays silent for English subagent tasks, and blocks at most once
via `stop_hook_active`.
"""

import json
import re
import sys

KANA = re.compile(r"[\u3040-\u30ff\uff66-\uff9f]")
JAPANESE = re.compile(r"[\u3040-\u30ff\u3400-\u4dbf\u4e00-\u9fff\uff66-\uff9f]")
FENCED = re.compile(r"```.*?```", re.S)
PASTED = re.compile(r"<pasted_content\b.*?</pasted_content[^>]*>", re.S)
QUOTED = re.compile(r'"[^"\n]*"|“[^”\n]*”')
INLINE = re.compile(r"`[^`]*`")
URL = re.compile(r"https?://\S+")
NON_REPLY = re.compile(r"^(?:You've (?:hit|reached) your .* limit|API Error\b)")
INJECTED_PREFIXES = (
    "<system-reminder>",
    "<task-notification>",
    "[SYSTEM NOTIFICATION",
    "This session is being continued from a previous conversation",
    "Base directory for this skill:",
    "Delegated task node:",
    "[T3 Code:",
    "Context handoff",
    "Note: the T3 server restarted",
    "<command-name>",
    "<local-command-stdout>",
    "<local-command-caveat>",
    "[Request interrupted by user]",
    "<fork-boilerplate>",
)
MIN_JUDGEABLE = 20


def strip_prose(text):
    return URL.sub(" ", INLINE.sub(" ", FENCED.sub(" ", text)))


def human_message(entry):
    if entry.get("isMeta") or entry.get("isCompactSummary"):
        return None
    content = entry.get("message", {}).get("content")
    if isinstance(content, str):
        text = content
    elif isinstance(content, list):
        if any(isinstance(block, dict) and block.get("type") == "tool_result" for block in content):
            return None
        text = "\n".join(
            block.get("text", "") for block in content if isinstance(block, dict) and block.get("type") == "text"
        )
    else:
        return None
    if not text.strip() or text.lstrip().startswith(INJECTED_PREFIXES):
        return None
    return text


def read_transcript(path):
    entries = []
    try:
        with open(path, encoding="utf-8") as file:
            for line in file:
                try:
                    entries.append(json.loads(line))
                except json.JSONDecodeError:
                    continue
    except OSError:
        return []
    return entries


def last_human_message(entries):
    text = None
    for entry in entries:
        if entry.get("type") == "user":
            candidate = human_message(entry)
            if candidate is not None:
                text = candidate
    return text


def last_assistant_text(entries):
    text = None
    for entry in entries:
        if entry.get("type") != "assistant":
            continue
        content = entry.get("message", {}).get("content", [])
        if not isinstance(content, list):
            continue
        joined = "\n".join(
            block.get("text", "") for block in content if isinstance(block, dict) and block.get("type") == "text"
        )
        if joined.strip():
            text = joined
    return text


def is_subagent(transcript_path, call):
    return "/subagents/" in transcript_path or bool(call.get("agent_id") or call.get("agent_type"))


def looks_english(text):
    ascii_letters = len(re.findall(r"[A-Za-z]", text))
    kana = len(KANA.findall(text))
    return ascii_letters > 4 * kana


def block_reason(call):
    if call.get("stop_hook_active"):
        return None
    transcript_path = call.get("transcript_path") or ""
    entries = read_transcript(transcript_path)
    human = last_human_message(entries)
    if human is None or not KANA.search(QUOTED.sub(" ", strip_prose(PASTED.sub(" ", human)))):
        return None
    if is_subagent(transcript_path, call) and looks_english(human):
        return None
    assistant = call.get("last_assistant_message") or last_assistant_text(entries)
    if not assistant or NON_REPLY.match(assistant.strip()):
        return None
    prose = strip_prose(assistant)
    if len(re.sub(r"\s+", "", prose)) < MIN_JUDGEABLE or JAPANESE.search(prose):
        return None
    return (
        "The last user message is in Japanese, but the final reply has no Japanese. Rewrite the reply in Japanese, "
        "unless the user asked for this reply in another language."
    )


def main():
    try:
        call = json.load(sys.stdin)
    except json.JSONDecodeError:
        return
    reason = block_reason(call)
    if reason:
        print(json.dumps({"decision": "block", "reason": reason}))


if __name__ == "__main__":
    main()
