import json
import os
import queue
import shutil
import signal
import stat
import subprocess
import sys
import threading
import time
from pathlib import Path

import pytest


class Session:
    """One client talking to a server through mcp-nap."""

    def __init__(
        self,
        folder: Path,
        idle_minutes: str = "0",
        command: list[str] | None = None,
        cwd: Path | None = None,
    ):
        project = Path(__file__).resolve().parents[1]
        if command is None:
            command = [sys.executable, str(project / "tests" / "fake_server.py")]
        environment = dict(os.environ)
        environment["XDG_CACHE_HOME"] = str(folder / "cache")
        environment["FAKE_LOG"] = str(folder / "log")
        environment["FAKE_TOOLS"] = str(folder / "tools.json")
        self.process = subprocess.Popen(
            [os.environ["MCP_NAP_BINARY"], idle_minutes, *command],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            env=environment,
            cwd=cwd,
        )
        self.last_id = 0
        self.lines = queue.Queue()
        threading.Thread(target=self.read_lines, daemon=True).start()

    def read_lines(self):
        for line in self.process.stdout:
            self.lines.put(line)

    def send(self, message: dict):
        self.process.stdin.write(json.dumps(message).encode() + b"\n")
        self.process.stdin.flush()

    def request(self, method: str, params: dict) -> int:
        self.last_id += 1
        self.send({"jsonrpc": "2.0", "id": self.last_id, "method": method, "params": params})
        return self.last_id

    def ask(self, method: str, params: dict) -> dict:
        request_id = self.request(method, params)
        answer = json.loads(self.lines.get(timeout=10))
        assert answer["id"] == request_id
        return answer

    def call(self, name: str, **arguments) -> dict:
        return self.ask("tools/call", {"name": name, "arguments": arguments})

    def greet(self) -> dict:
        greeting = self.ask("initialize", {"protocolVersion": "2025-06-18", "capabilities": {}})
        self.send({"jsonrpc": "2.0", "method": "notifications/initialized"})
        return greeting

    def close(self) -> int:
        self.process.stdin.close()
        return self.process.wait(timeout=10)


@pytest.fixture
def folder(tmp_path):
    save_tools(tmp_path, "one", "two", "three")
    return tmp_path


def save_tools(folder: Path, *names: str):
    tools = []
    for name in names:
        tools.append({"name": name, "inputSchema": {"type": "object"}})
    (folder / "tools.json").write_text(json.dumps(tools), encoding="utf-8")


def tool_names(session: Session) -> list[str]:
    names = []
    for tool in session.ask("tools/list", {})["result"]["tools"]:
        names.append(tool["name"])
    return names


def starts(folder: Path) -> list[list[int]]:
    """Process ids of the server and its helper, one pair per start."""
    pairs = []
    if not (folder / "log").exists():
        return pairs
    for line in (folder / "log").read_text(encoding="utf-8").splitlines():
        words = line.split()
        if words[0] == "start":
            pairs.append([int(words[1]), int(words[2])])
    return pairs


def is_running(process_id: int) -> bool:
    try:
        state = Path(f"/proc/{process_id}/stat").read_text(encoding="utf-8").rsplit(")", 1)[1]
    except FileNotFoundError:
        return False
    return state.split()[0] != "Z"


def assert_all_gone(process_ids: list[int]):
    deadline = time.monotonic() + 5
    left = list(process_ids)
    while left and time.monotonic() < deadline:
        time.sleep(0.05)
        for process_id in list(left):
            if not is_running(process_id):
                left.remove(process_id)
    assert left == []


def fill_cache(folder: Path):
    session = Session(folder)
    session.greet()
    session.close()
    (folder / "log").unlink()


def test_first_session_learns_the_tools_and_stops_the_server(folder):
    session = Session(folder)
    greeting = session.greet()
    assert greeting["result"]["instructions"] == "Be nice."
    assert tool_names(session) == ["one", "two", "three"]
    assert len(starts(folder)) == 1
    assert_all_gone(starts(folder)[0])
    session.close()


def test_question_before_the_greeting_does_not_start_the_server(folder):
    session = Session(folder)
    answer = session.ask("server/discover", {"_meta": {}})
    assert answer["error"]["code"] == -32601
    assert starts(folder) == []
    session.greet()
    assert tool_names(session) == ["one", "two", "three"]
    assert len(starts(folder)) == 1
    assert_all_gone(starts(folder)[0])
    session.close()


