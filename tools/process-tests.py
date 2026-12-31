"""Drive only local build products, with a fresh HOME and a private socket."""

import json
import os
from pathlib import Path
import select
import shutil
import signal
import sqlite3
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


def exercise(root, version):
    viz = Path("target/bin/viz").resolve(strict=True)
    agent = viz.with_name("scripted-agent").resolve(strict=True)
    state = root / "private"
    config = root / "config.toml"
    sock = state / "viz.sock"
    env = dict(HOME=str(root), PATH=os.environ["PATH"], VIZ_STATE=str(state),
               VIZ_CONFIG=str(config), XDG_STATE_HOME=str(root / "state"),
               XDG_CONFIG_HOME=str(root / "config"))
    harness = root / "agent"
    harness.write_text(f'#!{shutil.which("bash")}\necho $$ >> "$HOME/children"\npwd >> "$HOME/directories"\nexec "{agent}"\n')
    harness.chmod(0o700)
    config.write_text("harness = " + json.dumps(str(harness)) + f"\nacp_version = {version}\n")
    clients = []

    def children():
        file = root / "children"
        return list(map(int, file.read_text().split())) if file.exists() else []

    def cli(*args, status=0, stdin=None):
        result = sp.run([viz, *args], cwd=root, env=env, capture_output=True, input=stdin, timeout=5, text=True)
        assert result.returncode == status, (args, result)
        if status:
            assert not result.stdout and result.stderr, (args, result)
        else:
            assert not result.stderr, (args, result)
        return result.stdout

    def data(*args):
        return json.loads(cli(*args))

    def confirm(kind, key, status=0):
        preview = data(kind, "delete", key)
        cli(kind, "delete", key, "--confirm", preview["confirm"], status=status)

    def last_directory():
        return Path((root / "directories").read_text().splitlines()[-1])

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
        # discover-available-agents. The child reports its actual handshake.
        assert cli("send", "1", "protocol") == f"started v{version} new\n"
        first = follow("1")
        pid, = children()
        # A has not replied to its prompt. B can still stream and finish.
        assert cli("send", "2", "hello") == "started hello\n"
        for prompt, expected in (("events", "events"), ("permission", "cancelled"),
                                 ("form", "decline"), ("url", "decline")):
            assert cli("send", "2", prompt) == f"started {expected}\n"
        assert "private" not in cli("history", "2")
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
        # move-a-project. Record actual child launch directories, including the
        # replacement of a warm worker, and retain both sides of a hierarchy.
        old, new = root / "old", root / "new folder"
        old.mkdir()
        new.mkdir()
        source = old / "keep.txt"
        source.write_text("external")
        cli("project", "create", "2", "draft", str(old))
        cli("project", "rename", "draft", "Atlas")
        project, = data("project", "show", "Atlas")
        assert project["lead"] == 2 and project["cwd"] == str(old)
        cli("thread", "start", "4", "Atlas", "draft")
        cli("thread", "rename", "4", "Parent")
        cli("thread", "start", "5", "Atlas", "Child", "Parent")
        cli("thread", "start", "6", "local", "wrong", "Parent", status=3)
        cli("thread", "start", "6", "local", "Child")
        cli("send", "Child", "ambiguous", status=3)
        assert data("search", "ambiguous") == []
        cli("thread", "rename", "6", "Other")
        assert cli("send", "Parent", "Atlas parent") == "started Atlas parent\n"
        assert last_directory() == old
        warm = children()[-1]
        cli("send", "Child", "--stdin", stdin="Atlas child %_")
        assert last_directory() == old
        before = cli("history", "Child")
        for invalid in ("relative", str(source), str(root / "missing")):
            cli("project", "move", "Atlas", invalid, status=3)
            assert data("project", "show", "2") == [project]
        cli("project", "move", "Atlas", str(new))
        until(lambda: not alive(warm), "worker survived move")
        cli("send", "Parent", "after move")
        assert last_directory() == new
        assert cli("history", "Child") == before
        cli("thread", "move", "Parent", str(old))
        cli("send", "Parent", "override")
        assert last_directory() == old
        cli("thread", "move", "Parent", "inherit")
        cli("send", "Parent", "inherited")
        assert last_directory() == new
        # restore-a-conversation. Refuse sends while closed, even after restart.
        cli("thread", "archive", "Child")
        cli("send", "Child", "ignored", status=3)
        assert cli("history", "5") == before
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
        # resume-or-rebuild-context. A v1 load replays a synthetic history chunk.
        method = "load" if version == 1 else "resume"
        assert cli("send", "1", "protocol") == f"started v{version} {method}\n"
        assert "history" not in cli("history", "1")
        assert "sessionId" not in cli("page", "1", "latest", "48")
        cli("send", "2", "refuse", status=6)
        failure = cli("history", "2")
        assert "Refused" in failure and "secret" not in failure
        current, = data("project", "show", "2")
        assert current == dict(project, cwd=str(new))
        parent, child = data("thread", "tree", "Atlas")
        assert parent["thread"] == child["parent"] == 4
        assert parent["cwd"] == child["cwd"] == str(new) and child["archived"]
        assert "Atlas parent" in cli("history", "4")
        assert cli("history", "5") == before
        cli("thread", "restore", "5")
        cli("send", "Child", "continue")
        assert last_directory() == new
        assert cli("history", "Child") == before + "> continue\nstarted continue\n[completed]\n"
        cli("page", "Child", "latest", "49", status=3)
        hits = data("search", "%_", "project", "Atlas")
        assert [h["kind"] for h in hits] == ["assistant", "prompt"]
        assert data("search", "%_", "before", "0", "1") == hits[:1]
        assert all(h["title"] == "Child" and h["name"] == "Atlas" for h in hits)
        assert data("search", "%_", "before", str(hits[0]["cursor"]), "1") == hits[1:]
        assert not data("search", "%_", "thread", "Parent")
        assert not data("search", "' OR 1=1 --")
        # delete-with-clear-consequences. Reject a changed scope, a non-leaf
        # and any target with pending work. Never remove external files.
        preview = data("project", "delete", "2")
        assert [t["thread"] for t in preview["conversations"]] == [4, 5]
        assert preview["projects"] == [current] and "all files" in preview["effect"]
        confirm("thread", "Parent", status=3)
        cli("send", "5", "hold", "--detach")
        history("5", "started\n[running]")
        confirm("project", "Atlas", status=3)
        confirm("thread", "5", status=3)
        cli("thread", "archive", "5", status=3)
        cli("project", "move", "2", str(old), status=3)
        cli("stop", "5")
        history("5", "[cancelled]")
        cli("project", "delete", "2", "--confirm", preview["confirm"], status=3)
        confirm("thread", "5")
        assert not data("search", "Atlas child")
        assert data("thread", "tree", "Atlas") == [parent]
        cli("thread", "start", "5", "Atlas", "reused", status=3)
        cli("thread", "start", "7", "Atlas", "new child", "Parent")
        cli("send", "7", "Atlas gone")
        worker = children()[-1]
        surviving = cli("history", "1")
        confirm("project", "Atlas")
        until(lambda: not alive(worker), "worker survived deletion")
        cli("history", "4", status=3)
        cli("thread", "show", "7", status=3)
        assert not data("search", "Atlas")
        assert source.read_text() == "external" and new.is_dir()
        assert cli("history", "1") == surviving
        # A child that exits during negotiation still owns a failure record.
        harness.write_text(f'#!{shutil.which("bash")}\necho "token=PRIVATE" >&2\nexit 23\n')
        cli("create", "3")
        cli("send", "3", "fail", status=6)
        failure = cli("history", "3")
        assert "exit 23" in failure and "[redacted]" in failure and "PRIVATE" not in failure, failure
    finally:
        shutdown(server)

    server = start()
    try:
        until(sock.exists, "reopen after deletion")
        assert cli("history", "1") == surviving
        assert not data("search", "Atlas")
        assert [p["project"] for p in data("project", "list")] == [1]
        assert [t["thread"] for t in data("thread", "list")] == [1, 2, 6, 3]
        cli("project", "create", "2", "reused", str(old), status=3)
    finally:
        shutdown(server)

    # A future store must be left alone, including its format and contents.
    db = state / "viz.db"
    with sqlite3.connect(db) as con:
        con.execute("UPDATE head SET format=999")
    con.close()
    original = db.read_bytes()
    refused = sp.run([viz, "server", "run"], cwd=root, env=env, timeout=5, capture_output=True)
    assert refused.returncode == 1 and b"fresh VIZ_STATE" in refused.stderr
    assert not sock.exists() and db.read_bytes() == original


for version in (1, 2):
    with tempfile.TemporaryDirectory(prefix="viz-") as directory:
        exercise(Path(directory), version)
    print(f"CLI and ACP v{version} process checks passed")
