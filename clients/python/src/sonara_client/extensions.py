"""Extension namespaces (spec sections 4.2 to 4.4).

Each method sends one protocol message as is; all behaviour lives in the
runtime. A runtime that does not offer the extension (or no client enabled
it in ``hello``) answers ``E_UNSUPPORTED``. ``extra`` keyword fields are
sent along unchanged, for fields a later protocol minor adds.
"""
from __future__ import annotations

from typing import Any, Callable, Optional, Sequence, Union

Send = Callable[[str, dict], dict]
Turn = Union[str, int]


def _defined(fields: dict) -> dict:
    return {k: v for k, v in fields.items() if v is not None}


class Channels:
    """``channels``: named sources, each with its own queue and policy."""

    def __init__(self, send: Send):
        self._send = send

    def open(self, channel: str, label: Optional[str] = None, host_tab: Optional[str] = None,
             policy: Optional[str] = None, keep_label: Optional[bool] = None,
             **extra: Any) -> dict:
        """``channel_open`` (policy ``latest`` or ``queue``; ``keep_label``: an
        open channel keeps the label it has, runtime 0.20.3)."""
        return self._send("channel_open", _defined(
            {**extra, "channel": channel, "label": label, "host_tab": host_tab, "policy": policy,
             "keep_label": keep_label}))

    def close(self, channel: str, **extra: Any) -> dict:
        """``channel_close``."""
        return self._send("channel_close", _defined({**extra, "channel": channel}))

    def focus(self, channel: str, **extra: Any) -> dict:
        """``focus``: bring a channel to the front."""
        return self._send("focus", _defined({**extra, "channel": channel}))

    def speak(self, channel: str, text: str, mode: Optional[str] = None, interrupt: Optional[bool] = None,
              label: Optional[str] = None, **extra: Any) -> Optional[int]:
        """``speak`` on a channel; the item id, or None while the message waits
        in its channel (behind other messages or an announcement)."""
        r = self._send("speak", _defined({**extra, "channel": channel, "text": text, "mode": mode,
                                          "interrupt": interrupt, "label": label}))
        return r["item_id"]

    def control(self, channel: str, action: str, **extra: Any) -> None:
        """``control`` scoped to a channel."""
        self._send("control", _defined({**extra, "channel": channel, "action": action}))

    def next_channel(self, **extra: Any) -> Optional[str]:
        """``control`` ``next_channel``; the channel switched to, or None when
        no channel is open."""
        return self._send("control", _defined({**extra, "action": "next_channel"}))["channel"]

    def flush(self, **extra: Any) -> dict:
        """``control`` ``flush``: stop only the session being read (the flush hotkey, #228)."""
        return self._send("control", _defined({**extra, "action": "flush"}))

    def back(self, **extra: Any) -> dict:
        """``control`` ``back`` (protocol 1.10, a tap on Up, #299): back one section of
        the message being read. The reply's ``channel`` is the session (``None`` for a
        replay while idle) and ``to`` is ``chunk``, ``entry``, ``first`` or ``replay``."""
        return self._send("control", _defined({**extra, "action": "back"}))


