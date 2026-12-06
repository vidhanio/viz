# Design

**SQLite is the program; processes are disposable.**

Every rule below follows from that sentence. When code needs a mutex, a cache that
must be invalidated, a retry loop, or a recovery special case, it is usually holding a
fact in memory that belongs in a row, or sharing something that should have one owner.

## Rules

1. **Facts are rows.** Anything a restart must not forget is committed before it has an
   effect. Memory holds only what cannot be a row: open processes, sockets, and the
   channels that reach them.

2. **One owner per live thing.** A thread's harness process, its terminals, its
   outstanding question replies, and its checkout reservation belong to that thread's
   task. Everything else sends it messages. A registry of live things is a task that owns
   a map, never a map behind a lock.

3. **Intent, effect, outcome.** An effect on the outside world (a prompt, a cancel, an
   answer, a git change, a delegation) is a committed intent keyed by an id that already
   exists (run, request, task), performed by its owner after the commit, and closed by a
   committed outcome. The first commit wins. After any crash the intent is still there,
   and doing it again is harmless because it is keyed.

4. **Derive; never invalidate.** A value computable from rows is computed when it is
   needed. The only memoization allowed is keyed by immutable input (an entry revision, a
   blob digest, a file's content hash): it is never wrong, only evicted. A cache that has
   to be told when it is stale is a bug waiting for the event nobody told it about.

5. **Changes come from commits.** The change journal, written by triggers in the same
   transaction, is the only source of change notifications. Clients fold a snapshot and
   the changes after it into one replica. Nothing polls, and nothing calls "refresh".

6. **Crash, restart, reboot, and upgrade are one event.** On start, the daemon settles
   whatever was running and queues a continuation for each turn the user did not stop.
   The harness reloads its saved session and is asked to continue; when it cannot reload,
   viz primes a new session from its own transcript. A graceful shutdown just exits, so
   there is exactly one recovery path and it runs every time.

7. **Runs anywhere, needs nothing.** The daemon is a plain process with its state in one
   directory. A service manager may keep it running but is never required.

8. **Clients are a fold plus intents.** `viz-client` owns every rule two clients share.
   Desktop and TUI render the replica and send intents; they hold only transient
   interaction state.

## Durability, concretely

What survives a daemon restart, a crash, or a reboot:

- Threads, history, queued inputs, drafts, attachments: rows.
- A turn in progress: its run row and the transcript it had published. On start it is
  settled as interrupted and a continuation run ("Continue from where you left off.") is
  queued ahead of the user's queued inputs.
- A stop the user requested: the stop intent row. A stopped turn is not continued.
- A question the harness was waiting on: withdrawn as `Restarted`. The continued agent
  asks again if it still needs the answer.

What does not survive: the harness process, its running terminal commands, and output it
produced after the last published batch. The continuation prompt hands the turn back to
the agent, which can see from the workspace what it had done.

This replaces the per-session worker processes planned earlier (spooled events,
process leases, startup adoption). Keeping processes alive across restarts bought
continuity of terminal commands at the cost of a second state machine with its own
storage, liveness checks, and version skew. Continuing from durable state is simpler and
works the same after a reboot, which process continuity never could.

## Where the code is not there yet

These are the known gaps, roughly in the order they should close.

- **Shared maps behind mutexes in the server.** `Workers` (drivers by thread),
  `Requests` (question waiters), `git::Reservations`, `harnesses::Checks`, notification
  views, and delegation sets are each a `Mutex<HashMap>` shared through `Arc<Workspace>`.
  They become state owned by per-thread tasks and one supervisor that spawns a thread's
  task when its rows say it has work (rule 2).
- **Question delivery through an in-memory waiter.** An answer becomes an intent row the
  thread task delivers (rule 3), so an answer committed while the harness is busy, or
  across a restart, is never lost in a map.
- **The journal's branch cache.** `Journal` caches each checkout's branch and misses
  `git switch`. Read the branch when projecting, or let the git watcher commit it
  (rule 4).
- **viz-acp's session state behind a mutex.** The ACP session's state, terminals, and
  pending tables are shared between the connection reader and callers. The session
  becomes one task owning its state, with callers sending it commands (rule 2).
- **No daemon autostart.** A client that finds no daemon should start one, so opening
  viz after a reboot is all it takes to resume work (rule 7).
