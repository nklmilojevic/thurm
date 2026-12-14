"""Exercise the built CLI and daemon with an offline ACP peer, in a private workspace."""
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time


def agent():
    for line in sys.stdin:
        msg = json.loads(line)
        method = msg["method"]
        result = {}
        if method == "initialize":
            result = {"protocolVersion": 1, "agentCapabilities": {"loadSession": True}}
        elif method == "session/new":
            assert msg["params"]["cwd"] == os.environ["HOME"]
            result = {"sessionId": "demo"}
        elif method == "session/load":
            assert msg["params"]["cwd"] == os.environ["HOME"]
            assert msg["params"]["sessionId"] == "demo"
        elif method == "session/prompt":
            print(json.dumps({"jsonrpc": "2.0", "method": "session/update", "params": {
                "sessionId": "demo", "update": {"sessionUpdate": "agent_message_chunk",
                "content": {"type": "text", "text": "hello"}}}}), flush=True)
            result = {"stopReason": "end_turn"}
        else:
            raise ValueError(method)
        print(json.dumps({"jsonrpc": "2.0", "id": msg["id"], "result": result}), flush=True)


def test(root):
    bins = Path(os.environ.get("CARGO_TARGET_DIR", "target")).resolve() / "debug"
    (root / "config").mkdir()
    (root / "config/config.toml").write_text(f'[agents]\nmanaged_roots = [{json.dumps(str(root))}]\n')
    socket = str(root / "sock")
    env = dict(PATH=os.environ["PATH"], HOME=str(root), SHELL="/bin/sh", THURM_SOCKET=socket,
               THURM_CONFIG_DIR=str(root / "config"), THURM_STATE_DIR=str(root / "state"),
               THURM_ACP_COMMAND=json.dumps([sys.executable, str(Path(__file__).resolve()), "agent"]))

    def cli(*args):
        return json.loads(subprocess.check_output([bins / "thurm", "--json", *args],
                                                  env=env, cwd=root, timeout=10))

    daemon = subprocess.Popen([bins / "thurmd", "--foreground", "--socket", socket], env=env, cwd=root)
    try:
        for _ in range(100):
            if Path(socket).is_socket():
                break
            assert daemon.poll() is None
            time.sleep(0.05)
        assert Path(socket).is_socket()
        opener = subprocess.Popen([bins / "thurm", "new-tab", "--window", "--cwd", str(root), "/bin/sh"], env=env, cwd=root)
        for _ in range(100):
            if cli("list"):
                break
            time.sleep(0.05)
        opener.terminate()
        opener.wait(timeout=5)
        assert cli("chat", "list")["threads"] == []
        thread = cli("chat", "start", "--pane", "1", "--provider", "acp", "first")["thread"]["id"]

        def completed(key):
            for _ in range(100):
                page = cli("chat", "page", key)
                if page["thread"]["status"] == "completed":
                    assert any(event["text"] == "hello" for event in page["events"])
                    return page["thread"]["seq"]
                time.sleep(0.05)
            raise AssertionError(page)

        first = completed(thread)
        cli("chat", "submit", thread, "second")
        assert completed(thread) > first
        for mode in ("fork", "review", "delegate", "continue"):
            preview = cli("chat", "preview", thread, "test instruction", "--mode", mode,
                          "--provider", "acp", "--seq", str(completed(thread)), "--isolation", "shared")
            assert ("first" in preview["content"]) == (mode != "delegate")
            child = cli("chat", "commit", preview["preview_id"])["thread"]
            assert (child["id"] == thread) == (mode == "continue")
            completed(child["id"])
            if mode == "delegate":
                assert cli("chat", "result", child["task_id"])["text"] == "hello"
        print("Managed chat smoke passed")
    finally:
        daemon.terminate()
        daemon.wait(timeout=10)


if __name__ == "__main__":
    if sys.argv[1:] == ["agent"]:
        agent()
    else:
        with tempfile.TemporaryDirectory() as tmp:
            test(Path(tmp).resolve())
