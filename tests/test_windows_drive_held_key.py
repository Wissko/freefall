"""In Windows Drive, a line that would ask the user while the agent holds a
key other than Shift, Ctrl, Alt or Win is refused in the brain before any
confirm.request, with a reason the agent can act on ("held_key: release
return first. ..."). Asked, the Windows client would let go of every held
key and say no at once without showing the question (clients/core
session.rs ask_user, reasons::HELD_KEY), and confirm.reply has no field for
why. A fake planner, decider and client: no real model or OS input."""

import asyncio
import json
import re
from pathlib import Path

import pytest

from freefall.config import Config
from freefall.providers.fake import FakeProvider
from freefall.server.dispatch import held_key_refusal
from freefall.server.session import Session
from freefall.types import Frame

from brain_host import as_brain_host
from test_server import client, send, until

ROOT = Path(__file__).resolve().parents[1]
PLAN_RS = ROOT / "clients/core/src/plan.rs"

RULE = (
    "In Windows Drive a step that needs the user's yes cannot run while a key other than Shift, Ctrl, Alt or Win "
    "is held."
)


def reason(names: str) -> str:
    return f"held_key: release {names} first. {RULE}"


# ------------------------------------------------------------ the reason
def test_a_held_return_refuses_and_says_what_to_release():
    assert held_key_refusal(["return"], "drive", "windows") == reason("return")
    # Held modifiers are not named: they never stop a question.
    assert held_key_refusal(["control", "return", "shift"], "drive", "windows") == reason("return")


def test_the_keys_are_named_as_the_agent_wrote_them():
    assert held_key_refusal(["enter"], "drive", "windows") == reason("enter")
    assert held_key_refusal(["return", "a"], "drive", "windows") == reason("a and return")
    assert held_key_refusal(["f4", "backspace", "a"], "drive", "windows") == reason("a, backspace and f4")


@pytest.mark.parametrize("held", [[], ["mouse"], ["mouse_left"], ["shift", "rightcontrol", "alt", "win"]])
def test_modifiers_and_mouse_buttons_never_refuse(held):
    assert held_key_refusal(held, "drive", "windows") is None


def test_only_windows_drive_refuses():
    for mode in ("dry-run", "background", "guide"):
        assert held_key_refusal(["return"], mode, "windows") is None
    for platform in ("macos", "linux"):
        assert held_key_refusal(["return"], "drive", platform) is None


def test_the_brain_platform_default_counts(monkeypatch):
    from freefall import platforms

    monkeypatch.setattr(platforms, "local_platform", lambda: "windows")
    assert held_key_refusal(["return"], "drive", None) == reason("return")
    monkeypatch.setattr(platforms, "local_platform", lambda: "macos")
    assert held_key_refusal(["return"], "drive", None) is None


# Keys the Windows client holds that act when they go down (from its own
# is_modifier test in clients/core/src/plan.rs).
ACTING = ["return", "enter", "backspace", "delete", "forwarddelete", "space", "tab", "escape", "capslock", "a", "1"]


def test_the_brain_counts_the_modifiers_the_windows_client_counts():
    src = PLAN_RS.read_text(encoding="utf-8")
    body = re.search(r"pub fn is_modifier\(key: &str\) -> bool \{(.*?)\n\}", src, re.S)
    assert body is not None, "is_modifier moved: update this test"
    modifiers = re.findall(r'"([a-z]+)"', body.group(1))
    assert {"shift", "ctrl", "alt", "win", "rightcmd"} <= set(modifiers)
    for key in modifiers:
        assert held_key_refusal([key], "drive", "windows") is None, key
    for key in ACTING + ["+", "f4", "fn"]:
        assert held_key_refusal([key], "drive", "windows") == reason(key), key


