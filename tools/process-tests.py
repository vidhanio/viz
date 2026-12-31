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
        # Server-assigned IDs only (--id is removed).
        assert cli("thread", "create") == "1\n"
        t1 = data("thread", "show", "1", "--json")
        assert isinstance(t1, dict) and t1["title"] == "Thread 1"
        cli("thread", "create", "--id", "1", status=2)
        cli("show", "2", status=3)
        assert cli("thread", "create") == "2\n"
        # discover-available-agents. The child reports its actual handshake.
        assert cli("send", "1", "protocol") == f"started v{version} new\n"
        first = follow("1")
        pid, = children()
        # A has not replied to its prompt. B can still stream and finish.
        assert cli("send", "2", "hello") == "started hello\n"
        assert viz_threads()[:2] == ["1", "2"], viz_threads()
        # follow-background-work: events emits tool call + advertised command + usage.
        assert cli("send", "2", "events") == "started events\n"
        tasks_2 = data("tasks", "2", "--json")
        assert any(t["id"] == "tool" and t["status"] == "completed" for t in tasks_2["tasks"]), tasks_2
        assert any(c["name"] == "help" for c in tasks_2["commands"]), tasks_2
        # resolve-slash-input: literal //help, viz /help, and colliding agent /help --command.
        assert cli("send", "2", "//help") == "started /help\n"
        slash_viz_help = cli("send", "2", "/help")
        assert "Usage: viz" in slash_viz_help and "started" not in slash_viz_help, slash_viz_help
        assert cli("send", "2", "/help", "--command") == "started /help\n"
        # defer-a-question: permission exits 3 with runnable viz answer command;
        # ordinary send text cannot approve it; questions --next finds thread 2; answer completes turn!
        perm_res = sp.run([viz, "send", "2", "permission"], cwd=root, env=env, capture_output=True, timeout=5, text=True)
        assert perm_res.returncode == 3, perm_res
        assert "viz answer 2 " in perm_res.stderr and "--choose <yes|no>" in perm_res.stderr, perm_res
        plain_attempt = cli("send", "2", "yes")
        assert "question pending; ordinary text cannot approve it" in plain_attempt, plain_attempt
        blocked_next = data("questions", "--next", "--json")
        assert blocked_next["thread"] == 2 and len(blocked_next["questions"]) == 1, blocked_next
        perm_qid = str(blocked_next["questions"][0]["id"])
        assert blocked_next["questions"][0]["kind"] == "permission"
        # Remove queued plain text so completing the permission turn doesn't auto-run it.
        taken_plain = data("queue", "take", "2", "--json")
        assert [p["prompt"] for p in taken_plain] == ["yes"], taken_plain
        # Invalid option refused cleanly (exit 3), valid --choose yes approves and completes turn!
        cli("answer", "2", perm_qid, "--choose", "bogus", status=3)
        cli("answer", "2", perm_qid, "--choose", "yes")
        show_contains("2", "started yes\n[completed]")
        # Already-resolved question refuses duplicate answer cleanly.
        cli("answer", "2", perm_qid, "--decline", status=3)
        assert data("questions", "2", "--json") == []
        # Form question: exits 3, answer with --field K=V completes with "started accept".
        form_res = sp.run([viz, "send", "2", "form"], cwd=root, env=env, capture_output=True, timeout=5, text=True)
        assert form_res.returncode == 3 and "viz answer 2 " in form_res.stderr and "--field" in form_res.stderr, form_res
        form_q = data("questions", "2", "--json")[0]
        cli("answer", "2", str(form_q["id"]), "--field", "name=ada")
        show_contains("2", "started accept\n[completed]")
        # URL question: exits 3, decline completes with "started decline".
        url_res = sp.run([viz, "send", "2", "url"], cwd=root, env=env, capture_output=True, timeout=5, text=True)
        assert url_res.returncode == 3 and "viz answer 2 " in url_res.stderr and "--accept" in url_res.stderr, url_res
        url_q = data("questions", "2", "--json")[0]
        cli("answer", "2", str(url_q["id"]), "--decline")
        show_contains("2", "started decline\n[completed]")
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
        # A vanished reader cannot cancel the job.
        reader = follow("1")
        reader.kill()
        reader.wait()
        assert "[running]" in cli("show", "1") and alive(pid)
        cli("stop", "1")
        show_contains("1", "started again\n[completed]\n> hold\nstarted\n[cancelled]")
        # 12 KB prompt & 12 KB streaming reply prove the old 1 KB wall is gone.
        big = "B" * (12 * 1024)
        big_reply = cli("send", "1", "-", stdin=big)
        assert big_reply == f"started {big}\n", len(big_reply)
        show_contains("1", f"started {big}\n[completed]")
        # Busy-thread send without steering queues visibly; stopping halts dispatch and preserves recovery.
        blocker = follow("2")
        cli("send", "2", "detached", "--detach")
        queued_2 = data("queue", "list", "2", "--json")
        assert len(queued_2) == 1 and queued_2[0]["prompt"] == "detached" and queued_2[0]["state"] == "waiting", queued_2
        cli("stop", "2")
        assert blocker.wait(timeout=5) == 5
        halted_2 = data("queue", "list", "2", "--json")
        assert len(halted_2) == 1 and halted_2[0]["state"] == "halted", halted_2
        taken_2 = data("queue", "take", "2", "--json")
        assert len(taken_2) == 1 and taken_2[0]["prompt"] == "detached", taken_2
        assert data("queue", "list", "2", "--json") == []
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
        # Project creation defaults --dir to current working directory when omitted.
        cwd_proj_dir = root / "cwd_proj"
        cwd_proj_dir.mkdir()
        cwd_created = sp.run([viz, "project", "create", "cwd-demo", "--json"], cwd=cwd_proj_dir, env=env,
                             capture_output=True, timeout=5, text=True)
        assert cwd_created.returncode == 0 and not cwd_created.stderr, cwd_created
        cwd_proj = json.loads(cwd_created.stdout)
        assert cwd_proj["name"] == "cwd-demo" and cwd_proj["cwd"] == str(cwd_proj_dir) and cwd_proj["project"] == 2
        cwd_preview = data("project", "delete", "cwd-demo", "--json")
        cli("project", "delete", "cwd-demo", "--confirm", cwd_preview["confirm"])
        # Auto-assigned project ID (gets 3 since 1=local and deleted 2 is never reused).
        created_proj = data("project", "create", "draft", "--dir", str(old), "--json")
        assert created_proj == {"project": 3, "lead": 3, "name": "draft", "cwd": str(old)}
        cli("project", "rename", "draft", "Atlas")
        project = data("project", "show", "Atlas", "--json")
        assert isinstance(project, dict) and project["lead"] == 3 and project["cwd"] == str(old)
        assert "Atlas" in cli("project", "list") and str(old) in cli("project", "show", "Atlas")
        # Create threads with auto-assigned IDs (3, 4, 5).
        assert cli("thread", "create", "draft", "--project", "Atlas") == "3\n"
        cli("thread", "rename", "3", "Parent")
        created_child = data("thread", "create", "Child", "--project", "Atlas", "--parent", "Parent", "--json")
        assert created_child["thread"] == 4 and created_child["parent"] == 3
        cli("thread", "create", "wrong", "--project", "local", "--parent", "Parent", status=3)
        assert cli("thread", "create", "Child", "--project", "local") == "5\n"
        cli("send", "Child", "ambiguous", status=3)
        assert data("search", "ambiguous", "--json") == []
        cli("thread", "rename", "5", "Other")
        assert cli("send", "Parent", "Atlas parent") == "started Atlas parent\n"
        assert last_directory() == old
        warm = children()[-1]
        # Test '-' stdin alias on send.
        cli("send", "Child", "-", stdin="Atlas child %_")
        assert last_directory() == old
        before = cli("show", "Child")
        for invalid in ("relative", str(source), str(root / "missing")):
            cli("project", "move", "Atlas", "--dir", invalid, status=3)
            assert data("project", "show", "3", "--json") == project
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
        assert "3  Parent" in tree_text and "\n  4  Child" in tree_text
        # restore-a-conversation. Refuse sends while closed, even after restart.
        cli("thread", "archive", "Child")
        assert "Child" not in cli("list", "--project", "Atlas")
        assert "Child" in cli("list", "--project", "Atlas", "--archived")
        assert "[archived]" in cli("list", "--project", "Atlas", "--archived")
        cli("send", "Child", "ignored", status=3)
        assert cli("show", "4") == before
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
        current = data("project", "show", "3", "--json")
        assert current == dict(project, cwd=str(new))
        parent, child = data("list", "--project", "Atlas", "--tree", "--json")
        assert parent["thread"] == child["parent"] == 3
        assert parent["cwd"] == child["cwd"] == str(new) and child["archived"]
        assert "Atlas parent" in cli("show", "3")
        assert cli("show", "4") == before
        cli("thread", "restore", "4")
        cli("send", "Child", "continue")
        assert last_directory() == new
        child_after = cli("show", "Child")
        assert child_after.startswith(before + "> continue\nstarted ")
        assert "Atlas child %_" in child_after[len(before):]
        assert "## Original Goal" in child_after[len(before):]
        assert "## Next Request\ncontinue\n[completed]\n" in child_after[len(before):]
        # CLI rejects --limit 201 at parse time via PageLimit (exit 2).
        cli("show", "Child", "--limit", "201", status=2)
        # VIZ_THREAD defaults for read-only show/thread show and auto-parent on run.
        assert cli("show", extra_env={"VIZ_THREAD": "4"}) == cli("show", "4")
        assert data("thread", "show", "--json", extra_env={"VIZ_THREAD": "4"}) == data("thread", "show", "4", "--json")
        cli("show", status=2, extra_env={"VIZ_THREAD": "invalid"})
        env_child = data("run", "child from env", "--detach", "--json", extra_env={"VIZ_THREAD": "4"})
        assert env_child["project"] == 3
        env_child_row = data("thread", "show", str(env_child["thread"]), "--json")
        assert env_child_row["parent"] == 4 and env_child_row["project"] == 3
        show_contains(str(env_child["thread"]), "started child from env\n[completed]")
        assert viz_threads()[-1] == str(env_child["thread"])
        env_root = data("run", "root from env", "--root", "--detach", "--json", extra_env={"VIZ_THREAD": "4"})
        assert env_root["project"] == 1
        env_root_row = data("thread", "show", str(env_root["thread"]), "--json")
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
        human_preview = cli("project", "delete", "3")
        assert "project 3 (Atlas)" in human_preview and "viz project delete 3 --confirm " in human_preview
        preview = data("project", "delete", "3", "--json")
        assert [t["thread"] for t in preview["conversations"]] == [3, 4]
        assert preview["projects"] == [current] and "all files" in preview["effect"]
        confirm("thread", "Parent", status=3)
        cli("send", "4", "hold", "--detach")
        show_contains("4", "started\n[running]")
        confirm("project", "Atlas", status=3)
        confirm("thread", "4", status=3)
        cli("thread", "archive", "4", status=3)
        cli("project", "move", "3", "--dir", str(old), status=3)
        cli("stop", "4")
        show_contains("4", "[cancelled]")
        cli("project", "delete", "3", "--confirm", preview["confirm"], status=3)
        confirm("thread", "4")
        assert not data("search", "Atlas child", "--json")
        assert data("list", "--project", "Atlas", "--tree", "--json") == [parent]
        # Auto-assigned thread skips deleted 4 and the VIZ_THREAD children.
        assert cli("thread", "create", "new child", "--project", "Atlas", "--parent", "Parent") == f"{next_auto_after_env}\n"
        cli("send", str(next_auto_after_env), "Atlas gone")
        worker = children()[-1]
        surviving = cli("show", "1")
        confirm("project", "Atlas")
        until(lambda: not alive(worker), "worker survived deletion")
        cli("show", "3", status=3)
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
        assert [t["thread"] for t in data("list", "--json")] == [1, 2, 5, run_id, run_id + 1, run_id + 2]
        # Deleted projects 2 and 3 are never reused.
        assert cli("project", "create", "fresh", "--dir", str(old)) == "4\n"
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
        info = data("models", "--json")
        assert info["default_harness"] == "alpha"
        assert [(h["name"], h["acp_version"], h["default"], h["models"], h["default_model"], h["default_effort"]) for h in info["harnesses"]] == [
            ("alpha", None, True, ["m1", "m2"], "m1", "low"),
            ("beta", 1, False, ["b1"], "b1", "low"),
        ]
        assert info["presets"] == [{"name": "fast", "harness": "alpha", "model": "m1", "effort": "low"}]
        models_human = cli("models")
        assert "alpha *" in models_human and "acp=auto" in models_human and "acp=v1" in models_human and "fast" in models_human
        assert "m1 *" in models_human and "m2" in models_human and "b1 *" in models_human

        alpha_info = data("models", "--harness", "alpha", "--json")
        assert [h["name"] for h in alpha_info["harnesses"]] == ["alpha"]
        assert alpha_info["harnesses"][0]["models"] == ["m1", "m2"]
        assert alpha_info["presets"] == [{"name": "fast", "harness": "alpha", "model": "m1", "effort": "low"}]
        beta_info = data("models", "--harness", "beta", "--json")
        assert [h["name"] for h in beta_info["harnesses"]] == ["beta"]
        assert beta_info["presets"] == []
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
        after_start = data("models", "--json")
        assert [(h["name"], h["acp_version"]) for h in after_start["harnesses"]] == [("alpha", 2), ("beta", 1)]
        alpha_info = next(h for h in after_start["harnesses"] if h["name"] == "alpha")
        assert "medium" in alpha_info["efforts"], alpha_info
        discovered = data("models", "--harness", "alpha", "--json")
        assert discovered["harnesses"][0]["models"] == ["m1", "m2", "script-default", "script-fast"], discovered
        assert discovered["harnesses"][0]["default_model"] == "m1", discovered
        updated = data("thread", "set", tid, "--model", "m2", "--json")
        assert updated["active"] == {"harness": "alpha", "model": "m1", "effort": "high"}
        assert updated["next"] == {"harness": "alpha", "model": "m2", "effort": "high"}
        shown_human = cli("thread", "show", tid)
        assert "[active: alpha/m1/high]" in shown_human and "[next: alpha/m2/high]" in shown_human

        # Stop turn -> active clears, next stays m2/high.
        cli("stop", tid)
        assert holder.wait(timeout=5) == 5
        after_stop = data("thread", "show", tid, "--json")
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
        run_beta_row = data("thread", "show", str(run_beta["thread"]), "--json")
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
        "[sessions]\nidle_timeout = \"5m\"\nmax_idle = 1\nmax_background = 1\n"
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


