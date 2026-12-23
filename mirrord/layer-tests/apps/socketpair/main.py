"""
Validate Python's socketpair and non-blocking loopback connects on Windows under mirrord.
"""

import errno
import select
import socket


def nonblocking_connect():
    with (
        socket.create_server(("127.0.0.1", 0)) as listener,
        socket.socket() as client,
    ):
        client.setblocking(False)
        # The app must know that the connect is pending. If it sets an option before the socket is
        # connected, Windows can fail with `WSAEINVAL`.
        assert client.connect_ex(listener.getsockname()) == errno.WSAEWOULDBLOCK
        _, writable, _ = select.select([], [client], [], 10)
        assert writable == [client]
        client.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)


def socketpair():
    a, b = socket.socketpair()
    try:
        payload = b"ping"
        a.sendall(payload)
        data = b.recv(len(payload))
        assert data == payload
    finally:
        a.close()
        b.close()


if __name__ == "__main__":
    socketpair()
    nonblocking_connect()