class Agent:
    """``agent`` (needs ``channels``): streaming turns, decisions, earcons."""

    def __init__(self, send: Send):
        self._send = send

    def stream(self, channel: str, turn: Turn, delta: str, index: int, final: bool,
               t: Optional[float] = None, **extra: Any) -> dict:
        """``stream``: one delta of a turn's text (``t``: sender start time).

        ``lead_in=True`` in ``extra`` (protocol 1.13, #323): the text before a
        question, sent with it; the same text again later in the turn is not
        read twice. It may also come after an ``ask`` marked
        ``lead_in_pending`` (protocol 1.16, runtime 0.37.0), with its
        ``lead_in_id``; an empty ``delta`` then says there is none.
        """
        return self._send("stream", _defined({**extra, "channel": channel, "turn": turn, "delta": delta,
                                              "index": index, "final": final, "t": t}))

    def turn_start(self, channel: str, turn: Turn, **extra: Any) -> dict:
        """``turn_start``. ``woken`` (protocol 1.18, runtime 0.40.1): true for
        a turn the user did not start; it is read after the last reply."""
        return self._send("turn_start", _defined({**extra, "channel": channel, "turn": turn}))

    def turn_end(self, channel: str, turn: Turn, **extra: Any) -> dict:
        """``turn_end``. ``reply`` (protocol 1.14, runtime 0.35.0): the turn's
        final reply, read alone with the agent key ``read_mode`` ``"final"``."""
        return self._send("turn_end", _defined({**extra, "channel": channel, "turn": turn}))

    def ask(self, channel: str, kind: str, text: str, options: Optional[Sequence[Any]] = None,
            **extra: Any) -> dict:
        """``ask``: ``question``, ``permission`` or ``plan``, spoken with priority.

        A question of a set (protocol 1.6, runtime 0.22.0) passes ``set_index``
        (0-based) and ``set_size``. By default (agent key ``question_step``
        ``"off"``, protocol 1.11, runtime 0.32.0) every question of the set is
        read in order, "Question k of N."; with ``set question_step "on"``
        only question 1 is read and the others wait for ``next_question``.
        ``lead_in_pending=True`` with ``lead_in_id`` (protocol 1.16, runtime
        0.37.0): the question waits up to 2 s for a ``stream`` with ``lead_in``
        and that id sent after it. Protocol 1.17 (runtime 0.40.0): the kind
        ``message``, words to the user while the agent works on, and
        ``standalone=True`` on a permission that is not the prompt of the
        question that waits.
        """
        return self._send("ask", _defined({**extra, "channel": channel, "kind": kind, "text": text,
                                           "options": list(options) if options is not None else None}))

    def next_question(self, **extra: Any) -> dict:
        """``control`` ``next_question`` (protocol 1.6): question 1 from the
        message text, else the next question of the set. Returns ``{channel,
        question, of, edge}``, ``channel`` None when no session has a set."""
        return self._send("control", _defined({**extra, "action": "next_question"}))

    def previous_question(self, **extra: Any) -> dict:
        """``control`` ``previous_question`` (protocol 1.6): question 1 from the
        message text, else the question before (question 1 again on question 1)."""
        return self._send("control", _defined({**extra, "action": "previous_question"}))

    def question_shown(self, channel: str, text: Optional[str] = None, review: bool = False,
                       **extra: Any) -> dict:
        """``question_shown`` (protocol 1.12, #323): the terminal shows ``text``, a
        question of the session's set as on screen, or with ``review=True`` the
        review of the answers. Reply: ``moved``, ``question``, ``of``.
        ``set_index`` (0-based) and ``set_size`` (protocol 1.17, runtime
        0.40.0) find the question by its number; ``text`` may then be a part
        of it or ``""``."""
        shown = {"review": True} if review else {"text": text}
        return self._send("question_shown", _defined({**extra, "channel": channel, **shown}))

    def earcon(self, kind: str, **extra: Any) -> dict:
        """``earcon``."""
        return self._send("earcon", _defined({**extra, "kind": kind}))

    def set_mute_level(self, level: int) -> dict:
        """``set mute_level`` 0, 1 or 2."""
        return self._send("set", {"key": "mute_level", "value": level})

    def set_summaries(self, value: dict) -> dict:
        """``set summaries``."""
        return self._send("set", {"key": "summaries", "value": value})


class System:
    """``system`` (Windows): other apps' audio, global hotkeys, the settings page."""

    def __init__(self, send: Send):
        self._send = send

    def set_audio_mode(self, mode: str) -> dict:
        """``set audio_mode`` (``duck``, ``pause`` or ``off``)."""
        return self._send("set", {"key": "audio_mode", "value": mode})

    def set_duck_level(self, level: int) -> dict:
        """``set duck_level``."""
        return self._send("set", {"key": "duck_level", "value": level})

    def set_hotkeys(self, hotkeys: dict) -> dict:
        """``set hotkeys``."""
        return self._send("set", {"key": "hotkeys", "value": hotkeys})

    def settings_url(self) -> str:
        """``get settings_url``."""
        return self._send("get", {"key": "settings_url"})["value"]