# ------------------------------------------------------------ an act
def session(monkeypatch, platform="windows", mode="drive", risk=4):
    """A session for a client on `platform` in `mode`, Drive allowed, with
    one 80x60 frame. The fake decider scores every risk question `risk`
    (0 to 4; 4 asks)."""
    as_brain_host(monkeypatch, platform)
    monkeypatch.setenv("FREEFALL_FAKE_ANSWERS", json.dumps({"risk": risk}))
    s = Session(Config(provider="fake", decider="fake"))
    s.local = False
    s.platform = platform
    s.mode, s.consent, s.modes = mode, True, {"dry-run", "background", "drive"}
    s.ring.push(Frame(b"test", 80, 60, 0))
    return s


def act(monkeypatch, lines, *, reported=None, on_posted=lambda s, line: None, **kw):
    """Run `lines` as an MCP act runs them (SessionBrain.raw), with a fake
    client that acknowledges every line; the user says yes to every
    question. `reported`: the held keys the client reported before the act.
    Returns the act's result, the lines posted, the questions asked (their
    summaries), the brain, the gate's outcomes and the keys held after it."""
    s = session(monkeypatch, **kw)
    posted, asked, outcomes = [], [], []

    async def emit(kind, **data):
        if kind == "computer.safety.finished" and "outcome" in data:
            outcomes.append((data["outcome"], data["reason"]))

    async def request(key, kind, timeout, **data):
        if kind == "confirm.request":
            asked.append(data["summary"])
            return True
        line = data["cmds"][0]["line"]
        posted.append(line)
        on_posted(s, line)
        return {"ok": True}

    async def go():
        s.emit, s.request = emit, request
        if reported is not None:
            s.state["held"] = reported
        try:
            brain = s.brain()
            result = await brain.raw(lines)
            return result, brain, set(s.held)  # before close, which ends with Listening
        finally:
            await s.close()

    result, brain, held = asyncio.run(go())
    return result, posted, asked, brain, outcomes, held


def test_a_line_that_would_ask_with_return_held_is_refused_before_any_question(monkeypatch):
    result, posted, asked, brain, outcomes, held = act(monkeypatch, ["hold return", "click 10 10", "press a"])
    # hold return asked (nothing was held then) and ran. The click never
    # asked and never went out, and the act stopped there as for any denial.
    assert asked == ["hold return"]
    assert posted == ["hold return"]
    assert result == ["hold return (ok)", f"click 10 10 (denied: {reason('return')})"]
    assert outcomes[-1] == ("block", reason("return"))
    assert brain.killswitch.stopped and brain.killswitch.reason == "command failed or denied"
    # Nothing was let go for it: the agent releases the key, then runs the line again.
    assert held == {"return"}


def test_the_refusal_names_the_key_as_the_agent_wrote_it(monkeypatch):
    result, posted, asked, *_ = act(monkeypatch, ["hold Enter", "click 10 10"])
    assert posted == ["hold Enter"]
    assert result[-1] == f"click 10 10 (denied: {reason('enter')})"


def test_with_only_control_held_the_line_asks_as_before(monkeypatch):
    result, posted, asked, *_ = act(monkeypatch, ["hold control", "click 10 10"])
    assert asked == ["click 10 10 (held: control)"]
    assert posted == ["hold control", "click 10 10"]
    assert result[-1] == "click 10 10 (ok)"


@pytest.mark.parametrize("platform, mode", [("macos", "drive"), ("linux", "drive"), ("windows", "background")])
def test_other_clients_and_modes_still_ask_with_return_held(monkeypatch, platform, mode):
    result, posted, asked, *_ = act(monkeypatch, ["hold return", "click 10 10"], platform=platform, mode=mode)
    assert asked == ["hold return", "click 10 10 (held: return)"]
    assert posted == ["hold return", "click 10 10"]


def test_with_return_held_a_line_that_does_not_ask_still_runs(monkeypatch):
    result, posted, asked, *_ = act(monkeypatch, ["hold return", "click 10 10"], risk=0)
    # Holding Return asks whatever the score (nothing names the focused element); the click does not ask.
    assert asked == ["hold return (the focused element is unknown)"]
    assert posted == ["hold return", "click 10 10"]
    assert result[-1] == "click 10 10 (ok)"