def exercise_steering_queue(root):
    viz = Path("target/bin/viz").resolve(strict=True)
    agent = viz.with_name("scripted-agent").resolve(strict=True)
    state = root / "private"
    config = root / "config.toml"
    sock = state / "viz.sock"
    env = dict(HOME=str(root), PATH=os.environ["PATH"], VIZ_STATE=str(state),
               VIZ_CONFIG=str(config), XDG_STATE_HOME=str(root / "state"),
               XDG_CONFIG_HOME=str(root / "config"))

    # Controllable ACP v1 agent advertising _meta.steering.supported = true.
    steer_agent = root / "steer-agent.py"
    steer_agent.write_text(
        "#!/usr/bin/env python3\n"
        "import json, sys\n"
        "held_id = None\n"
        "def emit(obj):\n"
        "    sys.stdout.write(json.dumps(obj) + '\\n')\n"
        "    sys.stdout.flush()\n"
        "def chunk(text):\n"
        "    emit({'jsonrpc':'2.0','method':'session/update','params':{'sessionId':'s','update':{'sessionUpdate':'agent_message_chunk','messageId':'m','content':{'type':'text','text':text}}}})\n"
        "for raw in sys.stdin:\n"
        "    msg = json.loads(raw)\n"
        "    method = msg.get('method')\n"
        "    rid = msg.get('id')\n"
        "    if method == 'initialize':\n"
        "        emit({'jsonrpc':'2.0','id':rid,'result':{'protocolVersion':1,'_meta':{'steering':{'supported':True}},'agentCapabilities':{'loadSession':True,'sessionCapabilities':{'list':{},'close':{}}}}})\n"
        "    elif method == 'session/new':\n"
        "        emit({'jsonrpc':'2.0','id':rid,'result':{'sessionId':'s'}})\n"
        "    elif method == 'session/prompt':\n"
        "        text = msg['params']['prompt'][0]['text']\n"
        "        chunk('started')\n"
        "        if text == 'hold':\n"
        "            held_id = rid\n"
        "        else:\n"
        "            chunk(' ' + text)\n"
        "            emit({'jsonrpc':'2.0','id':rid,'result':{'stopReason':'end_turn'}})\n"
        "    elif method == '_session/steering':\n"
        "        text = msg['params']['prompt'][0]['text']\n"
        "        if held_id is not None:\n"
        "            chunk(' [steered: ' + text + ']')\n"
        "            emit({'jsonrpc':'2.0','id':rid,'result':{'outcome':'injected'}})\n"
        "            if text.startswith('finish'):\n"
        "                emit({'jsonrpc':'2.0','id':held_id,'result':{'stopReason':'end_turn'}})\n"
        "                held_id = None\n"
        "        else:\n"
        "            emit({'jsonrpc':'2.0','id':rid,'result':{'outcome':'missed'}})\n"
        "    elif method == 'session/cancel':\n"
        "        if held_id is not None:\n"
        "            emit({'jsonrpc':'2.0','id':held_id,'result':{'stopReason':'cancelled'}})\n"
        "            held_id = None\n"
    )
    steer_agent.chmod(0o700)

    plain_agent = root / "plain-agent"
    plain_agent.write_text(f'#!{shutil.which("bash")}\nexec "{agent}"\n')
    plain_agent.chmod(0o700)

    config.write_text(
        'default_harness = "steerable"\n\n'
        f'[harnesses.steerable]\nprogram = {json.dumps(str(steer_agent))}\nacp_version = 1\n\n'
        f'[harnesses.plain]\nprogram = {json.dumps(str(plain_agent))}\nacp_version = 1\n'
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

    def show_contains(thread, contains):
        until(lambda: contains in cli("show", thread), (thread, contains))

    def follow_hold(thread):
        client = sp.Popen([viz, "send", thread, "hold"], cwd=root, env=env,
                          stdout=sp.PIPE, stderr=sp.PIPE)
        clients.append(client)
        assert select.select([client.stdout], [], [], 5)[0], "no incremental output"
        assert os.read(client.stdout.fileno(), 64) == b"started"
        return client

    server = sp.Popen([viz, "server", "run"], cwd=root, env=env)
    try:
        until(sock.exists, "steering-queue server socket")
        # 1. Steerable thread: queue two identical follow-ups, steer active turn, finish -> auto-dispatch both!
        t_steer = cli("thread", "create", "Steer", "--harness", "steerable").strip()
        holder = follow_hold(t_steer)
        q1_out = cli("send", t_steer, "Write docs", "--queue")
        assert q1_out.startswith("queued #"), q1_out
        q2_out = cli("send", t_steer, "Write docs", "--queue")
        assert q2_out.startswith("queued #"), q2_out
        items = data("queue", "list", t_steer, "--json")
        assert len(items) == 2 and items[0]["id"] != items[1]["id"], items
        assert [i["prompt"] for i in items] == ["Write docs", "Write docs"]

        # Steer active turn while both queued prompts wait; correction joins active turn!
        steer_out = cli("send", t_steer, "Keep public API")
        assert steer_out.startswith("steered"), steer_out
        show_contains(t_steer, "[steered: Keep public API]")
        # Still 2 waiting items (steering retired without replaying).
        until(lambda: len(data("queue", "list", t_steer, "--json")) == 2, "steering settled")
        # Send "finish" steer to complete the held turn -> queued follow-ups auto-dispatch in order!
        cli("send", t_steer, "finish")
        assert holder.wait(timeout=5) == 0
        show_contains(t_steer, "[steered: finish]\n[completed]\n> Write docs\nstarted Write docs\n[completed]\n> Write docs\nstarted Write docs\n[completed]")
        assert data("queue", "list", t_steer, "--json") == []

        # 2. Non-steering fallback + promote + takeback + stale promote refusal.
        t_plain = cli("thread", "create", "Plain", "--harness", "plain").strip()
        plain_holder = follow_hold(t_plain)
        cli("send", t_plain, "first", "--queue", "--detach")
        cli("send", t_plain, "second", "--queue", "--detach")
        fb_out = cli("send", t_plain, "third")
        assert "steering unavailable; queued to run next" in fb_out, fb_out
        plain_q = data("queue", "list", t_plain, "--json")
        assert [i["prompt"] for i in plain_q] == ["first", "second", "third"], plain_q
        assert plain_q[2]["note"] == "steering unavailable; queued to run next"

        # Promote second to front without cancelling active turn.
        promoted = data("queue", "promote", t_plain, str(plain_q[1]["id"]), "--json")
        assert [i["prompt"] for i in promoted["queue"]] == ["second", "first", "third"], promoted
        assert plain_holder.poll() is None

        # Take back third, then stale promote of third MUST fail cleanly (exit 3) without promoting neighbour.
        taken_one = data("queue", "take", t_plain, str(plain_q[2]["id"]), "--json")
        assert len(taken_one) == 1 and taken_one[0]["prompt"] == "third", taken_one
        cli("queue", "promote", t_plain, str(plain_q[2]["id"]), status=3)
        after_stale = data("queue", "list", t_plain, "--json")
        assert [i["prompt"] for i in after_stale] == ["second", "first"], after_stale

        # Stop plain thread -> halts dispatch; take back all remaining prompts in order.
        cli("stop", t_plain)
        assert plain_holder.wait(timeout=5) == 5
        taken_rest = data("queue", "take", t_plain, "--json")
        assert [i["prompt"] for i in taken_rest] == ["second", "first"], taken_rest

        # 3. Tree stop across parent + child + restart recovery of halted prompts.
        parent = cli("thread", "create", "TreeParent", "--harness", "plain").strip()
        child = cli("thread", "create", "TreeChild", "--parent", parent, "--harness", "plain").strip()
        p_hold = follow_hold(parent)
        c_hold = follow_hold(child)
        cli("send", parent, "parent-queued", "--queue", "--detach")
        cli("send", child, "child-queued-1", "--queue", "--detach")
        cli("send", child, "child-queued-2", "--queue", "--detach")

        cli("stop", parent, "--tree")
        assert p_hold.wait(timeout=5) == 5
        assert c_hold.wait(timeout=5) == 5

        grouped_human = cli("queue", "list")
        assert f"thread {parent} (TreeParent) [halted]" in grouped_human, grouped_human
        assert f"thread {child} (TreeChild) [halted]" in grouped_human, grouped_human
        assert "parent-queued" in grouped_human and "child-queued-1" in grouped_human
    finally:
        for client in clients:
            if client.poll() is None:
                client.kill()
                client.wait()
        server.terminate()
        assert server.wait(timeout=5) == 0

    # Restart server: verify halted prompts survive restart and automatic dispatch stays halted!
    server = sp.Popen([viz, "server", "run"], cwd=root, env=env)
    try:
        until(sock.exists, "steering-queue restart socket")
        restarted_q = data("queue", "list", "--json")
        assert len(restarted_q) == 3, restarted_q
        assert all(item["state"] == "halted" and item["halted"] for item in restarted_q), restarted_q
        p_rec = data("queue", "take", parent, "--json")
        assert [r["prompt"] for r in p_rec] == ["parent-queued"], p_rec
        c_rec = data("queue", "take", child, "--json")
        assert [r["prompt"] for r in c_rec] == ["child-queued-1", "child-queued-2"], c_rec
        assert data("queue", "list", "--json") == []
    finally:
        server.terminate()
        assert server.wait(timeout=5) == 0


def exercise_questions_and_background(root):
    viz = Path("target/bin/viz").resolve(strict=True)
    state = root / "private"
    config = root / "config.toml"
    sock = state / "viz.sock"
    env = dict(HOME=str(root), PATH=os.environ["PATH"], VIZ_STATE=str(state),
               VIZ_CONFIG=str(config), XDG_STATE_HOME=str(root / "state"),
               XDG_CONFIG_HOME=str(root / "config"))

    bg_agent = root / "bg-agent.py"
    bg_agent.write_text(
        "#!/usr/bin/env python3\n"
        "import json, sys, threading, time\n"
        "lock = threading.Lock()\n"
        "held = False\n"
        "def emit(obj):\n"
        "    with lock:\n"
        "        sys.stdout.write(json.dumps(obj) + '\\n')\n"
        "        sys.stdout.flush()\n"
        "def upd(body):\n"
        "    emit({'jsonrpc':'2.0','method':'session/update','params':{'sessionId':'s','update':body}})\n"
        "def chunk(text):\n"
        "    upd({'sessionUpdate':'agent_message_chunk','messageId':'m','content':{'type':'text','text':text}})\n"
        "def idle(reason='end_turn'):\n"
        "    upd({'sessionUpdate':'state_update','state':'idle','stopReason':reason})\n"
        "for raw in sys.stdin:\n"
        "    msg = json.loads(raw)\n"
        "    method = msg.get('method')\n"
        "    rid = msg.get('id')\n"
        "    if method == 'initialize':\n"
        "        emit({'jsonrpc':'2.0','id':rid,'result':{'protocolVersion':2,'info':{'name':'bg','version':'1'},'capabilities':{'session':{}}}})\n"
        "    elif method == 'session/new':\n"
        "        emit({'jsonrpc':'2.0','id':rid,'result':{'sessionId':'s','availableCommands':[{'type':'command','name':'review','description':'Review diff'},{'type':'command','name':'help','description':'Agent help'}]}})\n"
        "    elif method == 'session/prompt':\n"
        "        text = msg['params']['prompt'][0]['text']\n"
        "        emit({'jsonrpc':'2.0','id':rid,'result':{'messageId':'u'}})\n"
        "        upd({'sessionUpdate':'state_update','state':'running'})\n"
        "        if text == 'bg-work':\n"
        "            upd({'sessionUpdate':'tool_call','toolCallId':'tool-bg','title':'Run suite','status':'running'})\n"
        "            upd({'sessionUpdate':'notice','severity':'warning','title':'cache warming'})\n"
        "            chunk('working')\n"
        "            held = True\n"
        "        elif text == 'emit-after':\n"
        "            chunk('done-m1')\n"
        "            idle()\n"
        "            def bg_emit():\n"
        "                time.sleep(0.05)\n"
        "                upd({'sessionUpdate':'notice','severity':'info','title':'late from m1'})\n"
        "                chunk('unsolicited-from-m1')\n"
        "            threading.Thread(target=bg_emit, daemon=True).start()\n"
        "        elif text == 'ask-url':\n"
        "            chunk('asking')\n"
        "            emit({'jsonrpc':'2.0','id':'q-url','method':'elicitation/create','params':{'sessionId':'s','mode':'url','message':'Approve OAuth','url':'https://example.invalid/oauth','elicitationId':'e1'}})\n"
        "            held = True\n"
        "        else:\n"
        "            chunk('echo:' + text)\n"
        "            idle()\n"
        "    elif method == 'tool_call/cancel':\n"
        "        emit({'jsonrpc':'2.0','id':rid,'result':{}})\n"
        "        upd({'sessionUpdate':'tool_call_update','toolCallId':msg['params']['toolCallId'],'status':'cancelled'})\n"
        "        if held:\n"
        "            held = False\n"
        "            chunk(' tool-cancelled')\n"
        "            idle()\n"
        "    elif method == 'session/cancel':\n"
        "        if held:\n"
        "            held = False\n"
        "            idle('cancelled')\n"
        "    elif 'result' in msg and rid == 'q-url':\n"
        "        act = msg['result'].get('action', 'decline')\n"
        "        held = False\n"
        "        chunk(' ' + act)\n"
        "        idle()\n"
    )
    bg_agent.chmod(0o700)
    config.write_text(
        'default_harness = "alpha"\n\n'
        f'[harnesses.alpha]\nprogram = {json.dumps(str(bg_agent))}\nacp_version = 2\n'
        'models = ["m1", "m2"]\ndefault_model = "m1"\n'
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

    def show_contains(thread, contains):
        until(lambda: contains in cli("show", thread), (thread, contains))

    server = sp.Popen([viz, "server", "run"], cwd=root, env=env)
    try:
        until(sock.exists, "bg server socket")
        t1 = cli("thread", "create", "BgWork", "--model", "m1").strip()
        # Start running tool + notice + commands; cancel tool independently via viz tasks --cancel!
        holder = sp.Popen([viz, "send", t1, "bg-work"], cwd=root, env=env, stdout=sp.PIPE, stderr=sp.PIPE)
        clients.append(holder)
        assert select.select([holder.stdout], [], [], 5)[0], "no bg-work output"
        assert os.read(holder.stdout.fileno(), 64) == b"working"
        until(lambda: any(t["id"] == "tool-bg" and t["cancellable"] for t in data("tasks", t1, "--json")["tasks"]), "running cancellable tool")
        snap = data("tasks", t1, "--json")
        assert any(n["severity"] == "warning" and n["title"] == "cache warming" for n in snap["notices"]), snap
        assert any(c["name"] == "review" for c in snap["commands"]), snap

        cli("tasks", t1, "--cancel", "tool-bg")
        assert holder.wait(timeout=5) == 0
        show_contains(t1, "working tool-cancelled\n[completed]")
        after_cancel = data("tasks", t1, "--json")
        assert any(t["id"] == "tool-bg" and t["status"] == "cancelled" and not t["cancellable"] for t in after_cancel["tasks"]), after_cancel

        # Emit unsolicited background output on m1, then switch model to m2:
        # original-session notice stays attributed to m1/s1 and MUST NOT bleed into the next prompt!
        assert cli("send", t1, "emit-after") == "done-m1\n"
        until(lambda: any(n["title"] == "unsolicited-from-m1" and n["background"] for n in data("tasks", t1, "--json")["notices"]), "unsolicited output captured")
        cli("thread", "set", t1, "--model", "m2")
        m2_reply = cli("send", t1, "after-switch")
        assert m2_reply == "echo:after-switch\n", m2_reply
        after_switch = data("tasks", t1, "--json")
        bg_notice = next(n for n in after_switch["notices"] if n["title"] == "unsolicited-from-m1")
        assert bg_notice["harness"] == "alpha" and bg_notice["model"] == "m1" and bg_notice["session_gen"] == 1, bg_notice
        # Stale availableCommands cleared on session switch!
        assert after_switch["commands"] == [], after_switch

        # URL question accepted with --accept completes cleanly; second URL question left pending across restart is recovered cleanly!
        url_res = sp.run([viz, "send", t1, "ask-url"], cwd=root, env=env, capture_output=True, timeout=5, text=True)
        assert url_res.returncode == 3 and "--accept" in url_res.stderr, url_res
        qid_accept = str(data("questions", t1, "--json")[0]["id"])
        cli("answer", t1, qid_accept, "--accept")
        show_contains(t1, "asking accept\n[completed]")

        url_res2 = sp.run([viz, "send", t1, "ask-url"], cwd=root, env=env, capture_output=True, timeout=5, text=True)
        assert url_res2.returncode == 3, url_res2
        assert len(data("questions", t1, "--json")) == 1
    finally:
        for client in clients:
            if client.poll() is None:
                client.kill()
                client.wait()
        server.terminate()
        assert server.wait(timeout=5) == 0

    # Restart server: orphaned pending question with lost ACP child is cleanly marked cancelled!
    server = sp.Popen([viz, "server", "run"], cwd=root, env=env)
    try:
        until(sock.exists, "bg restart socket")
        assert data("questions", "--json") == []
        assert data("questions", "--next", "--json") is None
    finally:
        server.terminate()
        assert server.wait(timeout=5) == 0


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

with tempfile.TemporaryDirectory(prefix="viz-queue-") as directory:
    exercise_steering_queue(Path(directory))
print("Steering, queueing, promote, takeback, and tree-stop process checks passed")

with tempfile.TemporaryDirectory(prefix="viz-qbg-") as directory:
    exercise_questions_and_background(Path(directory))
print("Questions, deferral, background tasks, cancellation, provenance, and slash process checks passed")
