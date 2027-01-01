# discord

A standalone, pure (`caps: []`), zero-FFI Discord v10 Bot SDK core and deterministic
Gateway + REST test double in Blood.

This package owns no sockets, threads, or ambient clocks. Callers supply explicit monotonic
timestamps (`now_ns: u64`), randomness (`rand_u64: u64`), and their own HTTP/WebSocket
transport, while `pkg/discord` handles typed Discord v10 protocol rules, redaction,
formatting, rate-limit buckets (`ratelimit`), and deterministic testing.

## Modules

- `ids.blood` — Typed snowflake newtypes (`Snowflake`, `UserId`, `ChannelId`, `GuildId`,
  `MessageId`, `AttachmentId`) and `BotToken` wrapping `std.Redacted<str>`.
- `model.blood` — Discord v10 models (`User`, `Attachment`, `Reaction`, `Message`,
  `GatewayEvent`, `Ready`, `Intents`, `SendRequest`, `EditRequest`, `FileUpload`,
  `ReadHistoryRequest`, `Error`).
- `format.blood` — UTF-8/code-fence-aware 2,000-char chunking (`split_message`), mention
  and untrusted-quote sanitization, RFC 3986 emoji encoding (`std.url`), and file/MIME
  validation (`std.mime`).
- `buckets.blood` — Route-keyed REST rate-limit bucket manager (`BucketManager`) backed by
  `ratelimit`, clamping zero/negative `Retry-After` delays (`>= 250 ms`) with bounded retries.
- `rest.blood` — Sans-I/O Discord v10 REST request builders (`std.url`) and response decoders.
- `gateway.blood` — Sans-I/O Gateway v10 state machine (`GatewaySession`: Hello, Identify,
  Heartbeat/ACK, zombie detection, monotonic sequence tracking, Resume, op 7, op 9, bounded backoff).
- `double.blood` — Deterministic local Gateway + REST test double (`LocalDiscord`) with
  fault injection and replayable event scripts.

## Example: Gateway Handshake, Heartbeat & Reply

This [executable example](readme_tests.blood) drives `GatewaySession`, `BucketManager`,
and REST builders end-to-end against `LocalDiscord` with zero network I/O:

```blood
test "readme: gateway handshake and reply via local double" {
    let token = discord.BotToken.parse("bot-secret-token")?
    let bot_id = discord.UserId.new(100)
    let alice = discord.UserId.new(200)
    let chan = discord.ChannelId.new(300)

    let server = discord.LocalDiscord.new()
    server.add_bot(bot_id, "helper", token)
    server.add_user(alice, "alice", .Some("Alice"))
    server.add_channel(chan, "general")

    let gw = discord.GatewaySession.new(token, discord.Intents.default_bot())
    let hello = server.connect_gateway(40_000)
    assert(gw.receive(hello, 0, 250)?.is_none())

    let identify = gw.take_output()[0].clone()
    let ready_frame = server.handle_gateway_frame(identify).frames[0].clone()
    assert(gw.receive(ready_frame, 1_000, 1)? is .Some(.Ready(_)))

    let incoming_id = server.script_message(alice, chan, "hello <@100>")?
    let dispatch = server.drain_gateway_frames()[0].clone()
    let .Some(.MessageCreate(msg)) = gw.receive(dispatch, 2_000, 2)? else { assert false; return }
    assert(msg.is_for(bot_id))

    let buckets = discord.BucketManager.new(std.hash.SipKey.from_bytes([1u8; 16]))
    let req = discord.build_send_message(
        discord.API_BASE,
        token,
        discord.SendRequest { channel_id: chan, content: "hi Alice!", reply_to: .Some(incoming_id) },
    )?
    let permit = buckets.acquire(req.route, 2_000)?
    let resp = server.execute_rest(req)
    buckets.complete(move permit, resp.rate_limit_headers(), 2_000)
    let sent = discord.decode_message_response(resp)?
    assert(sent.content == "hi Alice!")
}
```

## Example: Safe Formatting & Rate-Limit Recovery

Also tested in [readme_tests.blood](readme_tests.blood):

```blood
test "readme: safe chunking and 429 zero-delay clamp" {
    let body = "```blood\n${std.text.repeat("a", 2100)}\n```"
    let chunks = discord.split_message(body)
    assert(chunks.len() == 2)
    for c in chunks {
        assert(std.text.char_count(c) <= discord.MAX_MESSAGE_CHARS)
    }

    let buckets = discord.BucketManager.new(std.hash.SipKey.from_bytes([2u8; 16]))
    let route = discord.RouteKey.CreateMessage(discord.ChannelId.new(300))
    let permit = buckets.acquire(route, 1_000_000_000)?
    let retry = buckets.rate_limited(move permit, 0, .User, 0, 1_000_000_000)
    assert(retry == .RetryAfter { wait_ns: discord.MIN_RETRY_DELAY_NS, next_attempt: 1, global: false })
}
```

## Guarantees & Limits

- **Token redaction:** `BotToken`, `RestRequest`, `GatewaySession`, and `Error` never expose
  raw credentials in `Show` output.
- **No 0 ns retry spin:** Zero, negative, or non-finite `Retry-After` values always clamp
  to `>= MIN_RETRY_DELAY_NS` (250 ms) and stop at `max_retries`.
- **Bounds:** 2,000-char messages, 10 files / 25 MiB per upload, 4 MiB Gateway frames,
  32 MiB REST bodies, and 1..=100 messages per history page.
