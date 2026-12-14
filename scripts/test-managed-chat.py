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
            assert Path(msg["params"]["cwd"]) == Path.cwd()
            result = {"sessionId": "demo"}
        elif method == "session/load":
            assert Path(msg["params"]["cwd"]) == Path.cwd()
            assert msg["params"]["sessionId"] == "demo"
        elif method == "session/prompt":
            delegated = msg["params"]["prompt"][0]["text"] == "isolated delegation"
            if delegated:
                assert Path.cwd() != Path(os.environ["HOME"])
                assert (Path.cwd() / ".git").is_file()
                assert Path("fixture").read_text() == "committed"
            else:
                assert Path.cwd() == Path(os.environ["HOME"])
            print(json.dumps({"jsonrpc": "2.0", "method": "session/update", "params": {
                "sessionId": "demo", "update": {"sessionUpdate": "agent_message_chunk",
                "content": {"type": "text", "text": "hello"}}}}), flush=True)
            result = {"stopReason": "end_turn"}
        else:
            raise ValueError(method)
        print(json.dumps({"jsonrpc": "2.0", "id": msg["id"], "result": result}), flush=True)


def test(root):
    bins = Path(os.environ.get("CARGO_TARGET_DIR", "target")).resolve() / "debug"
    subprocess.run(["cargo", "build", "--locked", "-p", "thurm-cli",
                    "--example", "managed_chat_pane"], check=True)
    # Keep the disposable daemon state and sibling worktrees outside Git.
    project = root / "project"
    project.mkdir()
    (root / "config").mkdir()
    (root / "config/config.toml").write_text(f'[agents]\nmanaged_roots = [{json.dumps(str(root))}]\n')
    socket = str(root / "sock")
    env = dict(PATH=os.environ["PATH"], HOME=str(project), SHELL="/bin/sh", THURM_SOCKET=socket,
               THURM_CONFIG_DIR=str(root / "config"), THURM_STATE_DIR=str(root / "state"),
               THURM_MANAGED_ACP_EPHEMERAL="1", THURM_ACP_COMMAND=json.dumps([sys.executable, str(Path(__file__).resolve()), "agent"]))

    def cli(*args):
        return json.loads(subprocess.check_output([bins / "thurm", "--json", *args],
                                                  env=env, cwd=project, timeout=10))

    def git(*args):
        subprocess.run(["git", "-c", "core.hooksPath=/dev/null", "-c", "core.fsmonitor=false",
                        "-c", "user.name=Demo", "-c", "user.email=demo@example.org", *args],
                       cwd=project, env=env, timeout=10, check=True)

    git("init", "-q")
    (project / "fixture").write_text("committed")
    git("add", "--", "fixture")
    git("commit", "-qm", "base")
    (project / "fixture").write_text("parent only")
    daemon = subprocess.Popen([bins / "thurmd", "--foreground", "--socket", socket], env=env, cwd=project)
    try:
        for _ in range(100):
            if Path(socket).is_socket():
                break
            assert daemon.poll() is None
            time.sleep(0.05)
        assert Path(socket).is_socket()
        pane = subprocess.check_output([bins / "examples/managed_chat_pane", root],
                                       env=env, cwd=project, timeout=10, text=True).strip()
        assert cli("chat", "list")["threads"] == []
        thread = cli("chat", "start", "--pane", pane, "--provider", "acp", "first")["thread"]["id"]

        def completed(key):
            for _ in range(100):
                page = cli("chat", "page", key)
                if page["thread"]["status"] == "completed":
                    assert any(event["text"] == "hello" for event in page["events"])
                    return page["thread"]["seq"]
                time.sleep(0.05)
            raise AssertionError(page)

        first = completed(thread)
        # Join an existing conversation from another view, without starting
        # another provider or feeding commands to the project's shell.
        view = str(cli("chat", "terminal", thread)["pane"])
        assert view != pane
        def control(*args):
            subprocess.run([bins / "thurm", *args], env=env, cwd=project, timeout=10, check=True)

        control("close", "--pane", view, "--undoable=60")
        assert cli("chat", "list")["terminal_panes"] == {}
        replacement = str(cli("chat", "terminal", thread)["pane"])
        assert replacement != view
        control("undo-close")
        assert cli("chat", "list")["terminal_panes"] == {view: thread, replacement: thread}
        control("close", "--pane", replacement)
        assert Path(next(p for p in cli("list") if str(p["id"]) == view)["cwd"]) == project
        assert str(cli("chat", "terminal", thread)["pane"]) == view
        catalog = cli("chat", "list")
        assert "terminal" in catalog["features"]
        assert catalog["terminal_panes"] == {view: thread}
        assert len(catalog["threads"]) == 1

        def terminal(*args):
            return subprocess.check_output([bins / "thurm", args[0], "--pane", view, *args[1:]],
                                           env=env, cwd=project, timeout=10, text=True)

        def displayed(text):
            for _ in range(100):
                screen = terminal("capture")
                if text in screen:
                    return
                time.sleep(0.05)
            raise AssertionError(screen)

        displayed("hello")
        assert completed(thread) == first
        cli("chat", "submit", thread, "second")
        assert completed(thread) > first
        displayed("second")
        terminal("send", "from-terminal")
        for _ in range(100):
            events = cli("chat", "page", thread)["events"]
            if any(event["text"] == "from-terminal" for event in events):
                break
            time.sleep(0.05)
        assert sum(event["text"] == "from-terminal" for event in events) == 1
        completed(thread)
        terminal("send", "/quit")
        for _ in range(100):
            if view not in cli("chat", "list")["terminal_panes"]:
                break
            time.sleep(0.05)
        assert cli("chat", "list")["terminal_panes"] == {}
        assert len(cli("chat", "list")["threads"]) == 1
        for mode in ("fork", "review", "delegate", "continue"):
            isolated = mode == "delegate"
            instruction = "isolated delegation" if isolated else "test instruction"
            preview = cli("chat", "preview", thread, instruction, "--mode", mode,
                          "--provider", "acp", "--seq", str(completed(thread)), "--isolation",
                          "worktree" if isolated else "shared")
            assert ("first" in preview["content"]) == (mode != "delegate")
            child = cli("chat", "commit", preview["preview_id"])["thread"]
            assert (child["id"] == thread) == (mode == "continue")
            completed(child["id"])
            if isolated:
                assert preview["content"] == instruction
                assert Path(child["cwd"]) != project
                assert (project / "fixture").read_text() == "parent only"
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
