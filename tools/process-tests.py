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
    harness.write_text(f'#!{shutil.which("bash")}\necho $$ >> "$HOME/children"\npwd >> "$HOME/directories"\necho "$VIZ_THREAD" >> "$HOME/viz_threads"\nexec "{agent}"\n')
    harness.chmod(0o700)
    config.write_text("harness = " + json.dumps(str(harness)) + f"\nacp_version = {version}\n")
    clients = []

    def children():
        file = root / "children"
        return list(map(int, file.read_text().split())) if file.exists() else []

    def viz_threads():
        file = root / "viz_threads"
        return file.read_text().splitlines() if file.exists() else []

    def cli(*args, status=0, stdin=None, extra_env=None):
        run_env = env if extra_env is None else dict(env, **extra_env)
        result = sp.run([viz, *args], cwd=root, env=run_env, capture_output=True, input=stdin, timeout=5, text=True)
        assert result.returncode == status, (args, result)
        if status:
            assert not result.stdout and result.stderr, (args, result)
        else:
            assert not result.stderr, (args, result)
        return result.stdout

    def data(*args, stdin=None, extra_env=None):
        return json.loads(cli(*args, stdin=stdin, extra_env=extra_env))

    def confirm(kind, key, status=0):
        preview = data(kind, "delete", key, "--json")
        cli(kind, "delete", key, "--confirm", preview["confirm"], status=status)

    def last_directory():
        return Path((root / "directories").read_text().splitlines()[-1])

    def follow(thread):
        client = sp.Popen([viz, "send", thread, "hold"], cwd=root, env=env,
                          stdout=sp.PIPE, stderr=sp.PIPE)
        clients.append(client)
        assert select.select([client.stdout], [], [], 5)[0], "no incremental output"
        chunk = os.read(client.stdout.fileno(), 64)
        assert chunk == b"started", (chunk, client.communicate(timeout=1))
        assert client.poll() is None
        return client

    def show_contains(thread, contains):
        until(lambda: contains in cli("show", thread), (thread, contains))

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
        # Server-assigned IDs with optional explicit --id.
        assert cli("thread", "create") == "1\n"
        t1, = data("thread", "show", "1", "--json")
        assert t1["title"] == "Thread 1"
        cli("thread", "create", "--id", "1", status=3)
        cli("show", "2", status=3)
        # Explicit --id advances server counter; next auto ID skips it.
        assert cli("thread", "create", "--id", "2") == "2\n"
        # discover-available-agents. The child reports its actual handshake.
        assert cli("send", "1", "protocol") == f"started v{version} new\n"
        first = follow("1")
        pid, = children()
        # A has not replied to its prompt. B can still stream and finish.
        assert cli("send", "2", "hello") == "started hello\n"
        assert viz_threads()[:2] == ["1", "2"], viz_threads()
        for prompt, expected in (("events", "events"), ("permission", "cancelled"),
                                 ("form", "decline"), ("url", "decline")):
            assert cli("send", "2", prompt) == f"started {expected}\n"
        usage = data("usage", "--thread", "2", "--json")
        assert usage["currencies"] == [{"currency": "USD", "total": "0.2", "counted_threads": 1}], usage
        assert "private" not in cli("show", "2")
        assert "[running]" in cli("show", "1")
        cli("stop", "1")
        assert first.wait(timeout=5) == 5
        assert "[cancelled]" in cli("show", "1")
        assert cli("send", "1", "again") == "started again\n"
        assert alive(pid) and len(children()) == 2
        cli("stop", "1", status=3)
        cli("send", "1", "x" * 1025, status=3)
        # A vanished reader cannot cancel the job.
        reader = follow("1")
        reader.kill()
        reader.wait()
        assert "[running]" in cli("show", "1") and alive(pid)
        cli("stop", "1")
        show_contains("1", "started again\n[completed]\n> hold\nstarted\n[cancelled]")
        # Fence delivery behind another turn until the submitter has exited.
        blocker = follow("2")
        cli("send", "2", "detached", "--detach")
        assert "> detached\n\n[accepted]" in cli("show", "2")
        cli("stop", "2")
        assert blocker.wait(timeout=5) == 5
        show_contains("2", "started detached\n[completed]")
        # find-an-old-turn. A detached stream cannot shift an older page.
        anchor = data("show", "1", "--limit", "3", "--json")[0]["entry"]
        older = data("show", "1", "--before", str(anchor), "--limit", "3", "--json")
        # Human-readable bounded page output contains the entries without JSON syntax.
        older_text = cli("show", "1", "--before", str(anchor), "--limit", "3")
        assert older_text and not older_text.lstrip().startswith("[{")
        victim = follow("1")
        assert older == data("show", "1", "--before", str(anchor), "--limit", "3", "--json")
        assert [e["entry"] for e in older] == list(range(anchor - 3, anchor))
        # Human-readable search and JSON search agree.
        search_human = cli("search", "again", "--thread", "1")
        assert "#1 " in search_human and "again" in search_human
        hit, = data("search", "again", "--thread", "1", "--json")[:1]
        assert data("show", "1", "--at", str(hit["entry"]), "--limit", "1", "--json")[0] == hit
        turn_entries = data("show", "1", "--turn", str(hit["turn"]), "--json")
        assert len(turn_entries) == 3 and turn_entries[0]["kind"] == "prompt"
        os.kill(pid, signal.SIGKILL)
        _, diagnostic = victim.communicate(timeout=5)
        assert victim.returncode == 6 and b"signal 9" in diagnostic, diagnostic
        assert not alive(pid), "unreaped child"
        transcript = cli("show", "1")
        assert "[interrupted]" in transcript and "scripted agent ready" in transcript, transcript
        assert cli("send", "2", "healthy") == "started healthy\n"
        # move-a-project. Record actual child launch directories, including the
        # replacement of a warm worker, and retain both sides of a hierarchy.
        old, new = root / "old", root / "new folder"
        old.mkdir()
        new.mkdir()
        source = old / "keep.txt"
        source.write_text("external")
        # Auto-assigned project ID (gets 2 since local is 1).
        created_proj = data("project", "create", "draft", "--dir", str(old), "--json")
        assert created_proj == {"project": 2, "lead": 2, "name": "draft", "cwd": str(old)}
        cli("project", "rename", "draft", "Atlas")
        project, = data("project", "show", "Atlas", "--json")
        assert project["lead"] == 2 and project["cwd"] == str(old)
        assert "Atlas" in cli("project", "list") and str(old) in cli("project", "show", "Atlas")
        # Create threads with explicit --id and auto-assigned IDs.
        assert cli("thread", "create", "draft", "--project", "Atlas", "--id", "4") == "4\n"
        cli("thread", "rename", "4", "Parent")
        created_child = data("thread", "create", "Child", "--project", "Atlas", "--parent", "Parent", "--id", "5", "--json")
        assert created_child["thread"] == 5 and created_child["parent"] == 4
        cli("thread", "create", "wrong", "--project", "local", "--parent", "Parent", "--id", "6", status=3)
        assert cli("thread", "create", "Child", "--project", "local", "--id", "6") == "6\n"
        cli("send", "Child", "ambiguous", status=3)
        assert data("search", "ambiguous", "--json") == []
        cli("thread", "rename", "6", "Other")
        assert cli("send", "Parent", "Atlas parent") == "started Atlas parent\n"
        assert last_directory() == old
        warm = children()[-1]
        # Test '-' stdin alias on send.
        cli("send", "Child", "-", stdin="Atlas child %_")
        assert last_directory() == old
        before = cli("show", "Child")
        for invalid in ("relative", str(source), str(root / "missing")):
            cli("project", "move", "Atlas", "--dir", invalid, status=3)
            assert data("project", "show", "2", "--json") == [project]
        cli("project", "move", "Atlas", "--dir", str(new))
        until(lambda: not alive(warm), "worker survived move")
        cli("send", "Parent", "after move")
        assert last_directory() == new
        assert cli("show", "Child") == before
        cli("thread", "move", "Parent", "--dir", str(old))
        cli("send", "Parent", "override")
        assert last_directory() == old
        cli("thread", "move", "Parent", "--inherit")
        cli("send", "Parent", "inherited")
        assert last_directory() == new
        # Tree indentation and --archived filtering on top-level list.
        tree_text = cli("list", "--project", "Atlas", "--tree")
        assert "4  Parent" in tree_text and "\n  5  Child" in tree_text
        # restore-a-conversation. Refuse sends while closed, even after restart.
        cli("thread", "archive", "Child")
        assert "Child" not in cli("list", "--project", "Atlas")
        assert "Child" in cli("list", "--project", "Atlas", "--archived")
        assert "[archived]" in cli("list", "--project", "Atlas", "--archived")
        cli("send", "Child", "ignored", status=3)
        assert cli("show", "5") == before
        cli("send", "2", "hold", "--detach")
        show_contains("2", "started\n[running]")
    finally:
        shutdown(server)

    server = start()
    try:
        until(sock.exists, "restart")
        assert cli("show", "1") == transcript
        assert "delivery outcome unknown" in cli("show", "2")
        assert cli("send", "1", "fresh") == "started fresh\n"
        # resume-or-rebuild-context. A v1 load replays a synthetic history chunk.
        method = "load" if version == 1 else "resume"
        assert cli("send", "1", "protocol") == f"started v{version} {method}\n"
        assert "history" not in cli("show", "1")
        assert "sessionId" not in cli("show", "1", "--limit", "48", "--json")
        cli("send", "2", "refuse", status=6)
        failure = cli("show", "2")
        assert "Refused" in failure and "secret" not in failure
        current, = data("project", "show", "2", "--json")
        assert current == dict(project, cwd=str(new))
        parent, child = data("list", "--project", "Atlas", "--tree", "--json")
        assert parent["thread"] == child["parent"] == 4
        assert parent["cwd"] == child["cwd"] == str(new) and child["archived"]
        assert "Atlas parent" in cli("show", "4")
        assert cli("show", "5") == before
        cli("thread", "restore", "5")
        cli("send", "Child", "continue")
        assert last_directory() == new
        child_after = cli("show", "Child")
        assert child_after.startswith(before + "> continue\nstarted ")
        assert "Atlas child %_" in child_after[len(before):]
        assert "## Original Goal" in child_after[len(before):]
        assert "## Next Request\ncontinue\n[completed]\n" in child_after[len(before):]
        # CLI rejects --limit 49 at parse time via PageLimit (exit 2).
        cli("show", "Child", "--limit", "49", status=2)
        # VIZ_THREAD defaults for read-only show/thread show and auto-parent on run.
        assert cli("show", extra_env={"VIZ_THREAD": "5"}) == cli("show", "5")
        assert data("thread", "show", "--json", extra_env={"VIZ_THREAD": "5"}) == data("thread", "show", "5", "--json")
        cli("show", status=2, extra_env={"VIZ_THREAD": "invalid"})
        env_child = data("run", "child from env", "--detach", "--json", extra_env={"VIZ_THREAD": "5"})
        assert env_child["project"] == 2
        env_child_row, = data("thread", "show", str(env_child["thread"]), "--json")
        assert env_child_row["parent"] == 5 and env_child_row["project"] == 2
        show_contains(str(env_child["thread"]), "started child from env\n[completed]")
        assert viz_threads()[-1] == str(env_child["thread"])
        env_root = data("run", "root from env", "--root", "--detach", "--json", extra_env={"VIZ_THREAD": "5"})
        assert env_root["project"] == 1
        env_root_row, = data("thread", "show", str(env_root["thread"]), "--json")
        assert env_root_row["parent"] == 0 and env_root_row["project"] == 1
        show_contains(str(env_root["thread"]), "started root from env\n[completed]")
        assert viz_threads()[-1] == str(env_root["thread"])
        confirm("thread", str(env_child["thread"]))
        confirm("thread", str(env_root["thread"]))
        # Check auto-assigned IDs continue cleanly after deleting temp VIZ_THREAD children.
        next_auto_after_env = env_root["thread"] + 1
        hits = data("search", "%_", "--project", "Atlas", "--json")
        # Turn 2 after project move also echoed the handoff containing "Atlas child %_".
        assert [h["kind"] for h in hits] == ["assistant", "assistant", "prompt"]
        assert data("search", "%_", "--before", "0", "--limit", "1", "--json") == hits[:1]
        assert all(h["title"] == "Child" and h["name"] == "Atlas" for h in hits)
        assert data("search", "%_", "--before", str(hits[0]["cursor"]), "--limit", "1", "--json") == hits[1:2]
        assert not data("search", "%_", "--thread", "Parent", "--json")
        assert not data("search", "' OR 1=1 --", "--json")
        # delete-with-clear-consequences. Human preview includes confirm command.
        human_preview = cli("project", "delete", "2")
        assert "project 2 (Atlas)" in human_preview and "viz project delete 2 --confirm " in human_preview
        preview = data("project", "delete", "2", "--json")
        assert [t["thread"] for t in preview["conversations"]] == [4, 5]
        assert preview["projects"] == [current] and "all files" in preview["effect"]
        confirm("thread", "Parent", status=3)
        cli("send", "5", "hold", "--detach")
        show_contains("5", "started\n[running]")
        confirm("project", "Atlas", status=3)
        confirm("thread", "5", status=3)
        cli("thread", "archive", "5", status=3)
        cli("project", "move", "2", "--dir", str(old), status=3)
        cli("stop", "5")
        show_contains("5", "[cancelled]")
        cli("project", "delete", "2", "--confirm", preview["confirm"], status=3)
        confirm("thread", "5")
        assert not data("search", "Atlas child", "--json")
        assert data("thread", "list", "--project", "Atlas", "--tree", "--json") == [parent]
        cli("thread", "create", "reused", "--project", "Atlas", "--id", "5", status=3)
        # Auto-assigned thread skips deleted 5 and the VIZ_THREAD children.
        assert cli("thread", "create", "new child", "--project", "Atlas", "--parent", "Parent") == f"{next_auto_after_env}\n"
        cli("send", str(next_auto_after_env), "Atlas gone")
        worker = children()[-1]
        surviving = cli("show", "1")
        confirm("project", "Atlas")
        until(lambda: not alive(worker), "worker survived deletion")
        cli("show", "4", status=3)
        cli("thread", "show", str(next_auto_after_env), "--json", status=3)
        assert not data("search", "Atlas", "--json")
        assert source.read_text() == "external" and new.is_dir()
        assert cli("show", "1") == surviving
        run_id = next_auto_after_env + 1
        # viz run creates an auto-assigned thread and sends in one step.
        run_json = data("run", "one shot", "--json")
        assert run_json["project"] == 1 and run_json["thread"] == run_id
        assert run_json["status"] == "completed" and run_json["output"] == "started one shot"
        # viz run - --detach reads prompt from stdin and prints the new thread ID.
        run_detach = data("run", "-", "--detach", "--json", stdin="from stdin")
        assert run_detach == {"project": 1, "thread": run_id + 1}
        show_contains(str(run_id + 1), "started from stdin\n[completed]")
        # A child that exits during negotiation still owns a failure record.
        harness.write_text(f'#!{shutil.which("bash")}\necho "token=PRIVATE" >&2\nexit 23\n')
        assert cli("run", "fail", "--detach") == f"{run_id + 2}\n"
        show_contains(str(run_id + 2), "[interrupted]")
        failure = cli("show", str(run_id + 2))
        assert "exit 23" in failure and "[redacted]" in failure and "PRIVATE" not in failure, failure
    finally:
        shutdown(server)

    server = start()
    try:
        until(sock.exists, "reopen after deletion")
        assert cli("show", "1") == surviving
        assert not data("search", "Atlas", "--json")
        assert [p["project"] for p in data("project", "list", "--json")] == [1]
        assert [t["thread"] for t in data("list", "--json")] == [1, 2, 6, run_id, run_id + 1, run_id + 2]
        # Deleted project 2 is never reused (explicit or auto).
        cli("project", "create", "reused", "--dir", str(old), "--id", "2", status=3)
        assert cli("project", "create", "fresh", "--dir", str(old)) == "3\n"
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