def test_a_key_only_the_client_reports_held_counts_too(monkeypatch):
    result, posted, asked, *_ = act(monkeypatch, ["click 10 10"], reported=["enter"])
    assert asked == [] and posted == []
    assert result == [f"click 10 10 (denied: {reason('enter')})"]


def test_a_late_report_of_a_key_this_act_let_go_does_not_refuse(monkeypatch):
    """The client reports its keys after its acknowledgement and next frame:
    just after `release return` its last report may still say return."""

    def report(s, line):
        if line == "hold return":
            s.state["held"] = ["return"]  # no report after the release yet

    result, posted, asked, *_ = act(monkeypatch, ["hold return", "release return", "click 10 10"], on_posted=report)
    assert asked == ["hold return", "click 10 10"]
    assert posted == ["hold return", "release return", "click 10 10"]


def test_release_all_lets_go_of_the_keys_the_client_reported(monkeypatch):
    result, posted, asked, *_ = act(monkeypatch, ["release all", "click 10 10"], reported=["enter"])
    assert asked == ["click 10 10"]
    assert posted == ["release all", "click 10 10"]


def test_mid_drag_the_client_keeps_its_own_rule(monkeypatch):
    # With a mouse button down the client lets go where it went down and
    # says no (reasons::MID_DRAG): the brain asks as before.
    result, posted, asked, *_ = act(monkeypatch, ["click 10 10"], reported=["mouse_left", "return"])
    assert asked == ["click 10 10"]


# ------------------------------------------------------------ a task
def test_a_task_stops_on_the_refusal_as_on_any_denial(monkeypatch):
    s = session(monkeypatch)
    posted, asked = [], []

    async def emit(kind, **data):
        pass

    async def request(key, kind, timeout, **data):
        if kind == "confirm.request":
            asked.append(data["summary"])
            return True
        posted.append(data["cmds"][0]["line"])
        return {"ok": True}

    async def go():
        s.emit, s.request = emit, request
        try:
            brain = s.brain(model=FakeProvider(script=['hold return\nclick 10 10\ndone "clicked"\n']))
            return await brain.run("click with return held"), brain
        finally:
            await s.close()

    result, brain = asyncio.run(go())
    assert asked == ["hold return"] and posted == ["hold return"]
    assert result.status == "stopped" and brain.killswitch.reason == "command failed or denied"
    assert f"click 10 10 (denied: {reason('return')})" in brain.confirmed


# ------------------------------------------------------------ on the wire
def test_over_the_wire_no_question_and_no_command_go_out(monkeypatch):
    as_brain_host(monkeypatch, "windows")
    monkeypatch.setenv("FREEFALL_FAKE_ANSWERS", json.dumps({"risk": 4}))

    async def run():
        async with client("drive", platform="windows", drive_consent=True) as (ws, s):
            work = asyncio.create_task(s.call("act", lines=["hold return", "click 10 10"]))
            q = await until(ws, "confirm.request")
            assert q["summary"] == "hold return"
            await send(ws, "confirm.reply", confirm_id=q["confirm_id"], approved=True)
            c = (await until(ws, "computer.commands"))["cmds"][0]
            assert c["line"] == "hold return"
            await send(ws, "computer.command.results", results=[dict(cmd_id=c["cmd_id"], at=1, ok=True)])
            await send(ws, "client.state", held=["return"], pointer=dict(x=1, y=1))
            kinds = []
            async with asyncio.timeout(5):
                while True:
                    event = json.loads(await ws.recv())
                    kinds.append(event["type"])
                    if event["type"] == "computer.label.updated" and event["data"]["label"] == "Listening":
                        break
            assert "confirm.request" not in kinds and "computer.commands" not in kinds
            assert await work == ["hold return (ok)", f"click 10 10 (denied: {reason('return')})"]

    asyncio.run(run())