def test_next_session_does_not_start_the_server(folder):
    fill_cache(folder)
    session = Session(folder)
    assert session.greet()["result"]["instructions"] == "Be nice."
    assert tool_names(session) == ["one", "two", "three"]
    assert session.ask("ping", {})["result"] == {}
    assert session.ask("resources/list", {})["result"] == {"resources": []}
    assert session.ask("resources/templates/list", {})["error"]["code"] == -32601
    assert session.close() == 0
    assert starts(folder) == []


def test_first_call_starts_the_server_once(folder):
    fill_cache(folder)
    session = Session(folder)
    session.greet()
    assert session.call("echo", text="привет")["result"] == {"echo": {"text": "привет"}}
    assert session.call("echo", text="again")["result"] == {"echo": {"text": "again"}}
    assert len(starts(folder)) == 1
    session.close()
    assert_all_gone(starts(folder)[0])


def test_big_messages_pass_whole(folder):
    fill_cache(folder)
    session = Session(folder)
    session.greet()
    text = "x" * 3_000_000
    assert session.call("echo", text=text)["result"]["echo"]["text"] == text
    session.close()


def test_new_tools_reach_the_next_session_after_a_call(folder):
    fill_cache(folder)
    save_tools(folder, "one", "fresh")
    session = Session(folder)
    session.greet()
    assert tool_names(session) == ["one", "two", "three"]
    session.call("echo")
    session.close()
    session = Session(folder)
    session.greet()
    assert tool_names(session) == ["one", "fresh"]
    session.close()


def test_empty_tool_list_is_not_saved(folder):
    save_tools(folder)
    session = Session(folder)
    session.greet()
    session.close()
    save_tools(folder, "one")
    session = Session(folder)
    session.greet()
    assert tool_names(session) == ["one"]
    session.close()


def test_idle_server_stops_and_starts_again(folder):
    fill_cache(folder)
    session = Session(folder, idle_minutes="0.01")
    session.greet()
    session.call("echo")
    assert_all_gone(starts(folder)[0])
    assert session.call("echo", text="back")["result"] == {"echo": {"text": "back"}}
    assert len(starts(folder)) == 2
    session.close()


def test_idle_time_counts_from_the_last_answer(folder):
    fill_cache(folder)
    session = Session(folder, idle_minutes="0.02")
    session.greet()
    session.call("slow", seconds=0.3)
    answered = time.monotonic()
    while is_running(starts(folder)[0][0]):
        time.sleep(0.02)
        assert time.monotonic() - answered < 1.7
    assert time.monotonic() - answered > 1
    session.close()


def test_pings_do_not_keep_the_server_awake(folder):
    fill_cache(folder)
    session = Session(folder, idle_minutes="0.01")
    session.greet()
    session.call("echo")
    for _ in range(10):
        time.sleep(0.2)
        session.ask("ping", {})
    assert not is_running(starts(folder)[0][0])
    session.close()


def test_working_server_is_not_stopped(folder):
    fill_cache(folder)
    session = Session(folder, idle_minutes="0.005")
    session.greet()
    assert session.call("slow", seconds=1.5)["result"] == {"echo": {"seconds": 1.5}}
    assert len(starts(folder)) == 1
    session.close()


def test_cancelled_request_does_not_keep_the_server(folder):
    fill_cache(folder)
    session = Session(folder, idle_minutes="0.01")
    session.greet()
    session.call("echo")
    request_id = session.request("tools/call", {"name": "slow", "arguments": {"seconds": 60}})
    cancelled = {"requestId": request_id}
    session.send({"jsonrpc": "2.0", "method": "notifications/cancelled", "params": cancelled})
    assert_all_gone(starts(folder)[0])
    session.close()


def test_crash_gives_an_error_and_the_next_call_works(folder):
    fill_cache(folder)
    session = Session(folder)
    session.greet()
    assert "exit status: 3" in session.call("crash")["error"]["message"]
    assert_all_gone(starts(folder)[0])
    assert session.call("echo", text="alive")["result"] == {"echo": {"text": "alive"}}
    session.close()


def quit_like_claude_code(session: Session):
    session.process.send_signal(signal.SIGINT)
    time.sleep(0.1)
    session.process.send_signal(signal.SIGTERM)
    time.sleep(0.4)
    session.process.kill()
    session.process.wait(timeout=10)


