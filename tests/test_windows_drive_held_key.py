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
    # The question names no key: in Windows Drive a question shows only with
    # Shift, Ctrl, Alt or Win held, so the late report's return is up.
    assert asked == ["hold return", "click 10 10"]
    assert posted == ["hold return", "release return", "click 10 10"]


def test_release_all_lets_go_of_the_keys_the_client_reported(monkeypatch):
    result, posted, asked, *_ = act(monkeypatch, ["release all", "click 10 10"], reported=["enter"])
    assert asked == ["click 10 10"]
    assert posted == ["release all", "click 10 10"]


def test_mid_drag_the_client_keeps_its_own_rule(monkeypatch):
    # With a mouse button down the client lets go where it went down and
    # says no (reasons::MID_DRAG): the brain asks as before, naming the keys
    # and the button the client reports.
    result, posted, asked, *_ = act(monkeypatch, ["click 10 10"], reported=["mouse_left", "return"])
    assert asked == ["click 10 10 (held: mouse, return)"]


# ------------------------------------------------------------ names and presses
def test_a_key_the_client_reports_held_is_named_in_the_question(monkeypatch):
    """rr4-alias-phantom-modifier: a client that kept ctrl after `release
    control` reports it held. The gate counts it, and the client would press
    it again just before the approved line, so the question names it."""

    def report(s, line):
        s.state["held"] = ["ctrl"]

    result, posted, asked, brain, outcomes, held = act(
        monkeypatch, ["hold ctrl", "release control", "press return"], on_posted=report, risk=0
    )
    assert outcomes[-1] == ("confirm", "sends: control+return")
    assert asked == ["press return (held: control)"]
    assert posted == ["hold ctrl", "release control", "press return"]
    assert held == set()


@pytest.mark.parametrize("platform, mode", [("windows", "drive"), ("linux", "drive"), ("windows", "background")])
def test_a_question_names_only_the_modifiers_a_windows_drive_step_can_run_under(monkeypatch, platform, mode):
    """rr4f-held-suffix-names-keys-that-are-up: a late report of a key this act let
    go of. In Windows Drive only Shift, Ctrl, Alt and Win are named, and a
    reported modifier still is (the gate judged the line with it); other
    clients and modes name every key as before."""

    def report(s, line):
        if line == "hold return":
            s.state["held"] = ["ctrl", "return"]  # no report after the release yet

    lines = ["hold ctrl", "hold return", "release return", "click 10 10"]
    result, posted, asked, *_ = act(monkeypatch, lines, on_posted=report, platform=platform, mode=mode)
    assert posted == lines
    assert result[-1] == "click 10 10 (ok)"
    if (platform, mode) == ("windows", "drive"):
        assert asked[-1] == "click 10 10 (held: control)"
    else:
        assert asked[-1] == "click 10 10 (held: control, return)"


def test_a_held_key_is_named_once_with_its_side(monkeypatch):
    result, posted, asked, *_ = act(monkeypatch, ["click 10 10"], reported=["rightcontrol", "control"])
    assert asked == ["click 10 10 (held: control)"]

    def report(s, line):
        s.state["held"] = ["rightcontrol"]

    # Holding a modifier does not ask; the click names it once, with its side.
    result, posted, asked, *_ = act(monkeypatch, ["hold rightcontrol", "click 10 10"], on_posted=report)
    assert asked == ["click 10 10 (held: rightcontrol)"]


@pytest.mark.parametrize("word", ["backspace", "bksp"])
@pytest.mark.parametrize("step", ["click 10 10", 'type "hello world"'])
def test_a_late_report_of_a_backspace_this_act_let_go_does_not_refuse(monkeypatch, word, step):
    """cx4-2: a Windows brain names Backspace delete. Read a second time,
    that name is the Delete key, so the gate's record of `release backspace`
    did not cover the client's report from before it."""

    def report(s, line):
        if line == f"hold {word}":
            s.state["held"] = [word]  # no report after the release yet

    lines = [f"hold {word}", f"release {word}", step]
    result, posted, asked, *_ = act(monkeypatch, lines, on_posted=report)
    assert posted == lines
    assert result[-1] == f"{step} (ok)"
    # Never "(held: delete)": the Backspace is up, and delete reads as the Delete key.
    assert asked == [f"hold {word}", step]


def test_a_refusal_names_backspace_and_not_the_delete_key_let_go(monkeypatch):
    def report(s, line):
        if line == "release delete":
            s.state["held"] = ["backspace"]

    lines = ["hold backspace", "hold delete", "release delete", "press return"]
    result, posted, asked, *_ = act(monkeypatch, lines, on_posted=report, risk=0)
    assert posted == lines[:3]
    assert result[-1] == f"press return (denied: {reason('backspace')})"


@pytest.mark.parametrize("after_press", [[], ["down"]])
def test_a_press_of_a_held_key_lets_go_of_it(monkeypatch, after_press):
    """cx4-3: the Windows client presses each key of a press line down and
    up, so a key the agent held is up after a press of it. The gate's record
    decides over a report from before the press."""

    def report(s, line):
        s.state["held"] = ["down"] if line == "hold down" else after_press

    lines = ["hold down", "press down", 'type "hello world"']
    result, posted, asked, *_ = act(monkeypatch, lines, on_posted=report, risk=0)
    assert posted == lines
    assert result[-1] == 'type "hello world" (ok)'
    assert asked == ['type "hello world" (the focused element is unknown)']


def test_a_press_lets_go_of_a_key_only_the_client_reported(monkeypatch):
    lines = ["press down", 'type "hello world"']
    result, posted, asked, *_ = act(monkeypatch, lines, reported=["down"], risk=0)
    assert posted == lines
    assert result[-1] == 'type "hello world" (ok)'


def test_a_key_held_again_after_its_press_refuses(monkeypatch):
    lines = ["hold down", "press down", "hold down", 'type "hello world"']
    result, posted, asked, *_ = act(monkeypatch, lines, risk=0)
    assert posted == lines[:3] and asked == []
    assert result[-1] == f'type "hello world" (denied: {reason("down")})'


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
