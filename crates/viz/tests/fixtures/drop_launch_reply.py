"""SSH fixture that drops one successful launch reply, then allows reconnect."""
import json
import os
from pathlib import Path
import select
import socket

dropped = Path(os.environ["VIZ_TEST_DROPPED"])
resume = Path(os.environ["VIZ_TEST_RESUME"])
if dropped.exists() and not resume.exists():
    raise SystemExit(1)

with socket.socket(socket.AF_UNIX) as peer:
    peer.connect(os.environ["VIZ_TEST_PEER_SOCKET"])
    headers = True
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
        if headers:
            boundary = buffer.find(b"\r\n\r\n")
            if boundary < 0:
                continue
            boundary += 4
            os.write(1, buffer[:boundary])
            del buffer[:boundary]
            headers = False
        while len(buffer) >= 2:
            opcode = buffer[0] & 15
            length = buffer[1] & 127
            extended = {126: 2, 127: 8}.get(length, 0)
            start = 2 + extended
            if len(buffer) < start:
                break
            if extended:
                length = int.from_bytes(buffer[2:start], "big")
            end = start + length
            if len(buffer) < end:
                break
            if opcode == 1 and not dropped.exists():
                reply = json.loads(buffer[start:end]).get("result")
                if isinstance(reply, dict) and set(reply) == {"thread", "run"}:
                    dropped.write_text(reply["thread"])
                    raise SystemExit(1)
            frame = memoryview(bytes(buffer[:end]))
            while frame:
                frame = frame[os.write(1, frame):]
            del buffer[:end]
