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
