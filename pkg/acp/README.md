# acp

A Blood client for one ACP session on a bidirectional JSON-RPC stream. This library
uses the pure `jsonrpc` package and has no host capabilities. The caller owns the
transport, timeouts and child lifetime. Each returned frame is a JSON document.
Write a newline after it and pass each complete incoming line to `receive`.

This [executable example](client_tests.blood) holds a prompt open until cancellation.

```blood
test "cancel a streaming prompt" {
    let c = acp.Client.new()
    let agent = acp.Script.new()
    assert(c.receive(agent.reply(c.initialize(.V1)?)?[0])? is .Ready(_))
    assert(c.receive(agent.reply(c.open("/")?)?[0])? is .Opened(_))
    let prompt = c.prompt("hold")?
    assert(c.receive(agent.reply(prompt.frame)?[0])? == .Text("started"))
    assert(c.receive(agent.reply(c.cancel(prompt.id)?)?[0])? == .Ended(.Cancelled))
}
```

- `initialize(.V2)` offers v2 and accepts v1. Check the negotiated `Capabilities`
  in `Ready`. Pass an optional `SessionId` to `open` to load or resume when supported.
  Missing or unresumable sessions (`-32002`, or session-specific `-32602`) fail
  with `Error.SessionLost` and leave the client `Ready` so a fresh `open` can retry.
- `prompt` returns a `Call` with a request ID. Only one prompt can be outstanding.
  V1 ends with a stop reason. V2 reports `Inserted` first and ends on idle.
  Cancellation targets the current call and waits for a terminal event.
- `Script.reply` returns at most four ordered frames. `session/new` advertises
  sample `model` and `thought_level` `configOptions`; missing session IDs on
  `session/load` or `session/resume` return `-32002`. The prompt `hold` streams
  `started` and waits. Other prompts stream `started`, a space and the prompt, then finish.
- `Asked` distinguishes permission, form and extension requests. Use `decline` to
  return a method error. Approval, form submission and vendor methods are outside
  this first subset. Unknown notifications and updates preserve their payload.
- Limits are 4,194,304 bytes (4 MiB) per frame, 2,097,152 (2 MiB) per prompt, 4,096 per absolute working
  directory and 512 per session ID. No retry or reconnect queue is maintained.
  On transport failure call `disconnect` and use a new client for a new stream.
  Errors omit payloads. Treat raw frames, IDs and event bodies as private.
