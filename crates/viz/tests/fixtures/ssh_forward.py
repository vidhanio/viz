"""Stands in for `ssh -W <socket> -- <destination>`: relays stdin and stdout to
the Unix socket named by `-W`, as sshd's stream-local forwarding does."""
import os
import socket
import sys
import threading

arguments = sys.argv[1:]
path = arguments[arguments.index("-W") + 1]
if len(arguments) < 2 or arguments[-2] != "--":
    raise SystemExit("expected `-- <destination>` last")

with socket.socket(socket.AF_UNIX) as server:
    try:
        server.connect(path)
    except OSError as error:
        print(f"channel 0: open failed: connect failed: {error}", file=sys.stderr)
        print("stdio forwarding failed", file=sys.stderr)
        raise SystemExit(255)

    def forward_input():
        while chunk := os.read(0, 65536):
            server.sendall(chunk)
        server.shutdown(socket.SHUT_WR)

    threading.Thread(target=forward_input, daemon=True).start()
    while chunk := server.recv(65536):
        sys.stdout.buffer.write(chunk)
        sys.stdout.buffer.flush()
