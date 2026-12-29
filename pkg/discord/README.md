# discord

A Blood library for message bots on Discord v10. The gateway delivers ready,
resumed and message events. The REST client posts messages and replies, adds
reactions, reads history oldest first, looks up a channel and starts typing.

## Answer a direct message

This bot answers a person's `ping` with a reply. The caller supplies the token
and sets `stop` to shut down. A fatal close returns a reason you can print.

```blood
fn listen(token: std.Redacted<str>, stop: std.sync.Atomic<bool>) -> discord.Stopped
    needs { std.sys.Net, std.sys.Poll, std.sys.Clock, std.sys.Random, std.sys.TlsRoots, std.sys.Dns, std.Log }
    fails { discord.TooLong }
{
    let pong = discord.Content.from_str("pong")?
    let intents = discord.Intents { direct_messages: true }
    provide { discord.Client.Live(token, discord.API) } {
        discord.run(token, intents, stop) { event =>
            let .MessageCreate(m) = event else { return }
            if m.author.bot || m.content != "ping" { return }
            if (try discord.Client.create_message(m.channel_id, pong, .Some(m.id), [])) is .Err(err) {
                std.Log.warn("reply failed: $err")
            }
        }
    }
}
```

The callback runs on the gateway loop. For a busy bot, queue the work for a
worker so a rate limit cannot delay heartbeats. The client is shareable across
tasks. Its live layer waits out rate limits and tries network and server errors
up to three times. A refusal carries the HTTP status and any Discord code and
message. For offline tests, `Client.Memory(routes)` takes a `Vec<http.StubRoute>`
with paths starting at `/channels` and returns the first matching reply without
sleeping or retrying.

IDs are distinct types that read decimal strings from JSON or the command line.
`Emoji.parse` accepts a single grapheme or `name:id`. Discord decides which
emoji the bot can use. `Content.from_str` checks the 2000-character limit.
`split_message` breaks longer text into outgoing messages, skips blank chunks
and closes and reopens code fences across cuts.

For a custom transport, feed frames, monotonic time and close codes to
`Session.receive`, `tick` and `closed`. Send the frames from `take_output`
and wake at `next_deadline`. Keep the session across reconnects so it can resume.