def exercise_multi_harness(root):
    viz = Path("target/bin/viz").resolve(strict=True)
    agent = viz.with_name("scripted-agent").resolve(strict=True)
    state = root / "private"
    config = root / "config.toml"
    sock = state / "viz.sock"
    env = dict(HOME=str(root), PATH=os.environ["PATH"], VIZ_STATE=str(state),
               VIZ_CONFIG=str(config), XDG_STATE_HOME=str(root / "state"),
               XDG_CONFIG_HOME=str(root / "config"))
    alpha = root / "alpha"
    beta = root / "beta"
    for h, label in ((alpha, "alpha"), (beta, "beta")):
        h.write_text(f'#!{shutil.which("bash")}\necho "{label} $$" >> "$HOME/launches"\nexec "{agent}"\n')
        h.chmod(0o700)
    config.write_text(
        'default_harness = "alpha"\n\n'
        f'[harnesses.alpha]\nprogram = {json.dumps(str(alpha))}\n'
        'models = ["m1", "m2"]\nefforts = ["low", "high", "max"]\n'
        'default_model = "m1"\ndefault_effort = "low"\n\n'
        f'[harnesses.beta]\nprogram = {json.dumps(str(beta))}\nacp_version = 1\n'
        'models = ["b1"]\nefforts = ["low", "high"]\n'
        'default_model = "b1"\ndefault_effort = "low"\n\n'
        '[presets.fast]\nharness = "alpha"\nmodel = "m1"\neffort = "low"\n'
    )
    clients = []

    def cli(*args, status=0):
        result = sp.run([viz, *args], cwd=root, env=env, capture_output=True, timeout=5, text=True)
        assert result.returncode == status, (args, result)
        if status:
            assert not result.stdout and result.stderr, (args, result)
        else:
            assert not result.stderr, (args, result)
        return result.stdout

    def data(*args):
        return json.loads(cli(*args))

    def launches():
        f = root / "launches"
        return [(line.split()[0], int(line.split()[1])) for line in f.read_text().splitlines()] if f.exists() else []

    server = sp.Popen([viz, "server", "run"], cwd=root, env=env)
    try:
        until(sock.exists, "multi-harness server socket")
        info = data("harnesses", "--json")
        assert info["default_harness"] == "alpha"
        assert [(h["name"], h["acp_version"], h["default"]) for h in info["harnesses"]] == [
            ("alpha", None, True),
            ("beta", 1, False),
        ]
        assert info["presets"] == [{"name": "fast", "harness": "alpha", "model": "m1", "effort": "low"}]
        harnesses_human = cli("harnesses")
        assert "alpha *" in harnesses_human and "acp=auto" in harnesses_human and "acp=v1" in harnesses_human and "fast" in harnesses_human

        all_models = data("models", "--json")
        assert [(m["harness"], m["model"], m["default"]) for m in all_models] == [
            ("alpha", "m1", True),
            ("alpha", "m2", False),
            ("beta", "b1", True),
        ]
        alpha_models = data("models", "--harness", "alpha", "--json")
        assert [m["model"] for m in alpha_models] == ["m1", "m2"]
        cli("models", "--harness", "missing", status=3)

        # Create a thread using preset + effort override (flags override preset).
        t = data("thread", "create", "Switch", "--as", "fast", "--effort", "high", "--json")
        tid = str(t["thread"])
        assert t["next"] == {"harness": "alpha", "model": "m1", "effort": "high"}
        assert t["active"] is None

        # Invalid model/effort rejected cleanly.
        cli("thread", "set", tid, "--model", "nope", status=3)
        cli("thread", "set", tid, "--effort", "extreme", status=3)

        # Start a holding turn on alpha (v2).
        holder = sp.Popen([viz, "send", tid, "hold"], cwd=root, env=env,
                          stdout=sp.PIPE, stderr=sp.PIPE)
        clients.append(holder)
        assert select.select([holder.stdout], [], [], 5)[0], "no incremental output"
        assert os.read(holder.stdout.fileno(), 64) == b"started"
        alpha_pid = launches()[-1][1]
        assert launches()[-1][0] == "alpha"

        # Change model mid-turn: active stays on m1 while next updates to m2 and keeps effort high.
        # Also confirm unpinned alpha auto-negotiated ACP v2 and merged advertised configOptions.
        after_start = data("harnesses", "--json")
        assert [(h["name"], h["acp_version"]) for h in after_start["harnesses"]] == [("alpha", 2), ("beta", 1)]
        alpha_info = next(h for h in after_start["harnesses"] if h["name"] == "alpha")
        assert "medium" in alpha_info["efforts"], alpha_info
        discovered_models = data("models", "--harness", "alpha", "--json")
        assert [(m["model"], m["default"]) for m in discovered_models] == [
            ("m1", True),
            ("m2", False),
            ("script-default", False),
            ("script-fast", False),
        ], discovered_models
        updated = data("thread", "set", tid, "--model", "m2", "--json")
        assert updated["active"] == {"harness": "alpha", "model": "m1", "effort": "high"}
        assert updated["next"] == {"harness": "alpha", "model": "m2", "effort": "high"}
        shown_human = cli("thread", "show", tid)
        assert "[active: alpha/m1/high]" in shown_human and "[next: alpha/m2/high]" in shown_human

        # Stop turn -> active clears, next stays m2/high.
        cli("stop", tid)
        assert holder.wait(timeout=5) == 5
        after_stop, = data("thread", "show", tid, "--json")
        assert after_stop["active"] is None
        assert after_stop["next"] == {"harness": "alpha", "model": "m2", "effort": "high"}

        # Switch harness to beta (v1): incompatible model m2 clears, supported effort high preserved.
        switched = data("thread", "set", tid, "--harness", "beta", "--json")
        assert switched["next"] == {"harness": "beta", "model": None, "effort": "high"}
        until(lambda: not alive(alpha_pid), "alpha worker survived harness switch")

        # First turn on beta receives structured handoff context over the ACP wire,
        # while the persisted transcript prompt remains clean.
        beta_first = cli("send", tid, "protocol")
        assert "Reason: harness switch" in beta_first and "From: alpha" in beta_first and "To: beta" in beta_first, beta_first
        assert "## Original Goal" in beta_first and "hold" in beta_first and "## Next Request\nprotocol" in beta_first, beta_first
        assert launches()[-1][0] == "beta"
        assert launches()[-1][1] != alpha_pid
        assert "> protocol\n" in cli("show", tid) and "> ## Handoff" not in cli("show", tid)

        # Second turn on beta reuses its warm v1 session without duplicating handoff.
        assert cli("send", tid, "protocol") == "started v1 new\n"

        # Switch back to alpha: resumes alpha's saved v2 session cleanly without duplicating handoff.
        cli("thread", "set", tid, "--harness", "alpha")
        assert cli("send", tid, "protocol") == "started v2 resume\n"
        assert launches()[-1][0] == "alpha"

        # Switch back to beta again: cold-loads beta's saved v1 session cleanly without handoff.
        cli("thread", "set", tid, "--harness", "beta")
        assert cli("send", tid, "protocol") == "started v1 load\n"
        assert launches()[-1][0] == "beta"

        # Return to alpha before simulating session loss on alpha.
        cli("thread", "set", tid, "--harness", "alpha")

        # viz run accepts --harness/--model/--effort flags.
        run_beta = data("run", "protocol", "--harness", "beta", "--model", "b1", "--json")
        assert run_beta["output"] == "started v1 new"
        run_beta_row, = data("thread", "show", str(run_beta["thread"]), "--json")
        assert run_beta_row["next"] == {"harness": "beta", "model": "b1", "effort": None}
    finally:
        for client in clients:
            if client.poll() is None:
                client.kill()
                client.wait()
        server.terminate()
        assert server.wait(timeout=5) == 0
        for _, pid in launches():
            if alive(pid):
                raise AssertionError(f"child {pid} survived shutdown")

    # Simulate session loss for alpha in SQLite, restart, and verify SessionLost recovery
    # clears the stale row, opens a fresh session, and sends structured handoff context.
    db = state / "viz.db"
    with sqlite3.connect(db) as con:
        con.execute("UPDATE sessions SET session_id='missing-session' WHERE thread_id=? AND program=?", (tid, str(alpha)))
    con.close()
    server = sp.Popen([viz, "server", "run"], cwd=root, env=env)
    try:
        until(sock.exists, "multi-harness restart socket")
        recovered = cli("send", tid, "after loss")
        assert "Reason: session lost" in recovered and "## Original Goal" in recovered and "hold" in recovered, recovered
        assert "## Next Request\nafter loss" in recovered, recovered
        with sqlite3.connect(db) as con:
            row = con.execute("SELECT session_id FROM sessions WHERE thread_id=? AND program=?", (tid, str(alpha))).fetchone()
        con.close()
        assert row == ("s",), row
        # Subsequent turn reuses the freshly opened warm session cleanly.
        assert cli("send", tid, "protocol") == "started v2 new\n"
    finally:
        server.terminate()
        assert server.wait(timeout=5) == 0
        for _, pid in launches():
            if alive(pid):
                raise AssertionError(f"child {pid} survived shutdown")


