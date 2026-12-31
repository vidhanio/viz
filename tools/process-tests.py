"""Drive only local build products, with a fresh HOME and a private socket."""

import json
import os
from pathlib import Path
import select
import shutil
import signal
import subprocess as sp
import tempfile
import time


def until(check, description):
    deadline = time.monotonic() + 5
    while not check():
        if time.monotonic() > deadline:
            raise AssertionError(description)
        time.sleep(0.01)


def alive(pid):
    try:
        os.kill(pid, 0)
        return True
    except ProcessLookupError:
        return False


def exercise(root):
    viz = Path("target/bin/viz").resolve(strict=True)
    agent = viz.with_name("scripted-agent").resolve(strict=True)
    state = root / "private"
    config = root / "config.toml"
    sock = state / "viz.sock"
    env = dict(HOME=str(root), PATH=os.environ["PATH"], VIZ_STATE=str(state),
               VIZ_CONFIG=str(config), XDG_STATE_HOME=str(root / "state"),
               XDG_CONFIG_HOME=str(root / "config"))
    harness = root / "agent"
    harness.write_text(f'#!{shutil.which("bash")}\necho $$ >> children\nexec "{agent}"\n')
    harness.chmod(0o700)
    config.write_text("harness = " + json.dumps(str(harness)))
    clients = []

    def children():
        file = root / "children"
        return list(map(int, file.read_text().split())) if file.exists() else []

    def cli(*args, status=0):
        result = sp.run([viz, *args], cwd=root, env=env, capture_output=True, timeout=5, text=True)
        assert result.returncode == status, (args, result)
        return result.stdout

    def follow(thread):
        client = sp.Popen([viz, "send", thread, "hold"], cwd=root, env=env,
                          stdout=sp.PIPE, stderr=sp.PIPE)
        clients.append(client)
        assert select.select([client.stdout], [], [], 5)[0], "no incremental output"
        data = os.read(client.stdout.fileno(), 64)
        assert data == b"started", (data, client.communicate(timeout=1))
        assert client.poll() is None
        return client

    def history(thread, contains):
        until(lambda: contains in cli("history", thread), (thread, contains))

    def start():
        return sp.Popen([viz, "server", "run"], cwd=root, env=env)

    def shutdown(server):
        for client in clients:
            if client.poll() is None:
                client.kill()
                client.wait()
        server.terminate()
        try:
            assert server.wait(timeout=5) == 0
        finally:
            if server.poll() is None:
                server.kill()
                server.wait()
            for pid in children():
                if alive(pid):
                    raise AssertionError(f"child {pid} survived server shutdown")
        assert not sock.exists()

    server = start()
    try:
        until(sock.exists, "server socket")
        assert cli("create", "1") == "1\n"
        cli("create", "1", status=3)
        cli("history", "2", status=3)
        cli("create", "2")
        first = follow("1")
        pid, = children()
        # A has not replied to its prompt. B can still stream and finish.
        assert cli("send", "2", "hello") == "started hello\n"
        assert "[running]" in cli("history", "1")
        cli("stop", "1")
        assert first.wait(timeout=5) == 5
        assert "[cancelled]" in cli("history", "1")
        assert cli("send", "1", "again") == "started again\n"
        assert alive(pid) and len(children()) == 2
        cli("stop", "1", status=3)
        cli("send", "1", "x" * 1025, status=3)
        # A vanished reader cannot cancel the job.
        reader = follow("1")
        reader.kill()
        reader.wait()
        assert "[running]" in cli("history", "1") and alive(pid)
        cli("stop", "1")
        history("1", "started again\n[completed]\n> hold\nstarted\n[cancelled]")
        # Fence delivery behind another turn until the submitter has exited.
        blocker = follow("2")
        cli("send", "2", "detached", "--detach")
        assert "> detached\n\n[accepted]" in cli("history", "2")
        cli("stop", "2")
        assert blocker.wait(timeout=5) == 5
        history("2", "started detached\n[completed]")
        # find-an-old-turn. A detached stream cannot shift an older page.
        page = lambda *args: json.loads(cli("page", "1", *args))
        anchor = page("latest", "3")[0]["entry"]
        older = page("before", str(anchor), "3")
        victim = follow("1")
        assert older == page("before", str(anchor), "3")
        assert [e["entry"] for e in older] == list(range(anchor - 3, anchor))
        hit, = json.loads(cli("search", "again", "thread", "1"))[:1]
        assert page("at", str(hit["entry"]), "1")[0] == hit
        os.kill(pid, signal.SIGKILL)
        _, diagnostic = victim.communicate(timeout=5)
        assert victim.returncode == 6 and b"signal 9" in diagnostic, diagnostic
        assert not alive(pid), "unreaped child"
        transcript = cli("history", "1")
        assert "[interrupted]" in transcript and "scripted agent ready" in transcript, transcript
        assert cli("send", "2", "healthy") == "started healthy\n"
        cli("send", "2", "hold", "--detach")
        history("2", "started\n[running]")
    finally:
        shutdown(server)

    server = start()
    try:
        until(sock.exists, "restart")
        assert cli("history", "1") == transcript
        assert "delivery outcome unknown" in cli("history", "2")
        assert cli("send", "1", "fresh") == "started fresh\n"
        # A child that exits during negotiation still owns a failure record.
        harness.write_text(f'#!{shutil.which("bash")}\necho "token=PRIVATE" >&2\nexit 23\n')
        cli("create", "3")
        cli("send", "3", "fail", status=6)
        failure = cli("history", "3")
        assert "exit 23" in failure and "[redacted]" in failure and "PRIVATE" not in failure, failure
    finally:
        shutdown(server)


with tempfile.TemporaryDirectory(prefix="viz-") as directory:
    exercise(Path(directory))
print("CLI and ACP process checks passed")
