"""Stands in for `ssh -W <socket>` carrying a peer link, dropping the link
with one successful launch reply, then allowing reconnect."""
import os
from pathlib import Path
import select
import socket
import struct
import sys
import uuid

dropped = Path(os.environ["VIZ_TEST_DROPPED"])
resume = Path(os.environ["VIZ_TEST_RESUME"])
if dropped.exists() and not resume.exists():
    raise SystemExit(1)


def read_varint(data: bytes, offset: int) -> tuple[int, int]:
    value = 0
    shift = 0
    while True:
        byte = data[offset]
        offset += 1
        value |= (byte & 0x7F) << shift
        if not (byte & 0x80):
            return value, offset
        shift += 7


def decode_request_id_if_launch(frame: bytes) -> int | None:
    try:
        req_id, off = read_varint(frame, 0)
        method_len, off = read_varint(frame, off)
        method = frame[off : off + method_len].decode("utf-8")
        if method == "thread.launch":
            return req_id
    except (IndexError, UnicodeDecodeError):
        pass
    return None


def decode_launched_thread(frame: bytes, expected_id: int) -> str | None:
    try:
        # ServerFrame::Response = variant 0
        tag, off = read_varint(frame, 0)
        if tag != 0:
            return None
        resp_id, off = read_varint(frame, off)
        if resp_id != expected_id:
            return None
        # Result::Ok = variant 0
        res_tag, off = read_varint(frame, off)
        if res_tag != 0:
            return None
        payload_len, off = read_varint(frame, off)
        payload = frame[off : off + payload_len]
        # Launched { thread: ThreadId([u8; 16]), run: Option<RunId> }
        if len(payload) < 16:
            return None
        return f"thr_{uuid.UUID(bytes=bytes(payload[:16]))}"
    except (IndexError, ValueError):
        return None


def drain_frames(buf: bytearray) -> list[bytes]:
    frames = []
    while len(buf) >= 4:
        length = struct.unpack(">I", buf[:4])[0]
        if len(buf) < 4 + length:
            break
        frames.append(bytes(buf[4 : 4 + length]))
        del buf[: 4 + length]
    return frames


class Direction:
    """One direction of the link: its first frame is the plain handshake,
    then each frame is `[tag u8][session u32][data]`, where data frames carry
    a session's own length-prefixed frames, reassembled per session here."""

    DATA = 1

    def __init__(self):
        self.buf = bytearray()
        self.handshaken = False
        self.sessions: dict[int, bytearray] = {}

    def frames(self, chunk: bytes):
        """Yields each link frame read, raw, with the session frames it
        completes."""
        self.buf.extend(chunk)
        for frame in drain_frames(self.buf):
            if not self.handshaken:
                self.handshaken = True
                yield frame, []
                continue
            inner = []
            if frame and frame[0] == self.DATA:
                session = struct.unpack(">I", frame[1:5])[0]
                stream = self.sessions.setdefault(session, bytearray())
                stream.extend(frame[5:])
                inner = [(session, message) for message in drain_frames(stream)]
            yield frame, inner


with socket.socket(socket.AF_UNIX) as peer:
    peer.connect(sys.argv[sys.argv.index("-W") + 1])
    outgoing = Direction()
    incoming = Direction()
    launch_ids: set[tuple[int, int]] = set()
    while True:
        readable, _, _ = select.select([0, peer], [], [])
        if 0 in readable:
            chunk = os.read(0, 65536)
            if not chunk:
                break
            for frame, messages in outgoing.frames(chunk):
                for session, message in messages:
                    req_id = decode_request_id_if_launch(message)
                    if req_id is not None:
                        launch_ids.add((session, req_id))
                peer.sendall(struct.pack(">I", len(frame)) + frame)
        if peer not in readable:
            continue
        chunk = peer.recv(65536)
        if not chunk:
            break
        for frame, messages in incoming.frames(chunk):
            if not dropped.exists():
                for session, message in messages:
                    for launched_session, req_id in list(launch_ids):
                        if session != launched_session:
                            continue
                        thread_id = decode_launched_thread(message, req_id)
                        if thread_id is not None:
                            dropped.write_text(thread_id)
                            raise SystemExit(1)
            os.write(1, struct.pack(">I", len(frame)) + frame)
