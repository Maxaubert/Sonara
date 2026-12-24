"""The hook adapter for the Codex CLI (``sonara-hook --host codex``) end to end:
hook payloads and session file rows shaped as Codex 0.180 writes them."""
from __future__ import annotations

import json

import pytest

import harness

SESSION = "01a00000-0000-7000-8000-000000000001"
TURN = "01a00000-0000-7000-8000-0000000000aa"


@pytest.fixture(scope="module")
def hook_exe():
    exe = harness.find_hook()
    if exe is None or not exe.is_file():
        pytest.fail("sonara-hook not found: run 'cargo build -p sonara-hook' or set SONARA_HOOK")
    return exe


class Codex:
    def __init__(self, exe, rt, tmp_path, source="cli"):
        self.exe, self.rt = exe, rt
        self.file = tmp_path / "rollout.jsonl"
        self.row("session_meta", {"source": source, "thread_source": "user"})
        self.row("event_msg", {"type": "task_started", "turn_id": TURN, "turn_attribution": {
            "turn_trigger": "exec" if source == "exec" else "user"}})
        self.reviewer("user")

    def row(self, kind, payload):
        with self.file.open("a", encoding="utf-8", newline="\n") as f:
            f.write(json.dumps({"type": kind, "payload": payload}) + "\n")

    def reviewer(self, who):
        self.row("turn_context", {"turn_id": TURN, "approvals_reviewer": who})

    def says(self, text):
        self.row("event_msg", {"type": "item_completed", "turn_id": TURN, "item": {
            "type": "AgentMessage", "content": [{"type": "Text", "text": text}]}})

    def hook(self, event, **payload):
        # The tab of whoever started Codex's shared server.
        h = harness.Hook(self.exe, self.rt.home, event, {"FLARE_TAB_ID": "wrong-tab"}, host="codex")
        assert h.send({"session_id": SESSION, "turn_id": TURN, "cwd": "/w/proj",
                       "transcript_path": str(self.file), **payload}) == 0

    def tool(self, event, name, tool_input, call="call_1"):
        self.hook(event, tool_name=name, tool_input=tool_input, tool_use_id=call)


@pytest.fixture
def codex(hook_exe, rt, tmp_path):
    return Codex(hook_exe, rt, tmp_path)


def listener(rt):
    c = rt.tcp(extensions=["agent"])
    assert c.request({"type": "subscribe", "events": ["state", "earcons"]})["ok"]
    c.state()
    return c


def read(c, n):
    """The first chunk of the next ``n`` items read."""
    return [text for text, _ in harness.heard(c, n)]


FORM = {"questions": [
    {"id": "a", "header": "Colour", "question": "Pick a colour?",
     "options": [{"label": "Red", "description": "Warm."}, {"label": "Blue", "description": "Cool."}]},
    {"id": "b", "header": "Size", "question": "Pick a size?",
     "options": [{"label": "Small", "description": "Light."}, {"label": "Large", "description": "Big."}]}]}


def test_a_codex_turn_is_read_at_its_end(codex, rt):
    c = listener(rt)
    codex.hook("UserPromptSubmit", prompt="hi")
    codex.says("All done here.")
    codex.hook("Stop", last_assistant_message="All done here.")
    assert read(c, 1) == ["All done here."]


def test_a_question_is_read_after_its_lead_in_and_followed_on_screen(codex, rt):
    c = listener(rt)
    codex.hook("UserPromptSubmit", prompt="hi")
    codex.says("Soup is warm.")
    codex.tool("PreToolUse", "request_user_input", FORM)
    assert read(c, 2) == ["Soup is warm.", "Question 1 of 2."]
    # Flare names its own tab; the hook's was another tab's and is not sent.
    r = c.request({"type": "question_shown", "host_tab": "right-tab", "text": "Pick a size?"})
    assert (r["moved"], r["channel"], r["question"]) == (True, SESSION, 2)
    assert read(c, 1) == ["Question 2 of 2."]


def test_an_async_question_is_heard_although_the_agent_works_on(codex, rt):
    c = listener(rt)
    codex.hook("UserPromptSubmit", prompt="hi")
    codex.tool("PreToolUse", "request_user_input_async",
               {"questions": [{"title": "Pick a colour?", "options": ["Red", "Blue"]}]})
    codex.tool("PostToolUse", "request_user_input_async", {})
    codex.tool("ToolNotice", "Bash", {"command": "ls"}, "call_2")
    codex.hook("Stop", last_assistant_message="I wait for your answer.")
    assert read(c, 2) == ["Pick a colour?", "I wait for your answer."]


def test_an_approval_is_heard_while_an_async_question_waits(codex, rt):
    c = listener(rt)
    codex.hook("UserPromptSubmit", prompt="hi")
    codex.tool("PreToolUse", "request_user_input_async",
               {"questions": [{"title": "Pick a colour?", "options": ["Red", "Blue"]}]})
    codex.tool("ToolNotice", "Bash", {"command": "echo hi"}, "call_2")
    codex.tool("PermissionRequest", "Bash",
               {"command": "echo hi", "description": "Do you want to write a file?"}, "call_2")
    assert read(c, 2) == ["Pick a colour?", "Do you want to write a file?"]


@pytest.mark.parametrize("mode", ["done", "final", "immediate"])
def test_a_message_sent_while_the_agent_works_is_read_at_once(codex, rt, mode):
    c = listener(rt)
    assert c.request({"type": "set", "key": "read_mode", "value": mode})["ok"]
    codex.hook("UserPromptSubmit", prompt="hi")
    codex.tool("PreToolUse", "send_message_to_user_async", {"message": "I need a key."})
    assert read(c, 1) == ["I need a key."]
    codex.hook("Stop", last_assistant_message="Sent.")
    assert read(c, 1) == ["Sent."]


def test_an_approval_is_read_unless_the_automatic_reviewer_decides(codex, rt):
    c = listener(rt)
    codex.hook("UserPromptSubmit", prompt="hi")
    ask = {"command": "echo hi", "description": "Do you want to write a file?"}
    codex.reviewer("auto_review")
    codex.tool("PermissionRequest", "Bash", ask)
    codex.reviewer("user")
    codex.tool("PermissionRequest", "Bash", {**ask, "description": "Do you want to delete a file?"})
    assert read(c, 1) == ["Do you want to delete a file?"]


def test_codex_exec_says_nothing(hook_exe, rt, tmp_path):
    c = listener(rt)
    run = Codex(hook_exe, rt, tmp_path, source="exec")
    run.hook("UserPromptSubmit", prompt="hi")
    run.hook("Stop", last_assistant_message="A background answer.")
    # What the user does in the terminal is the first thing heard.
    (tmp_path / "terminal").mkdir()
    codex = Codex(hook_exe, rt, tmp_path / "terminal")
    codex.hook("Stop", last_assistant_message="A terminal answer.")
    assert read(c, 1) == ["A terminal answer."]
