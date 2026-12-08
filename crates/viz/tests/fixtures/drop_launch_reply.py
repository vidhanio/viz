"""Stands in for `ssh -W <socket>`, dropping one successful launch reply, then
allowing reconnect."""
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


with socket.socket(socket.AF_UNIX) as peer:
    peer.connect(sys.argv[sys.argv.index("-W") + 1])
    client_buf = bytearray()
    peer_buf = bytearray()
    launch_ids: set[int] = set()
    while True:
        readable, _, _ = select.select([0, peer], [], [])
        if 0 in readable:
            chunk = os.read(0, 65536)
            if not chunk:
                break
            client_buf.extend(chunk)
            for frame in drain_frames(client_buf):
                req_id = decode_request_id_if_launch(frame)
                if req_id is not None:
                    launch_ids.add(req_id)
                peer.sendall(struct.pack(">I", len(frame)) + frame)
        if peer not in readable:
            continue
        chunk = peer.recv(65536)
        if not chunk:
            break
        peer_buf.extend(chunk)
        for frame in drain_frames(peer_buf):
            if not dropped.exists():
                for req_id in list(launch_ids):
                    thread_id = decode_launched_thread(frame, req_id)
                    if thread_id is not None:
                        dropped.write_text(thread_id)
                        raise SystemExit(1)
            os.write(1, struct.pack(">I", len(frame)) + frame)