def test_stubborn_server_dies_before_the_client_kills_the_proxy(folder, monkeypatch):
    fill_cache(folder)
    monkeypatch.setenv("FAKE_MODES", "stubborn")
    session = Session(folder)
    session.greet()
    session.call("echo")
    quit_like_claude_code(session)
    assert_all_gone(starts(folder)[0])


def test_client_that_quits_during_the_start_leaves_no_processes(folder, monkeypatch):
    monkeypatch.setenv("FAKE_MODES", "slow_start")
    session = Session(folder)
    session.request("initialize", {"protocolVersion": "2025-06-18", "capabilities": {}})
    deadline = time.monotonic() + 5
    while not starts(folder) and time.monotonic() < deadline:
        time.sleep(0.02)
    quit_like_claude_code(session)
    assert_all_gone(starts(folder)[0])


def test_server_gets_sigterm_before_it_is_killed(folder, monkeypatch):
    fill_cache(folder)
    monkeypatch.setenv("FAKE_MODES", "waits_for_sigterm")
    session = Session(folder)
    session.greet()
    session.call("echo")
    session.close()
    assert_all_gone(starts(folder)[0])
    log = (folder / "log").read_text(encoding="utf-8")
    assert "born with 0 blocked signals" in log
    assert log.endswith("SIGTERM\n")


def test_client_can_quit_while_the_server_does_not_read(folder):
    fill_cache(folder)
    session = Session(folder)
    session.greet()
    session.call("echo")
    session.request("tools/call", {"name": "slow", "arguments": {"seconds": 60}})
    session.request("tools/call", {"name": "echo", "arguments": {"text": "x" * 500_000}})
    # Enough for the proxy to fill the pipe of the server.
    time.sleep(0.3)
    quit_like_claude_code(session)
    assert_all_gone(starts(folder)[0])


@pytest.mark.parametrize("command", [["/no/such/server"], ["false"]])
def test_broken_server_fails_with_a_reason(folder, command):
    session = Session(folder, command=command)
    message = session.ask("initialize", {"protocolVersion": "2025-06-18"})["error"]["message"]
    assert command[0] in message
    assert session.close() == 0


@pytest.mark.parametrize("signal_number", [signal.SIGTERM, signal.SIGINT])
def test_signal_stops_the_server_too(folder, signal_number):
    fill_cache(folder)
    session = Session(folder)
    session.greet()
    session.call("echo")
    session.process.send_signal(signal_number)
    assert session.process.wait(timeout=10) == 128 + signal_number
    assert_all_gone(starts(folder)[0])


@pytest.mark.parametrize("text", ["{}", "{broken"])
def test_damaged_cache_is_written_again(folder, text):
    fill_cache(folder)
    cache_files = list((folder / "cache" / "mcp-nap").iterdir())
    assert len(cache_files) == 1
    cache_files[0].write_text(text, encoding="utf-8")
    session = Session(folder)
    assert session.greet()["result"]["instructions"] == "Be nice."
    session.close()
    assert "tools/list" in json.loads(cache_files[0].read_text(encoding="utf-8"))


def test_only_the_owner_can_open_the_cache(folder):
    fill_cache(folder)
    cache_dir = folder / "cache" / "mcp-nap"
    cache_files = list(cache_dir.iterdir())
    assert len(cache_files) == 1
    assert stat.S_IMODE(cache_dir.stat().st_mode) == 0o700
    assert stat.S_IMODE(cache_files[0].stat().st_mode) == 0o600


def test_same_command_in_another_folder_is_another_server(folder):
    for name in ("first", "second"):
        project = folder / name
        project.mkdir()
        shutil.copy(Path(__file__).with_name("fake_server.py"), project / "server.py")
        save_tools(folder, f"tool_of_{name}")
        session = Session(folder, command=[sys.executable, "server.py"], cwd=project)
        session.greet()
        assert tool_names(session) == [f"tool_of_{name}"]
        session.close()


@pytest.mark.parametrize(
    "arguments", [[], ["5"], ["soon", "true"], ["-1", "true"], ["inf", "true"]]
)
def test_wrong_arguments_print_the_usage(arguments):
    command = [os.environ["MCP_NAP_BINARY"], *arguments]
    result = subprocess.run(command, capture_output=True, text=True, timeout=10)
    assert result.returncode == 2
    assert result.stderr.startswith("usage: mcp-nap ")


