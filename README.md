# viz

A persistent terminal workspace for coding agents, written in [Blood](https://github.com/anomalyco/blood).

Early in its port from Rust. [PLAN.md](PLAN.md) has the design and what's left.

## Try it

There is no terminal interface yet, only a daemon and commands.

```sh
blood build viz.main -o ./viz
export VIZ_DIR=/tmp/viz-try && mkdir -p "$VIZ_DIR"
printf '[harnesses.claude]\ncommand = ["claude-agent-acp"]\n' > "$VIZ_DIR/config.toml"
./viz serve &
./viz new "First thread"                    # in this directory; prints the thread's id
./viz new --branch fix "Second thread"      # in a new worktree
./viz send 1 "What is in this directory?"
./viz wait 1                                # until it finishes or asks something
./viz search directory
./viz remind --thread 1 1h30m "Check again"
./viz watch                                 # every change, as JSON
```

## Bots

A bot is a thread with a name, a home and one long memory. It can hear you on Discord, talk to other bots, and remind itself
of things.

```toml
default_harness = "claude"

[bots.ava]
harness = "claude"
instructions = "You are Ava. You look after the build."
schedule = [{ name = "morning", cron = "0 9 * * *", prompt = "What broke overnight?" }]

[bots.ava.discord]
token = { file = "/run/secrets/ava" }
users = ["198273645091827364"]       # who it listens to
channels = ["1319482207996870718"]   # and where: both must match. Direct messages need only an allowed user
```

Each bot needs a Discord app of its own, with *Message Content Intent* turned on in the developer portal. To try one without
Discord, run `tools/fake-discord` and set `gateway` and `api` in its config, as `tools/e2e-discord` does.
