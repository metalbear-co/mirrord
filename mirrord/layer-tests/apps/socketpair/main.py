"""
Validate Python's socketpair and non-blocking loopback connects on Windows under mirrord.
"""

import ctypes
import errno
import select
import socket
import struct


def nonblocking_connect():
    with (
        socket.create_server(("127.0.0.1", 0)) as listener,
        socket.socket() as client,
    ):
        client.setblocking(False)
        # The app must know that the connect is pending. If it sets an option before the socket is
        # connected, Windows can fail with `WSAEINVAL`.
        assert client.connect_ex(listener.getsockname()) == errno.WSAEWOULDBLOCK  # ty: ignore[missing-attribute]
        _, writable, _ = select.select([], [client], [], 10)
        assert writable == [client]
        client.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)


def wsa_connect_error(handle, address):
    """Call `WSAConnect` directly, Python itself uses `connect`. Returns the `WSAGetLastError`."""
    ws2_32 = ctypes.WinDLL("ws2_32", use_last_error=True)  # ty: ignore[missing-attribute]
    ip, port = address
    name = struct.pack("=H", socket.AF_INET) + struct.pack("!H4s8x", port, socket.inet_aton(ip))
    result = ws2_32.WSAConnect(ctypes.c_size_t(handle), name, len(name), None, None, None, None)
    assert result == -1
    return ctypes.get_last_error()  # ty: ignore[missing-attribute]


def wsa_connect():
    with (
        socket.create_server(("127.0.0.1", 0)) as listener,
        socket.socket() as client,
    ):
        client.setblocking(False)
        # mirrord manages the listener, and connects to it locally.
        error = wsa_connect_error(client.fileno(), listener.getsockname())
        assert error == errno.WSAEWOULDBLOCK, error  # ty: ignore[missing-attribute]
        _, writable, _ = select.select([], [client], [], 10)
        assert writable == [client]

        # mirrord cannot manage something that is not a socket, and calls the original function.
        error = wsa_connect_error(0, listener.getsockname())
        assert error == errno.WSAENOTSOCK, error  # ty: ignore[missing-attribute]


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
    wsa_connect()