def test_tools_that_are_gone_do_not_stay_in_the_cache(folder):
    fill_cache(folder)
    save_tools(folder)
    session = Session(folder)
    session.greet()
    session.call("echo")
    session.close()
    session = Session(folder)
    session.greet()
    assert tool_names(session) == []
    session.close()


def test_part_of_a_list_does_not_pass_for_the_whole_one(folder, monkeypatch):
    monkeypatch.setenv("FAKE_MODES", "broken_page")
    session = Session(folder)
    session.greet()
    assert session.ask("prompts/list", {})["error"]["code"] == -32601
    assert tool_names(session) == ["one", "two", "three"]
    session.close()


def test_repeated_page_does_not_hang_the_start(folder, monkeypatch):
    monkeypatch.setenv("FAKE_MODES", "cursor_loop")
    session = Session(folder)
    answer = session.ask("initialize", {"protocolVersion": "2025-06-18", "capabilities": {}})
    assert "repeats a page of tools/list" in answer["error"]["message"]
    session.close()


def test_server_that_needs_the_client_to_start(folder, monkeypatch):
    monkeypatch.setenv("FAKE_MODES", "needs_roots")
    session = Session(folder)
    session.greet()
    assert tool_names(session) == ["one", "two", "three"]

    call_id = session.request("tools/call", {"name": "echo", "arguments": {"text": "hi"}})
    ping_id = session.request("ping", {})
    answers = {}
    while len(answers) < 2:
        message = json.loads(session.lines.get(timeout=10))
        if message.get("method") == "roots/list":
            session.send({"jsonrpc": "2.0", "id": message["id"], "result": {"roots": ["here"]}})
        else:
            answers[message["id"]] = message["result"]
    assert answers == {call_id: {"echo": {"text": "hi"}}, ping_id: {}}
    log = (folder / "log").read_text(encoding="utf-8")
    assert "the client is not ready" in log
    assert 'roots {"roots": ["here"]}' in log
    session.close()


def test_id_in_another_spelling_is_the_same_id(folder):
    fill_cache(folder)
    session = Session(folder, idle_minutes="0.01")
    session.greet()
    call = {"name": "echo", "arguments": {}}
    request = {"jsonrpc": "2.0", "id": "é", "method": "tools/call", "params": call}
    session.process.stdin.write(json.dumps(request, ensure_ascii=False).encode() + b"\n")
    session.process.stdin.flush()
    answer = session.lines.get(timeout=10)
    assert answer.isascii()
    assert json.loads(answer)["id"] == "é"
    assert_all_gone(starts(folder)[0])
    session.close()


def test_errors_do_not_show_the_arguments(folder):
    session = Session(folder, command=["false", "--token=secret"])
    answer = session.ask("initialize", {"protocolVersion": "2025-06-18"})
    assert "false exited at start" in answer["error"]["message"]
    assert "secret" not in json.dumps(answer)
    session.close()


def test_refusal_does_not_show_the_arguments(folder, monkeypatch):
    monkeypatch.setenv("FAKE_MODES", "refuses")
    server = str(Path(__file__).with_name("fake_server.py"))
    session = Session(folder, command=[sys.executable, server, "--token=secret"])
    answer = session.ask("initialize", {"protocolVersion": "2025-06-18"})
    assert "refused to start, code -32001" in answer["error"]["message"]
    assert "secret" not in json.dumps(answer)
    session.close()


def test_start_gives_up_after_a_minute(folder, monkeypatch):
    started = time.monotonic()
    sessions = []
    # The long name fills the pipe of the server that never reads.
    for mode, name in (("never_reads", "x" * 500_000), ("never_silent", "x")):
        monkeypatch.setenv("FAKE_MODES", mode)
        session = Session(folder)
        session.request("initialize", {"clientInfo": {"name": name}})
        sessions.append(session)
    for session in sessions:
        answer = json.loads(session.lines.get(timeout=70))
        assert "did not answer at start" in answer["error"]["message"]
        assert 55 < time.monotonic() - started < 70
        session.close()
    assert len(starts(folder)) == 2
    for process_ids in starts(folder):
        assert_all_gone(process_ids)
