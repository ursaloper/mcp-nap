"""A small MCP server that writes down its starts and every method it gets."""

import json
import os
import signal
import subprocess
import sys
import time
from pathlib import Path


def send(message):
    sys.stdout.write(json.dumps(message) + "\n")
    sys.stdout.flush()


def note(text):
    with open(os.environ["FAKE_LOG"], "a", encoding="utf-8") as file:
        file.write(text + "\n")


def wait_for_roots():
    send({"jsonrpc": "2.0", "id": "roots", "method": "roots/list"})
    for line in sys.stdin:
        message = json.loads(line)
        if message.get("id") == "roots":
            note("roots " + json.dumps(message.get("result", message.get("error"))))
            return


def main():
    modes = os.environ.get("FAKE_MODES", "").split()
    command = ["sleep", "300"]
    if "stubborn" in modes:
        command = ["sh", "-c", "trap '' TERM INT; exec sleep 300"]
    helper = subprocess.Popen(command)
    note(f"start {os.getpid()} {helper.pid}")
    if "waits_for_sigterm" in modes:
        inherited = signal.pthread_sigmask(signal.SIG_BLOCK, {signal.SIGTERM})
        note(f"born with {len(inherited)} blocked signals")
    print("a log line that is not JSON", flush=True)
    if "slow_start" in modes:
        time.sleep(20)
    if "never_reads" in modes:
        time.sleep(300)
    while "never_silent" in modes:
        send({"jsonrpc": "2.0", "method": "notifications/message"})
    for line in sys.stdin:
        message = json.loads(line)
        method = message.get("method")
        note(str(method))
        if "id" not in message or method is None:
            continue
        answer = {"jsonrpc": "2.0", "id": message["id"]}
        cursor = message.get("params", {}).get("cursor")
        if method == "initialize" and "refuses" in modes:
            answer["error"] = {"code": -32001, "message": " ".join(sys.argv), "data": sys.argv}
        elif method == "initialize":
            answer["result"] = {
                "protocolVersion": message["params"]["protocolVersion"],
                "capabilities": {"tools": {}, "prompts": {}, "resources": {}},
                "serverInfo": {"name": "fake", "version": "1"},
                "instructions": "Be nice.",
            }
        elif method == "tools/list":
            if "needs_roots" in modes:
                wait_for_roots()
            tools = json.loads(Path(os.environ["FAKE_TOOLS"]).read_text(encoding="utf-8"))
            position = int(cursor or 0)
            answer["result"] = {"tools": tools[position : position + 1]}
            if position + 1 < len(tools):
                answer["result"]["nextCursor"] = str(position + 1)
            if "cursor_loop" in modes:
                answer["result"]["nextCursor"] = "2" if cursor == "1" else "1"
        elif method == "prompts/list" and cursor is None:
            answer["result"] = {"prompts": [{"name": "hello"}]}
            if "broken_page" in modes:
                answer["result"]["nextCursor"] = "next"
        elif method == "resources/list":
            answer["result"] = {"resources": []}
        elif method == "tools/call":
            name = message["params"]["name"]
            if name == "crash":
                sys.exit(3)
            if name == "slow":
                time.sleep(message["params"]["arguments"]["seconds"])
            answer["result"] = {"echo": message["params"]["arguments"]}
        else:
            answer["error"] = {"code": -32601, "message": "Method not found"}
        send(answer)
    if "waits_for_sigterm" in modes:
        signal.sigwait({signal.SIGTERM})
        note("SIGTERM")


if __name__ == "__main__":
    main()