def exercise_warm_lru(root):
    viz = Path("target/bin/viz").resolve(strict=True)
    agent = viz.with_name("scripted-agent").resolve(strict=True)
    state = root / "private"
    config = root / "config.toml"
    sock = state / "viz.sock"
    env = dict(HOME=str(root), PATH=os.environ["PATH"], VIZ_STATE=str(state),
               VIZ_CONFIG=str(config), XDG_STATE_HOME=str(root / "state"),
               XDG_CONFIG_HOME=str(root / "config"))
    harness = root / "agent"
    harness.write_text(f'#!{shutil.which("bash")}\necho "$$" >> "$HOME/pids"\nexec "{agent}"\n')
    harness.chmod(0o700)
    config.write_text(
        "harness = " + json.dumps(str(harness)) + "\n"
        "[warm]\nidle_ttl_ms = 300000\nmax_idle = 1\nmax_background = 1\n"
    )

    def cli(*args):
        result = sp.run([viz, *args], cwd=root, env=env, capture_output=True, timeout=5, text=True)
        assert result.returncode == 0, (args, result)
        assert not result.stderr, (args, result)
        return result.stdout

    def pids():
        f = root / "pids"
        return [int(line) for line in f.read_text().splitlines()] if f.exists() else []

    server = sp.Popen([viz, "server", "run"], cwd=root, env=env)
    try:
        until(sock.exists, "warm lru server socket")
        t1 = cli("thread", "create").strip()
        t2 = cli("thread", "create").strip()
        assert cli("send", t1, "first") == "started first\n"
        pid1 = pids()[-1]
        assert alive(pid1)
        # Running a turn on thread 2 exceeds max_idle=1 and evicts thread 1's idle worker.
        assert cli("send", t2, "second") == "started second\n"
        pid2 = pids()[-1]
        assert pid2 != pid1
        until(lambda: not alive(pid1), "evicted idle worker A survived LRU eviction")
        assert alive(pid2)
        # Returning to thread 1 launches a new worker and evicts thread 2's idle worker.
        assert cli("send", t1, "protocol") == "started v2 resume\n"
        pid3 = pids()[-1]
        assert pid3 != pid1 and pid3 != pid2
        until(lambda: not alive(pid2), "evicted idle worker B survived LRU eviction")
        assert alive(pid3)
    finally:
        server.terminate()
        assert server.wait(timeout=5) == 0
        for pid in pids():
            if alive(pid):
                raise AssertionError(f"child {pid} survived shutdown")


for version in (1, 2):
    with tempfile.TemporaryDirectory(prefix="viz-") as directory:
        exercise(Path(directory), version)
    print(f"CLI and ACP v{version} process checks passed")

with tempfile.TemporaryDirectory(prefix="viz-multi-") as directory:
    exercise_multi_harness(Path(directory))
print("Multi-harness, handoff, session recovery, and configOptions process checks passed")

with tempfile.TemporaryDirectory(prefix="viz-warm-") as directory:
    exercise_warm_lru(Path(directory))
print("Warm-session LRU eviction process checks passed")
