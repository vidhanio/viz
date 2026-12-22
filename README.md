# viz

A persistent terminal workspace for coding agents, written in [Blood](https://github.com/anomalyco/blood).

Early in its port from Rust. [PLAN.md](PLAN.md) has the design and what's left.

## Try it

There is no terminal interface yet, only a daemon and commands.

```sh
blood build viz.main -o ./viz
export VIZ_DIR=/tmp/viz-try
./viz serve --name claude -- claude-agent-acp &
./viz new --harness claude "First thread"   # prints the thread's id
./viz send 1 "What is in this directory?"
./viz show 1
./viz watch                                 # every change, as JSON
```
