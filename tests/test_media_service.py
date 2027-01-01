"""Use the loopback receiver to replace a view in the middle of a raw frame."""
import array
import os
import socket
import subprocess
import sys


def attach(control):
    local, remote = socket.socketpair()
    local.settimeout(6)
    with remote:
        control.sendmsg([b"V"], [(socket.SOL_SOCKET, socket.SCM_RIGHTS, array.array("i", [remote.fileno()]))])
    return local


def frame(view, complete):
    header = view.recv(4, socket.MSG_WAITALL)
    assert len(header) == 4 and int.from_bytes(header, "little") == 1920 | (1 << 31) | (1 << 17), header
    size = 1920 * 1080 * 4 if complete else 1234
    while size:
        data = view.recv(min(65536, size))
        assert data
        size -= len(data)


parent, child = socket.socketpair(type=socket.SOCK_SEQPACKET)
env = dict(os.environ, ALLPLAY_MIC="off", ALLPLAY_RENDER="software", ALLPLAY_RAW_TIMING="1")
with parent, child, subprocess.Popen([sys.argv[1], "--service"], env=env, stdin=child,
                                     stdout=subprocess.DEVNULL) as rx:
    child.close()
    try:
        with attach(parent) as first:
            frame(first, False)
            first.sendall(b"down 123")
        with attach(parent) as second:
            second.sendall(b"layout 1180 0\n")
            frame(second, True)
            # Force a redraw in the opposite direction on this same stream.
            second.sendall(b"viewport 1180 1020\n")
            frame(second, True)
            with attach(parent) as third:
                frame(third, False)
        assert rx.poll() is None
        parent.close()
        assert rx.wait(timeout=6) == 0
    finally:
        if rx.poll() is None:
            rx.kill()
