"""Stands in for `ssh -W <socket>`, dropping one successful launch reply, then
allowing reconnect."""
import json
import os
from pathlib import Path
import select
import socket
import sys

dropped = Path(os.environ["VIZ_TEST_DROPPED"])
resume = Path(os.environ["VIZ_TEST_RESUME"])
if dropped.exists() and not resume.exists():
    raise SystemExit(1)

with socket.socket(socket.AF_UNIX) as peer:
    peer.connect(sys.argv[sys.argv.index("-W") + 1])
    buffer = bytearray()
    while True:
        readable, _, _ = select.select([0, peer], [], [])
        if 0 in readable:
            chunk = os.read(0, 65536)
            if not chunk:
                break
            peer.sendall(chunk)
        if peer not in readable:
            continue
        chunk = peer.recv(65536)
        if not chunk:
            break
        buffer.extend(chunk)
        while b"\n" in buffer:
            line, _, rest = buffer.partition(b"\n")
            buffer = bytearray(rest)
            if not dropped.exists():
                try:
                    message = json.loads(line)
                except json.JSONDecodeError:
                    pass
                else:
                    reply = message.get("result")
                    if isinstance(reply, dict) and set(reply) == {"thread", "run"}:
                        dropped.write_text(reply["thread"])
                        raise SystemExit(1)
            os.write(1, line + b"\n")
