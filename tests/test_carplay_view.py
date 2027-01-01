"""Run on a fresh Xvfb display with xdotool and libXcomposite installed.

xvfb-run -a -s '-screen 0 1920x1200x24' python3 test_carplay_view.py ./carplay-view
Append ./carplay-demo to test interactive feeds and the QEMU layout protocol.
"""
import ctypes as c
import fcntl
import os
import select
import shutil
import socket
import subprocess as sp
import sys
import tempfile
import time
from contextlib import ExitStack, contextmanager
from pathlib import Path


def wait_for(check):
    deadline = time.monotonic() + 5
    while time.monotonic() < deadline:
        result = check()
        if result:
            return result
        time.sleep(0.02)
    raise TimeoutError(f"X11 condition timed out at line {check.__code__.co_firstlineno}")


def find_window(name="CarPlayView"):
    search = sp.run(["xdotool", "search", "--onlyvisible", "--name", f"^{name}$"],
                    stdout=sp.PIPE, timeout=3)
    if search.returncode == 1:
        return None
    search.check_returncode()
    return int(search.stdout)


def geometry(win):
    data = sp.check_output(["xdotool", "getwindowgeometry", "--shell", str(win)], timeout=3)
    return {key: int(value) for key, value in (s.split("=") for s in data.decode().splitlines())}


@contextmanager
def viewer(*options, raw="1280x720", name="CarPlayView", env=None):
    if find_window(name):
        raise RuntimeError("Use a fresh Xvfb display")
    with sp.Popen([sys.argv[1], "--raw", raw, *options], bufsize=0, env=env,
                  stdin=sp.PIPE, stdout=sp.PIPE) as process:
        try:
            yield process, wait_for(lambda: find_window(name))
        finally:
            if process.poll() is None:
                process.kill()


def pixel(drawable, x, y):
    # Xvfb depth 24, ZPixmap. Read only one pixel across the X connection.
    image = c.c_void_p(x11.XGetImage(display, drawable, x, y, 1, 1, c.c_ulong(-1), 2))
    assert image
    value = x11.XGetPixel(image, 0, 0)
    x11.XDestroyImage(image)
    return value


def frame(process, drawable):
    data = b"\x33\x22\x11\x00" * (1280 * 720)
    assert process.stdin.write(data[:17]) == 17
    assert process.stdin.write(data[17:]) == len(data) - 17
    wait_for(lambda: pixel(drawable, 590, 490) == 0x112233)
    assert pixel(drawable, 590, 100) == 0


def next_event(process, timeout=3):
    # The park-video channel shares stdout with layout and touch events.
    # Consume its periodic surface notifications without extending the deadline.
    deadline = time.monotonic() + timeout
    while select.select([process.stdout], [], [], max(0, deadline - time.monotonic()))[0]:
        line = process.stdout.readline().strip()
        assert line, "unexpected viewer EOF"
        if not line.startswith(b"parkview "):
            return line
        _, window, pixmap = line.split()
        assert window.isdigit() and pixmap.isdigit() and bool(int(window)) == bool(int(pixmap))
    return None


def expect(process, *events):
    for expected in events:
        actual = next_event(process)
        assert actual is not None, expected
        assert actual.decode() == expected, (actual, expected)


class ClientMessage(c.Structure):
    _fields_ = [("type", c.c_int), ("serial", c.c_ulong), ("sent", c.c_int),
                ("display", c.c_void_p), ("window", c.c_ulong), ("atom", c.c_ulong),
                ("format", c.c_int), ("data", c.c_long * 5)]


class Button(c.Structure):
    _fields_ = ClientMessage._fields_[:5] + [
        ("root", c.c_ulong), ("subwindow", c.c_ulong), ("time", c.c_ulong),
        ("x", c.c_int), ("y", c.c_int), ("x_root", c.c_int), ("y_root", c.c_int),
        ("state", c.c_uint), ("button", c.c_uint), ("same_screen", c.c_int)]


class XEvent(c.Union):
    _fields_ = [("message", ClientMessage), ("button", Button), ("pad", c.c_long * 24)]


def host_message(window, name, values):
    atom = x11.XInternAtom(display, name, False)
    event = XEvent(ClientMessage(33, 0, True, display, window, atom, 32, values))
    assert x11.XSendEvent(display, window, False, 0, c.byref(event))
    x11.XFlush(display)


def host_touch(window, phase, x, y):
    host_message(window, b"_CARPLAY_VIEW_TOUCH", (phase, x, y, 590, 490))


def root_pointer(window, kind, x, y, window_x):
    # Like ExternalInteractiveView, supply both X root and translated coordinates.
    event = XEvent(button=Button(type=kind, display=display, window=window,
                                 root=x11.XDefaultRootWindow(display), button=1,
                                 state=256 if kind == 6 else 0,  # Button1Mask on motion
                                 x=x-window_x, y=y, x_root=x, y_root=y, same_screen=1))
    assert x11.XSendEvent(display, window, False, 0, c.byref(event))
    x11.XFlush(display)


def root_click(window, x, y, window_x):
    for kind in (4, 5):
        root_pointer(window, kind, x, y, window_x)


def check_overlay_updates(win, left, source, rgb):
    # A final screenshot cannot detect a video-only frame between two draws.
    # Observe every write to the redirected window, as QtCar can do.
    try:
        damage = c.CDLL("libXdamage.so.1")
    except OSError:
        print("SKIP: install libxdamage1 to check intermediate window updates")
        return
    base, error, major, minor = (c.c_int() for _ in range(4))
    assert damage.XDamageQueryExtension(display, c.byref(base), c.byref(error))
    assert damage.XDamageQueryVersion(display, c.byref(major), c.byref(minor))

    def updates():
        event = XEvent()
        count = 0
        x11.XSync(display, False)
        while x11.XCheckTypedEvent(display, base.value, c.byref(event)):
            count += 1
        return count

    # Switch from letterboxed raw video to a direct split frame, then turn
    # on the HUD. This keeps the timing source stable during measurement.
    host_message(win, b"_ALLPLAY_FRAME_V1", (source, 0, 1, 0, 0))
    wait_for(lambda: rgb(40, 721) == rgb(60, 824) == 0xFFFFFF)
    root_click(win, 55, 824, left)
    wait_for(lambda: rgb(1030, 124) == 0xC7C9CD)
    root_click(win, 1030, 106, left)
    wait_for(lambda: rgb(1030, 124) == 0x21B667)
    root_click(win, 86, 106, left)
    wait_for(lambda: rgb(590, 510) == 0x664422 and rgb(1028, 48) < 0x664422)
    assert rgb(1028, 160) == 0x664422  # No codec row yet.
    watch = damage.XDamageCreate(display, win, 0)  # XDamageReportRawRectangles
    try:
        updates()  # Discard the initial damage for the existing contents.
        host_message(win, b"_ALLPLAY_FRAME_V1", (source, 1, 1, 1 << 12, 0))
        wait_for(lambda: rgb(1028, 160) < 0x664422)
        assert rgb(40, 721) == rgb(60, 824) == 0xFFFFFF
        count = updates()
        assert count == 1, f"video with controls triggered {count} window updates"
        # The producer can reuse its pixmap before the next frame notification.
        # A timer must use the clean crop, even at a transparent HUD corner.
        assert pixel(source, 1028, 160) == 0x664422
        x11.XCreateGC.restype = c.c_void_p
        gc = c.c_void_p(x11.XCreateGC(display, source, 0, None))
        x11.XSetForeground(display, gc, 0xFF0000)
        x11.XFillRectangle(display, source, gc, 894, 14, 272, 164)
        x11.XFreeGC(display, gc)
        x11.XSync(display, False)
        count = wait_for(updates)
        assert count == 1, f"idle HUD refresh triggered {count} window updates"
        assert rgb(894, 14) == 0x664422 and rgb(1028, 160) < 0x664422
        assert pixel(source, 1028, 160) == 0xFF0000
    finally:
        damage.XDamageDestroy(display, watch)
        x11.XSync(display, False)  # Destroy the watch before the viewer exits.
    print("OK: single window update for a video frame with controls and for an idle HUD refresh")


def check_paired_devices(win, pixmap, left, offset, daemon, tmp, publish_switches):
    # The real viewer reads atomic snapshots and talks to a private socket.
    # A bond is identified by both the controller and the phone.
    adapter = "02:00:00:AB:CD:01"
    connected, blocked, iap, connecting, active, removing, remove_failed = 1, 2, 4, 8, 16, 32, 128
    first, second, third, last = [f"02_00_00_00_00_{i:02X}" for i in range(10, 14)]
    rows = [(first, iap, "Alice"), (second, iap | connected, "小明的 iPhone"),
            (third, iap | blocked, "Chris"), (last, iap, "Alice")]

    def snapshot(filename, owner, items, ready=True):
        path = Path(tmp, filename + ".next")
        path.write_text(f"v2 {owner} {int(ready)} {len(items)}\n" +
                        "".join(f"{key} {flags} {name}\n" for key, flags, name in items))
        path.replace(Path(tmp, filename))

    def publish(ready=True):
        snapshot("devices", adapter, rows, ready)

    def click(x, y):
        root_click(win, x, y + offset, left)

    def color(x, y):
        return pixel(pixmap, x, y + offset)

    devices_y, list_top, row_height = 468, 518, 88
    previous_x, next_x, pair_x = 676, 852, 1016
    first_y, second_y, third_y = (list_top + row_height // 2 + i * row_height for i in range(3))

    def status_dot(center_y):
        return color(193, center_y + 21)

    def advanced_title_y(visible=3):
        # The empty paired-device card also occupies all three rows.
        return list_top + visible * row_height + 32

    def advanced_y(visible=3):
        return advanced_title_y(visible) + 32 + 40

    def advanced_track(visible=3):
        return color(1030, advanced_y(visible) + 18)

    def name_pixels():
        # Sample just the first name, independent of the installed font.
        image = c.c_void_p(x11.XGetImage(display, pixmap, 188, first_y - 37 + offset,
                                          300, 34, c.c_ulong(-1), 2))
        assert image
        try:
            return tuple(x11.XGetPixel(image, x, y)
                         for y in range(0, 34, 3) for x in range(0, 300, 3))
        finally:
            x11.XDestroyImage(image)

    # Older daemons cannot report this setting. The row must not imply
    # "off" or send commands when the state is unknown.
    assert advanced_track() == 0xFFFFFF  # v1
    click(1030, advanced_y())
    publish_switches("0 0 0", "12 2 2")  # v2
    wait_for(lambda: color(1030, 250) == 0xC7C9CD)
    assert advanced_track() == 0xFFFFFF
    click(1030, advanced_y())
    publish_switches("1 0 0", "12 2 2", va_block=0)
    wait_for(lambda: advanced_track() == 0xC7C9CD)
    assert not select.select([daemon], [], [], 0)[0]

    # Only confirmed state changes the track. Repeated taps while the
    # first request is pending must not queue a second command.
    click(1030, advanced_y())
    assert daemon.recv(64) == b"va-block on\n"
    click(1030, advanced_y())
    publish_switches("1 1 0", "12 2 2", va_block=0)
    wait_for(lambda: color(1030, 364) == 0x21B667)
    assert advanced_track() == 0xC7C9CD
    assert not select.select([daemon], [], [], 0)[0]
    publish_switches("1 1 0", "12 2 2", va_block=1)
    wait_for(lambda: advanced_track() == 0x21B667)
    click(1030, advanced_y())
    assert daemon.recv(64) == b"va-block off\n"
    publish_switches("1 0 0", "12 2 2", va_block=0)
    wait_for(lambda: advanced_track() == 0xC7C9CD)
    # A state change under the finger must not invert the new value.
    root_pointer(win, 4, 1030, advanced_y() + offset, left)
    x11.XSync(display, False)
    publish_switches("1 0 0", "12 2 2", va_block=1)
    wait_for(lambda: advanced_track() == 0x21B667)
    root_pointer(win, 5, 1030, advanced_y() + offset, left)
    publish_switches("1 0 0", "12 2 2", va_block=-1)
    wait_for(lambda: advanced_track() == 0xFFFFFF)
    click(1030, advanced_y())
    publish_switches("1 0 0", "12 2 2", va_block=1)
    wait_for(lambda: advanced_track() == 0x21B667)
    assert not select.select([daemon], [], [], 0)[0]
    print("OK: advanced switch, legacy and unknown states, pending taps and external changes")

    publish()
    wait_for(lambda: status_dot(first_y) == 0x96999E)
    assert status_dot(second_y) == 0x4D796D and status_dot(third_y) == 0xD64545
    alice = name_pixels()
    assert len(set(alice)) > 1
    # The hotspot is off. The blocked phone stays unavailable after it is on.
    click(800, first_y)
    publish_switches("1 1 0", "12 2 2", va_block=1)
    wait_for(lambda: color(740, first_y) == 0xE5F5EB)
    click(800, third_y)
    rows[0] = (first, iap, "家里的 iPhone" * 10)  # UTF-8 truncation must leave buttons usable.
    publish()
    wait_for(lambda: name_pixels() != alice)
    assert not select.select([daemon], [], [], 0)[0]

    # The first phone disappears between press and release. Don't connect
    # the new occupant of its row, even when that phone is also eligible.
    root_pointer(win, 4, 800, first_y + offset, left)
    x11.XSync(display, False)
    original = rows.pop(0)
    publish()
    wait_for(lambda: status_dot(first_y) == 0x4D796D)
    root_pointer(win, 5, 800, first_y + offset, left)
    click(1000, first_y)
    wait_for(lambda: color(640, 570) == 0xC83535)
    assert not select.select([daemon], [], [], 0)[0]
    click(1030, 66)  # Confirmation also blocks the display switch behind it.
    click(1030, advanced_y())
    click(420, 570)  # Back out of the confirmation.
    wait_for(lambda: status_dot(first_y) == 0x4D796D)
    assert color(1030, 84) == 0xC7C9CD
    assert not select.select([daemon], [], [], 0)[0]

    rows.insert(0, original)
    publish()
    wait_for(lambda: status_dot(first_y) == 0x96999E)
    # The heading is on its own line above the switch. Tapping either
    # the text or the right edge of that line must not change the setting.
    assert advanced_track() == 0x21B667
    assert color(1030, advanced_title_y()) == 0xF4F5F6
    click(110, advanced_title_y())
    click(1030, advanced_title_y())
    click(next_x, devices_y)
    wait_for(lambda: name_pixels() == alice and advanced_track(1) == 0x21B667)
    # With one paired device both size switches are reachable before scrolling.
    assert color(1030, advanced_y(1) + 160 + 18) == 0xC7C9CD
    click(1030, advanced_y(1) + 240)
    wait_for(lambda: color(1030, advanced_y(1) + 240 + 18) == 0xC7C9CD)
    assert advanced_track(1) == 0x21B667
    assert not select.select([daemon], [], [], 0)[0]
    click(1030, advanced_title_y(1))
    click(800, first_y)
    assert daemon.recv(128) == f"connect {adapter} {last}\n".encode()
    click(1030, advanced_y(1))
    assert daemon.recv(64) == b"va-block off\n"
    publish_switches("1 1 0", "12 2 2", va_block=0)
    wait_for(lambda: advanced_track(1) == 0xC7C9CD)
    rows[-1] = (last, iap | connecting, "Alice")
    publish(False)
    wait_for(lambda: status_dot(first_y) == 0xD58A15)
    rows[-1] = (last, iap | active, "Alice")
    publish(False)
    wait_for(lambda: status_dot(first_y) == 0x18A058)
    click(1000, first_y)  # No removal of a projecting phone.
    rows[-1] = (last, iap, "Alice")
    publish()
    wait_for(lambda: color(740, first_y) == 0xE5F5EB)
    click(1000, first_y)
    wait_for(lambda: color(640, 570) == 0xC83535)
    assert not select.select([daemon], [], [], 0)[0]
    # The phone, row and flags stay identical. A controller change alone
    # must dismiss the confirmation and invalidate the pending release.
    root_pointer(win, 4, 760, 570 + offset, left)
    x11.XSync(display, False)
    adapter = "02:00:00:AB:CD:02"
    publish()
    wait_for(lambda: color(740, first_y) == 0xE5F5EB)
    root_pointer(win, 5, 760, 570 + offset, left)
    click(1000, first_y)
    wait_for(lambda: color(640, 570) == 0xC83535)
    assert not select.select([daemon], [], [], 0)[0]
    click(760, 570)
    assert daemon.recv(128) == f"forget {adapter} {last}\n".encode()
    rows[-1] = (last, iap | removing, "Alice")
    publish(False)
    wait_for(lambda: status_dot(first_y) == 0xD58A15)
    assert color(940, first_y) == 0xEDEEF0
    # A failed removal keeps the phone visible and permits an explicit retry.
    rows[-1] = (last, iap | remove_failed, "Alice")
    publish()
    wait_for(lambda: status_dot(first_y) == 0xD64545)
    click(1000, first_y)
    wait_for(lambda: color(640, 570) == 0xC83535)
    click(760, 570)
    assert daemon.recv(128) == f"forget {adapter} {last}\n".encode()
    rows.pop()
    publish()
    # Removing the only item on the last page returns to a valid first page.
    wait_for(lambda: status_dot(second_y) == 0x4D796D)
    assert advanced_track() == 0xC7C9CD
    click(1030, advanced_y())
    assert daemon.recv(64) == b"va-block on\n"
    publish_switches("1 1 0", "12 2 2", va_block=1)
    wait_for(lambda: advanced_track() == 0x21B667)
    click(1000, first_y)
    wait_for(lambda: color(640, 570) == 0xC83535)
    root_pointer(win, 4, 760, 570 + offset, left)
    x11.XSync(display, False)
    rows.pop(0)
    publish()
    wait_for(lambda: status_dot(first_y) == 0x4D796D)
    assert advanced_track(2) == 0x21B667
    root_pointer(win, 5, 760, 570 + offset, left)  # Don't act on a stale confirmation.
    rows.clear()
    publish()
    wait_for(lambda: color(740, first_y) == 0xFFFFFF)
    assert advanced_track() == 0x21B667
    assert not select.select([daemon], [], [], 0)[0]
    print("OK: paired devices, names, status, hotplug, pagination, connect and confirmed removal")

    # Searching requires an idle, identified controller, but not hotspot or reconnect readiness.
    def pair_color():
        return color(pair_x - 80, devices_y)  # Inside the button, clear of the label.

    def discover():
        wait_for(lambda: pair_color() == 0x117440)
        click(pair_x, devices_y)
        assert daemon.recv(128) == f"discover {adapter}\n".encode()
        wait_for(lambda: pair_color() == 0xEDEEF0)

    pairing = Path(tmp, "pairing")
    found = [(first, 0, "Alice"), (second, 0, "Bob"), (third, blocked, "Chris"), (last, 0, "Alice")]
    snapshot("pairing", adapter, found)
    publish_switches("1 0 0", "12 0 2")
    wait_for(lambda: color(1030, 364) == 0xC7C9CD)
    assert pair_color() == 0xF4F5F6 and color(940, first_y) == 0xFFFFFF
    click(pair_x, devices_y)  # An unknown controller role remains ineligible.
    pairing.unlink()
    publish(False)
    publish_switches("1 0 0", "12 1 2")
    discover()  # Front controller, hotspot off.
    snapshot("pairing", adapter, found)
    wait_for(lambda: color(940, second_y) == 0xE5F5EB)
    click(1000, second_y)
    assert daemon.recv(128) == f"pair {adapter} {second}\n".encode()
    wait_for(lambda: color(940, second_y) == 0xEDEEF0)
    pairing.unlink()
    wait_for(lambda: pair_color() == 0x117440)

    snapshot("pairing", adapter, found)
    rows.append((first, iap | active, "Alice"))
    publish(False)
    publish_switches("1 0 0", "12 2 2", va_block=1)
    wait_for(lambda: status_dot(first_y) == 0x18A058)
    wait_for(lambda: advanced_track(1) == 0x21B667)
    assert pair_color() == 0xF4F5F6
    click(pair_x, devices_y)  # Projecting.
    rows.clear()
    publish(False)
    wait_for(lambda: pair_color() == 0x117440)
    assert color(940, first_y) == 0xFFFFFF  # Ignore unsolicited results.
    pairing.unlink()
    discover()
    assert advanced_track() != 0x21B667
    click(1030, advanced_y())  # Search instructions replace the advanced controls.
    snapshot("pairing", adapter, found)
    wait_for(lambda: color(940, first_y) == 0xE5F5EB)
    assert name_pixels() == alice
    click(800, first_y)   # The connect button doesn't exist in this view.
    click(1000, third_y)  # Blocked.
    root_pointer(win, 4, 1000, first_y + offset, left)
    x11.XSync(display, False)
    snapshot("pairing", adapter, found[1:])
    wait_for(lambda: name_pixels() != alice)
    root_pointer(win, 5, 1000, first_y + offset, left)  # Don't pair the new first row.
    snapshot("pairing", adapter, found)
    wait_for(lambda: name_pixels() == alice)
    click(next_x, devices_y)
    wait_for(lambda: color(940, second_y) == 0xF4F5F6)
    click(previous_x, devices_y)
    wait_for(lambda: color(940, second_y) == 0xE5F5EB)
    click(next_x, devices_y)
    wait_for(lambda: color(940, second_y) == 0xF4F5F6)
    assert advanced_track(1) == 0xF4F5F6
    click(1030, advanced_y(1))  # Search results have no advanced section.
    click(1000, first_y)
    assert daemon.recv(128) == f"pair {adapter} {last}\n".encode()
    wait_for(lambda: color(940, first_y) == 0xEDEEF0)
    click(1000, first_y)  # A second tap before acknowledgment cannot send another request.
    snapshot("pairing", adapter, [(last, connecting, "Alice's phone")], False)
    wait_for(lambda: name_pixels() != alice and status_dot(first_y) == 0xD58A15)
    pairing.unlink()
    wait_for(lambda: pair_color() == 0x117440)
    assert advanced_track() == 0x21B667
    assert not select.select([daemon], [], [], 0)[0]

    discover()
    snapshot("pairing", adapter, found)
    wait_for(lambda: color(940, first_y) == 0xE5F5EB)
    snapshot("pairing", adapter, [], False)
    wait_for(lambda: color(940, first_y) == 0xFFFFFF and pair_color() == 0xEDEEF0)
    click(86, 66)
    assert daemon.recv(128) == f"cancel {adapter}\n".encode()
    pairing.unlink()
    discover()
    snapshot("pairing", adapter, found)
    wait_for(lambda: color(940, first_y) == 0xE5F5EB)
    old_adapter, adapter = adapter, "02:00:00:AB:CD:03"
    publish(False)
    assert daemon.recv(128) == f"cancel {old_adapter}\n".encode()
    discover()
    # A stale result set for another controller must not be shown or actionable.
    snapshot("pairing", adapter, found[1:])
    wait_for(lambda: color(940, first_y) == 0xE5F5EB)
    assert name_pixels() != alice
    click(1030, 246)
    assert daemon.recv(128) == f"cancel {adapter}\n".encode()
    assert daemon.recv(128) == b"bluetooth off\n"
    publish_switches("0 0 0", "12 2 2")
    wait_for(lambda: pair_color() == 0xF4F5F6 and color(940, first_y) == 0xFFFFFF)
    print("OK: front and rear Bluetooth search and pairing, unknown role, stale taps and controller changes")


def check_wireless_labels(pixmap, bluetooth, hotspot, publish, switches, on, off, hotspot_path,
                          request_bluetooth):
    def labels(left=952, width=156, top=16):
        # Capture both rows in one X11 request.
        height = 27
        image = c.c_void_p(x11.XGetImage(display, pixmap, left, bluetooth + top,
                                          width, hotspot - bluetooth + height, c.c_ulong(-1), 2))
        assert image
        try:
            return tuple(tuple(x11.XGetPixel(image, x, dy + y)
                               for y in range(height) for x in range(width))
                         for dy in (0, hotspot - bluetooth))
        finally:
            x11.XDestroyImage(image)

    def ink(pixels):
        # Firmware Cairo uses subpixel antialiasing. Measure the ink over
        # the whole label against white instead of picking one glyph edge.
        r, g, b = (sum(255 - ((p >> shift) & 255) for p in pixels) for shift in (16, 8, 0))
        if r == g == b == 0:
            return "blank"
        if min(g, b) > 3000 and 2 * r < min(g, b) and abs(g - b) < g / 8:
            return "red"
        if g > 3000 and max(r, g, b) - min(r, g, b) < g / 6:
            return "gray"
        return "unexpected"

    def check(details, expected, *, hotspot_on=False, previous=None):
        publish(f"0 {int(hotspot_on)} 0", details)

        def updated():
            rows = labels()
            if previous is not None and rows[0] == previous[0]:
                return None
            if switches() == (off, on if hotspot_on else off) and tuple(map(ink, rows)) == expected:
                return rows

        return wait_for(updated)

    check("-2 0 1", ("red", "red"))
    # Disabled switches still report the detected controller and standby hotspot.
    rear = check("12 2 2", ("gray", "gray"))
    front = check("3 1 2", ("gray", "gray"), previous=rear)
    assert rear[1] == front[1]
    assert check("-2 0 2", ("red", "gray"))[1] == front[1]
    assert check("3 1 1", ("gray", "red"))[0] == front[0]
    check("3 1 3", ("gray", "gray"), hotspot_on=True)

    # Only the locked endpoint changes. The v2 state stays ready throughout.
    def endpoint_pixels():
        return labels(600, 508)[1]

    fallback = endpoint_pixels()
    with ExitStack() as writers:
        def update_endpoint(name, ip, previous):
            stage = hotspot_path.with_suffix(".next")
            stream = writers.enter_context(stage.open("w"))
            stream.write(f"v1 3 {name} {ip} 24\n")
            stream.flush()
            os.fchmod(stream.fileno(), 0o640)
            fcntl.lockf(stream, fcntl.LOCK_EX | fcntl.LOCK_NB)
            stage.replace(hotspot_path)

            def refreshed():
                current = endpoint_pixels()
                if current != previous and current != fallback and ink(current) == "gray":
                    return current

            pixels = wait_for(refreshed)
            assert switches() == (off, on)
            # Leave white margins between the endpoint, left label and card edge.
            assert all(p == 0xFFFFFF for i, p in enumerate(pixels) if i % 508 < 5 or i % 508 >= 503)
            return pixels

        first = update_endpoint("ap7", "172.20.0.1", fallback)
        renamed = update_endpoint("ap8", "172.20.0.1", first)
        changed = update_endpoint("ap8", "172.20.0.11", renamed)
        update_endpoint("ap" + "W" * 13, "192.168.123.254", changed)
    # A stale endpoint cannot outlive the daemon's write lock.
    wait_for(lambda: endpoint_pixels() == fallback)
    check("3 1 4", ("gray", "red"), hotspot_on=True)
    for details in ("-1 0 0", None):
        check("-2 0 1", ("red", "red"))
        publish("0 0 0", details)
        wait_for(lambda: all(ink(row) in ("blank", "gray") for row in labels()))
        assert switches() == (off, off)
    # Startup may already be in progress when the viewer first sees the
    # controller. Its reported switch stays off until enabled or tapped.
    def progress():
        return labels(840, 136, -28)[0]

    unknown = labels()[0]
    publish("0 1 1", "-1 0 3")
    wait_for(lambda: switches() == (off, on) and ink(progress()) == "gray")
    starting = progress()
    assert all(p == 0xFFFFFF for i, p in enumerate(starting) if i % 136 >= 130)
    assert labels()[0] != unknown and ink(labels()[0]) == "gray"
    publish("0 1 1", "12 2 3")
    wait_for(lambda: labels()[0] == rear[0])
    assert progress() == starting
    request_bluetooth(b"on")
    wait_for(lambda: switches() == (on, on))
    publish("1 1 0", "3 1 3")
    wait_for(lambda: labels()[0] == front[0] and ink(progress()) == "blank")

    # Firmware recovery withdraws advertising while the controller restarts.
    # Keep a previously enabled switch on until rootd confirms the outcome.
    publish("0 1 1", "-1 0 3")
    wait_for(lambda: progress() == starting)
    assert switches() == (on, on)
    publish("0 1 1", "12 2 3")
    wait_for(lambda: labels()[0] == rear[0])
    assert switches() == (on, on)
    publish("1 1 0", "12 2 3")
    wait_for(lambda: ink(progress()) == "blank")
    assert switches() == (on, on)

    publish("0 1 1", "-1 0 3")
    wait_for(lambda: progress() == starting)
    publish("0 1 0", "-2 0 3")
    wait_for(lambda: switches() == (off, on) and ink(labels()[0]) == "red")

    # A tap during another recovery still cancels startup.
    publish("1 1 0", "12 2 3")
    wait_for(lambda: switches() == (on, on))
    publish("0 1 1", "12 2 3")
    wait_for(lambda: progress() == starting)
    request_bluetooth(b"off")
    wait_for(lambda: switches() == (off, on))
    switching = progress()
    assert switching != starting and ink(switching) == "gray"
    publish("0 1 1", "3 1 3")
    wait_for(lambda: labels()[0] == front[0])
    assert progress() == switching
    publish("0 1 1", "-2 0 3")
    wait_for(lambda: ink(labels()[0]) == "red")
    publish("0 0 0", "-1 0 0")
    wait_for(lambda: switches() == (off, off) and ink(progress()) == "blank")
    assert labels()[0] == unknown
    print("OK: wireless labels, Bluetooth startup and cancellation, hotspot changes, faults and v1 states")


def check_mfi_warning(pixmap, tmp, offset):
    # The warning fits between the wireless heading and the right margin.
    def warning():
        width, height = 928, 44
        image = c.c_void_p(x11.XGetImage(display, pixmap, 188, 143 + offset - height // 2,
                                         width, height, c.c_ulong(-1), 2))
        assert image
        try:
            red = [(x, y) for y in range(height) for x in range(width)
                   if (p := x11.XGetPixel(image, x, y)) >> 16 > (p & 255) + 70]
            assert all(5 < x < width - 5 and 1 < y < height - 2 for x, y in red)
            return bool(red)
        finally:
            x11.XDestroyImage(image)

    state = Path(tmp, "state")
    assert not warning()
    for missing in (1, 0, 1, None, 1):
        path = Path(tmp, "next")
        path.write_text("v4 0 1 0 12 2 3 0 0\n" if missing is None else
                        f"v5 0 1 0 12 2 3 0 0 {missing}\n")
        path.replace(state)
        wait_for(lambda: warning() == bool(missing))
    state.unlink()
    wait_for(lambda: not warning())
    print("OK: MFi warning only on confirmed missing identity, old and absent snapshots stay quiet")


def check_sim_share(win, pixmap, left, tmp, native):
    # On a 1020px display the standalone page reaches its limit after 40px.
    y = 966 + 40 - (80 if native else 40)
    off, on, white = 0xC7C9CD, 0x21B667, 0xFFFFFF

    def drag(start, end):
        root_pointer(win, 4, 500, start, left)
        root_pointer(win, 6, 500, end, left)
        root_pointer(win, 5, 500, end, left)

    def publish(state, va=0):
        path = Path(tmp, "next")
        path.write_text(f"v3 0 1 0 12 2 3 {va}\n" if state is None else
                        f"v4 0 1 0 12 2 3 {va} {state}\n")
        path.replace(Path(tmp, "state"))

    def track():
        return pixel(pixmap, 1030, y + 18)

    def status():
        return pixel(pixmap, 808, y)

    def tap():
        root_click(win, 1030, y, left)

    def endpoint(index):
        path = Path(tmp, "hotspot.next")
        stream = writers.enter_context(path.open("w"))
        stream.write(f"v1 {index} wlan1 192.168.22.2 24\n")
        stream.flush()
        os.fchmod(stream.fileno(), 0o640)
        fcntl.lockf(stream, fcntl.LOCK_EX | fcntl.LOCK_NB)
        path.replace(Path(tmp, "hotspot"))

    def detail_ink(dx, dy):
        # Sample the values beyond the labels. No real credentials or screenshots.
        image = c.c_void_p(x11.XGetImage(display, pixmap, dx, y + dy - 10, 90, 20, c.c_ulong(-1), 2))
        assert image
        try:
            return any(x11.XGetPixel(image, x, row) < 0x808080
                       for x in range(90) for row in range(20))
        finally:
            x11.XDestroyImage(image)

    with ExitStack() as writers:
        daemon = writers.enter_context(socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM))
        daemon.bind(tmp + "/sock")
        daemon.settimeout(3)
        info = writers.enter_context(socket.socket(socket.AF_UNIX, socket.SOCK_SEQPACKET))
        info.bind(tmp + "/info")
        info.listen()
        info.settimeout(3)
        endpoint(3)
        publish(0)
        drag(700, 620)
        wait_for(lambda: track() == off)
        publish(None)  # A v3 daemon cannot participate in SIM sharing.
        wait_for(lambda: track() == white)
        tap()
        publish(0)
        wait_for(lambda: track() == off)
        assert not select.select([daemon], [], [], 0)[0]
        tap()
        assert daemon.recv(64) == b"sim-share on\n"
        tap()
        publish(0, va=1)
        wait_for(lambda: pixel(pixmap, 1030, y - 80 + 18) == on)
        assert track() == off and not select.select([daemon, info], [], [], 0)[0]
        Path(tmp, "hotspot").unlink()
        publish(1)
        wait_for(lambda: track() == on and status() == 0xD58A15)
        assert not select.select([info], [], [], 0)[0]
        publish(3)
        wait_for(lambda: status() == 0x18A058)
        if native:
            drag(700, 646)
            y -= 54
            wait_for(lambda: status() == 0x18A058)
            endpoint(4)
            packet = ("测试" + "W" * 26).encode() + b"\0" + b"W" * 64 + b"\0"
            with info.accept()[0] as peer:
                peer.sendall(packet)
            wait_for(lambda: detail_ink(510, 51) and detail_ink(820, 82))
            assert not select.select([info], [], [], 0)[0]
            endpoint(5)  # A changed index alone invalidates the previous details.
            with info.accept()[0] as peer:
                wait_for(lambda: not detail_ink(510, 51) and not detail_ink(820, 82))
                peer.sendall(b"\xff" + packet[1:])  # Invalid UTF-8 must never reach Cairo.
            publish(3, va=1)
            wait_for(lambda: pixel(pixmap, 1030, y - 80 + 18) == on)
            assert not detail_ink(510, 51) and not detail_ink(820, 82)
            endpoint(6)
            with info.accept()[0] as peer:
                peer.settimeout(3)
                Path(tmp, "hotspot").unlink()
                assert peer.recv(1) == b""  # Cancel the outstanding request on AP loss.
            endpoint(7)
            with info.accept()[0] as peer:
                peer.sendall(packet)
            wait_for(lambda: detail_ink(510, 51) and detail_ink(820, 82))
            drag(646, 700)
            y += 54
            wait_for(lambda: status() == 0x18A058)
        publish(2)
        wait_for(lambda: status() == 0xD58A15)
        publish(4)
        wait_for(lambda: status() == 0xD64545)
        tap()  # A configuration error must still allow turning sharing off.
        assert daemon.recv(64) == b"sim-share off\n"
        publish(3, va=1)  # Recovery is not an acknowledgment of "off".
        wait_for(lambda: pixel(pixmap, 1030, y - 80 + 18) == on)
        if native:
            assert not detail_ink(510, 51)
        tap()
        publish(0)
        wait_for(lambda: track() == off and status() == white)
        assert not select.select([daemon, info], [], [], 0)[0]
        drag(620, 700)
        wait_for(lambda: pixel(pixmap, 1030, 290) == off and pixel(pixmap, 1030, 404) == on)
    Path(tmp, "sock").unlink()
    print("OK: SIM sharing, old daemon, confirmations, waiting, active and configuration errors")


def check_settings(mode, name, height):
    size = f"1180x{height}"
    offset = (height - 940) // 2
    header, bluetooth, hotspot = 66 + offset, 246 + offset, 360 + offset
    native = mode == "--qtcar-native"
    timed = native and height == 1020
    with tempfile.TemporaryDirectory() as tmp, viewer(
            "--offscreen", "--layout", mode, "--size", size, "--host-rect", size + "+0+0",
            raw="1180x1020", name=name, env=dict(os.environ, ALLPLAY_ROOTD_SOCK=tmp+"/sock",
                                                 ALLPLAY_ROOTD_STATE=tmp+"/state",
                                                 ALLPLAY_ROOTD_HOTSPOT=tmp+"/hotspot",
                                                 ALLPLAY_ROOTD_SIM_INFO=tmp+"/info",
                                                 ALLPLAY_ROOTD_PAIRING=tmp+"/pairing",
                                                 ALLPLAY_RAW_TIMING="1" if timed else "0",
                                                 ALLPLAY_PACING="off",
                                                 ALLPLAY_ROOTD_DEVICES=tmp+"/devices")) as (p, win):
        left = geometry(win)["X"]
        composite.XCompositeRedirectWindow(display, win, 0)
        pixmap = composite.XCompositeNameWindowPixmap(display, win)
        x11.XSync(display, False)

        software, hardware = 1 << 14, 1 << 15
        h264, hevc = 1 << 12, 1 << 13

        def send_frame(rgb, fresh=None, decoder=0, codec=0):
            tag = 1180 | decoder | codec
            if fresh is not None:
                tag |= 1 << 31
            if fresh:
                arrival = time.monotonic_ns() // 1_000_000 - 8
                tag |= (1 << 30) | ((arrival & 0x1fff) << 17)
            data = tag.to_bytes(4, "little") + rgb.to_bytes(4, "little") * (1180 * 1020)
            assert p.stdin.write(data) == len(data)

        def switches():
            # Sample the track below both possible positions of the knob.
            return pixel(pixmap, 1030, bluetooth + 4), pixel(pixmap, 1030, hotspot + 4)

        def stats_track():
            return pixel(pixmap, 1030, header + 18)

        hud_height = 164

        def hud_pixels(drawable=pixmap):
            # Snapshot the whole panel, including both optional rows.
            image = c.c_void_p(x11.XGetImage(display, drawable, 894, 14, 272, hud_height, c.c_ulong(-1), 2))
            assert image
            try:
                return tuple(tuple(x11.XGetPixel(image, x, y) for y in range(hud_height)) for x in range(272))
            finally:
                x11.XDestroyImage(image)

        def labels(pixels):
            return tuple(col[:35] for col in pixels)

        def decoder_row(pixels):
            return tuple(col[105:127] for col in pixels[16:256])

        def codec_row(pixels):
            return tuple(col[135:157] for col in pixels[16:256])

        def wait_hud(check):
            def snapshot():
                pixels = hud_pixels()
                return pixels if check(pixels) else None
            return wait_for(snapshot)

        def check_hud(pixels):
            # A single translucent panel leaves the video visible at the rounded corners.
            bg = pixels[134][34]
            assert pixels[0][0] == pixels[-1][0] == 0x665544
            for shift in (0, 8, 16):
                channel = (0x665544 >> shift) & 255
                assert channel * .3 < ((bg >> shift) & 255) < channel * .6
            assert max(pixels[134][:2]) > bg  # Light border.
            text = labels(pixels)
            assert all(col[4:] == (bg,) * 31 for col in text[110:152])
            for group in (text[:110], text[152:]):
                assert any((p & 0xF0F0F0) == 0xF0F0F0 for col in group for p in col[4:])
            # The old end of each plot has no samples during this short test.
            for x in (60, 198):
                assert pixels[x][49:74] == (bg,) * 25
                for y in (46, 76):
                    assert bg != pixels[x][y] < 0xEEEEEE  # Faint reference lines.
                assert any(p != bg for col in pixels[x-30:x] for p in col[83:97])
            assert pixels[134][38:98] == (bg,) * 60

        expect(p, "layout 1180 0")
        if native:
            expect(p, f"viewport 1180 {height}")
        # A replacement viewer can get the supervisor's cached timed frame first.
        send_frame(0x112233, fresh=False if timed else None,
                   decoder=hardware if timed else 0, codec=hevc if timed else 0)
        wait_for(lambda: pixel(pixmap, 590, height // 2) == 0x112233)
        assert hud_pixels() == ((0x112233,) * hud_height,) * 272  # New viewers start without the HUD.
        if native:
            tag, xid, source = next_event(p).split()
            assert tag == b"surface" and int(xid) == win
            if timed:
                expect(p, "timing 1 0")
            gear = ((58 * height + 540) // 1080, (840 * height + 540) // 1080 - 13)
            radius, edge = 5, 39
        else:
            gear = (1112, height - 68)
            radius, edge = 7, 43
        gx, gy = gear
        # White gear, transparent center and no surrounding disk or border.
        wait_for(lambda: pixel(pixmap, gx + radius, gy) == 0xFFFFFF)
        for dx in (0, 30, edge):
            assert pixel(pixmap, gx + dx, gy) == 0x112233
        root_pointer(win, 4, *gear, left)
        host_touch(win, 4, 0, 0)  # Cancel a tap on the settings button.
        root_pointer(win, 5, *gear, left)
        root_click(win, 590, height // 2, left)
        expect(p, "down 590 510", "up 590 510")

        root_click(win, gx + 30, gy, left)  # The transparent margin remains tappable.
        wait_for(lambda: switches()[0] != 0x112233)
        off, second = switches()
        assert off == second == 0xC7C9CD
        assert stats_track() == (off if native else 0xF4F5F6)
        root_pointer(win, 4, 1030, header, left)
        root_pointer(win, 6, 900, header, left)
        root_pointer(win, 5, 900, header, left)
        root_pointer(win, 4, 1030, hotspot, left)
        root_pointer(win, 6, 590, 640, left)
        root_pointer(win, 5, 590, 640, left)
        root_click(win, 1030, bluetooth, left)
        wait_for(lambda: switches()[0] != off)
        on, second = switches()
        assert on == 0x21B667
        assert second == off  # Dragging out of the hotspot row did nothing.
        assert stats_track() == (off if native else 0xF4F5F6)
        root_click(win, 1030, header, left)
        if native:
            wait_for(lambda: stats_track() == on)
        assert switches() == (on, off)
        assert all(col[:22] == (0xF4F5F6,) * 22 for col in hud_pixels())  # No HUD on settings.
        root_click(win, 1030, hotspot, left)
        wait_for(lambda: switches() == (on, on))
        root_click(win, 590, 640, left)  # Even the empty list consumes taps.
        if native:
            assert pixel(int(source), 1030, bluetooth + (1020 - height) // 2) == 0x112233
            host_message(win, b"_ALLPLAY_FRAME_V1", (int(source), 1, 0, 0, 0))
            x11.XSync(display, False)
        send_frame(0x445566)
        send_frame(0x665544)  # Forces the viewer to consume the previous frame.
        assert switches() == (on, on)
        root_click(win, 86, 66 + offset, left)
        wait_for(lambda: pixel(pixmap, 590, height // 2) == 0x665544)
        plain = ((0x665544,) * hud_height,) * 272
        if native:
            check_hud(wait_hud(lambda pixels: pixels != plain))
        else:
            assert hud_pixels() == plain
        # Taps on the title and on both chart areas still reach the phone.
        for x, y in ((970, 36), (1018, 90), (1157, 78)):
            root_click(win, x, y, left)
            row = y + (1020 - height) // 2
            expect(p, f"down {x} {row}", f"up {x} {row}")
        if timed:
            assert hud_pixels(int(source)) == plain
            unknown = hud_pixels()
            assert decoder_row(unknown) == decoder_row(plain)
            assert codec_row(unknown) == codec_row(plain)

            def last_point(pixels, start):
                # Compare against the empty plot, excluding axis labels.
                return max((x for x in range(start, start + 96)
                            if pixels[x][44:79] != unknown[x][44:79]), default=None)

            send_frame(0x665544, fresh=False, decoder=software, codec=h264)
            idle = wait_hud(lambda pixels: labels(pixels)[:64] != labels(unknown)[:64])
            assert labels(idle)[64:] == labels(unknown)[64:]
            assert last_point(idle, 31) == 126  # Known idle rate is zero.
            assert last_point(idle, 169) is None  # No zero-latency point.
            check_hud(idle)
            idle_text = labels(idle)
            bg = idle[134][34]
            assert idle[12][115] == idle[-13][115] == bg
            software_row = decoder_row(idle)
            h264_row = codec_row(idle)
            for group in (software_row[:120], software_row[120:], h264_row[:120], h264_row[120:]):
                assert any(p > 0xAAAAAA for col in group for p in col)
            root_click(win, 1100, 129, left)  # The decoder row also passes touches to the phone.
            expect(p, "down 1100 129", "up 1100 129")
            root_click(win, 1100, 159, left)
            expect(p, "down 1100 159", "up 1100 159")

            def both_updated(pixels):
                current = labels(pixels)
                return (current[:64] != idle_text[:64] and current[155:214] != idle_text[155:214]
                        and any(col[49:74] != (bg,) * 25 for col in pixels[115:127]))

            hardware_row = hevc_row = None
            for direct in (False, True):
                if direct:
                    # A real frame without a receive timestamp contributes only to FPS.
                    host_message(win, b"_ALLPLAY_FRAME_V1", (int(source), 1, 0, 1 | hevc, 0))
                    missing = wait_hud(lambda pixels: labels(pixels)[:64] != idle_text[:64])
                    assert labels(missing)[155:] == idle_text[155:]
                    assert last_point(missing, 169) is None
                for _ in range(8):
                    if direct:
                        arrival = time.monotonic_ns() // 1000 - 8000
                        host_message(win, b"_ALLPLAY_FRAME_V1",
                                     (int(source), 1, 0, 1 | hevc, arrival & 0xffffffff))
                    else:
                        send_frame(0x665544, fresh=True, decoder=hardware, codec=hevc)
                live = wait_hud(both_updated)
                check_hud(live)
                if direct:
                    assert decoder_row(live) == hardware_row  # VA-API readback and direct display agree.
                    assert codec_row(live) == hevc_row
                else:
                    hevc_row = codec_row(live)
                    assert hevc_row[:120] == h264_row[:120] and hevc_row[120:] != h264_row[120:]
                    hardware_row = decoder_row(live)
                    assert hardware_row[:120] == software_row[:120]
                    # With no CJK font, the differing characters render as identical missing glyphs.
                    if shutil.which("fc-match") and b"zh-cn" in sp.check_output(
                            ["fc-match", "-f", "%{lang}", "Noto Sans CJK SC"]):
                        assert hardware_row[120:] != software_row[120:]
                latest = last_point(live, 169)
                assert latest is not None and latest >= 259
                if direct:
                    host_message(win, b"_ALLPLAY_FRAME_V1", (int(source), 0, 0, 1 | hevc, 0))
                else:
                    send_frame(0x665544, fresh=False, decoder=hardware, codec=hevc)
                # The 1 s values expire while history advances to the left.
                history = wait_hud(lambda pixels: labels(pixels) == idle_text)
                older = last_point(history, 169)
                assert older is not None and older < latest
                assert last_point(history, 31) == 126
                assert decoder_row(history) == hardware_row
                assert codec_row(history) == hevc_row
                assert hud_pixels(int(source)) == plain
            # Change codec without changing the decoder or the FPS graph.
            host_message(win, b"_ALLPLAY_FRAME_V1", (int(source), 0, 0, 1 | h264, 0))
            wait_hud(lambda pixels: codec_row(pixels) == h264_row and decoder_row(pixels) == hardware_row)
            # The previous protocol sent a decoder flag without a codec tag.
            send_frame(0x665544, fresh=False, decoder=software)
            wait_hud(lambda pixels: decoder_row(pixels) == software_row and codec_row(pixels) == codec_row(plain))
            send_frame(0x665544, fresh=False)
            wait_hud(lambda pixels: decoder_row(pixels) == decoder_row(plain))
            send_frame(0x665544, fresh=False, decoder=hardware, codec=hevc)
            wait_hud(lambda pixels: decoder_row(pixels) == hardware_row and codec_row(pixels) == hevc_row)
            send_frame(0x665544, fresh=False, decoder=software, codec=h264)
            wait_hud(lambda pixels: decoder_row(pixels) == software_row and codec_row(pixels) == h264_row)
            print("OK: debug panel, decoder and codec changes, scrolling histories and touch passthrough")
        root_click(win, 590, height // 2, left)
        expect(p, "down 590 510", "up 590 510")  # No settings taps reached the phone.
        root_click(win, *gear, left)
        wait_for(lambda: switches() == (on, on))
        assert stats_track() == (on if native else 0xF4F5F6)
        root_click(win, 1030, bluetooth, left)
        wait_for(lambda: switches() == (off, on))
        if height == 1020:
            check_sim_share(win, pixmap, left, tmp, native)
        check_mfi_warning(pixmap, tmp, offset)
        if timed:
            def publish(values, details=None, *, va_block=None):
                path = Path(tmp, "next")
                if va_block is None:
                    path.write_text(f"v1 {values}\n" if details is None else f"v2 {values} {details}\n")
                else:
                    assert details is not None
                    path.write_text(f"v3 {values} {details} {va_block}\n")
                path.replace(Path(tmp, "state"))

            # A daemon appears after the viewer. No subsequent video frames
            # or input events are needed to repaint the switches.
            with socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM) as daemon:
                daemon.bind(tmp+"/sock")
                daemon.settimeout(3)
                publish("1 0 0")
                wait_for(lambda: switches() == (on, off))
                assert stats_track() == on
                root_click(win, 890, header, left)  # The label also toggles the local switch.
                wait_for(lambda: stats_track() == off)
                assert not select.select([daemon], [], [], 0)[0]
                root_click(win, 1030, hotspot, left)
                assert daemon.recv(64) == b"hotspot on\n"
                wait_for(lambda: switches() == (on, on))
                # Receiving a fresh Bluetooth value must not roll the
                # hotspot back while the request is in transit or pending.
                publish("0 0 0")
                wait_for(lambda: switches() == (off, on))
                publish("1 0 2")
                wait_for(lambda: switches() == (on, on))
                publish("1 0 0")  # The transition failed.
                wait_for(lambda: switches() == (on, off))
                def request_bluetooth(action):
                    root_click(win, 1030, bluetooth, left)
                    assert daemon.recv(64) == b"bluetooth " + action + b"\n"

                request_bluetooth(b"off")
                publish("0 1 0")
                wait_for(lambda: switches() == (off, on))
                publish("-1 0 0")  # Unknown is not an affirmative value.
                wait_for(lambda: switches() == (off, off))
                check_wireless_labels(pixmap, bluetooth, hotspot, publish, switches, on, off,
                                      Path(tmp, "hotspot"), request_bluetooth)
                assert not select.select([daemon], [], [], 0)[0]
                root_click(win, 86, 66 + offset, left)
                wait_for(lambda: pixel(pixmap, 590, height // 2) == 0x665544)
                assert hud_pixels() == plain  # Disabling restores every pixel, even on a still frame.
                publish("1 0 0")
                root_click(win, *gear, left)
                wait_for(lambda: switches() == (on, off))
                check_paired_devices(win, pixmap, left, offset, daemon, tmp, publish)
                root_click(win, 86, 66 + offset, left)
                wait_for(lambda: pixel(pixmap, 590, height // 2) == 0x665544)
                root_click(win, 590, height // 2, left)
                expect(p, "down 590 510", "up 590 510")
            print("OK: rootd runtime settings, independent pending state, failed and external changes")
        x11.XFreePixmap(display, pixmap)
    print(f"OK: {name} settings, independent switches, cancellation, frame and touch isolation")


def check_restore_settings():
    root = x11.XDefaultRootWindow(display)
    restore = x11.XInternAtom(display, b"_ALLPLAY_RESTORE_V1", False)
    fixed = x11.XInternAtom(display, b"_ALLPLAY_FIXED_SIZE_V1", False)
    geofence = x11.XInternAtom(display, b"_ALLPLAY_GEOFENCE_V1", False)
    layout = x11.XInternAtom(display, b"_ALLPLAY_LAYOUT_V1", False)
    cardinal = 6
    on, off = 0x21B667, 0xC7C9CD
    enabled, disabled = 0xE5F5EB, 0xEDEEF0
    # Centers measured from the bottom of the fully scrolled page.
    switch, minus, plus = (1030, 214), (850, 134), (1030, 134)
    fixed_switch = (1030, switch[1] + 80)
    geofence_switch = (1030, 54)

    def publish(atom, *values):
        data = (c.c_ulong * len(values))(*values)
        x11.XChangeProperty(display, root, atom, cardinal, 32, 0, data, len(values))
        x11.XSync(display, False)

    def preferences():
        kind, fmt, n, extra = c.c_ulong(), c.c_int(), c.c_ulong(), c.c_ulong()
        buf = c.c_void_p()
        assert x11.XGetWindowProperty(display, root, restore, 0, 2, False, cardinal,
                                      c.byref(kind), c.byref(fmt), c.byref(n),
                                      c.byref(extra), c.byref(buf)) == 0
        if buf:
            try:
                assert (kind.value, fmt.value, n.value, extra.value) == (cardinal, 32, 2, 0)
                return tuple((c.c_ulong * 2).from_address(buf.value))
            finally:
                x11.XFree(buf)

    def single_preference(atom):
        kind, fmt, n, extra = c.c_ulong(), c.c_int(), c.c_ulong(), c.c_ulong()
        buf = c.c_void_p()
        assert x11.XGetWindowProperty(display, root, atom, 0, 1, False, cardinal,
                                      c.byref(kind), c.byref(fmt), c.byref(n),
                                      c.byref(extra), c.byref(buf)) == 0
        if not buf:
            return None
        try:
            assert (kind.value, fmt.value, n.value, extra.value) == (cardinal, 32, 1, 0)
            return (c.c_ulong * 1).from_address(buf.value)[0]
        finally:
            x11.XFree(buf)

    def geofence_preference():
        return single_preference(geofence)

    @contextmanager
    def settings(wide=False, check_drag=False):
        width, height, flags = (1920, 1040, 5) if wide else (1180, 1020, 1)
        publish(layout, width, height, flags)
        with viewer("--qtcar-native", "--offscreen", "--layout", "--size", "1180x1020",
                    "--host-rect", "1180x1020+0+0", raw="1180x1020", name="AllPlayView") as (p, win):
            # The viewer maps at 1180x1020 before reading the native layout.
            # Naming the pixmap before the resize would pin the old surface.
            expect(p, "layout 1180 0", f"viewport {width} {height}")

            def resized():
                g = geometry(win)
                return g["WIDTH"] == width and g["HEIGHT"] == height and g["X"]

            left = wait_for(resized)
            composite.XCompositeRedirectWindow(display, win, 0)
            pixmap = composite.XCompositeNameWindowPixmap(display, win)
            x11.XSync(display, False)
            try:
                data = (width.to_bytes(4, "little") +
                        b"\x33\x22\x11\x00" * (width * (1080 if wide else 1020)))
                assert p.stdin.write(data) == len(data)
                assert next_event(p).startswith(b"surface ")
                wait_for(lambda: pixel(pixmap, width // 2, height // 2) == 0x112233)
                root_click(win, 56, 840 if wide else 837, left)
                x, y = (width - 1180) // 2, (height - 940) // 2

                def tap(control):
                    root_click(win, x + control[0], height - control[1], left)

                def color(control):
                    cx, cy = x + control[0], height - control[1]
                    if control in (fixed_switch, switch, geofence_switch):
                        return pixel(pixmap, cx, cy + 18)
                    return pixel(pixmap, cx + 12, cy + 12)

                def drag(cx, start, end, back=False):
                    root_pointer(win, 4, x + cx, start, left)
                    root_pointer(win, 6, x + cx, end, left)
                    if back:
                        root_pointer(win, 6, x + cx, start, left)
                    root_pointer(win, 5, x + cx, start if back else end, left)

                def bottom():
                    wait_for(lambda: pixel(pixmap, x + 1030, y + 250) == off and
                             pixel(pixmap, x + 1030, y + 364) == off)
                    drag(1030, y + 864, y + 4)
                    wait_for(lambda: color(switch) in (on, off) and color(plus) in (enabled, disabled))

                bottom()
                if check_drag:
                    # A short scroll returning to the pressed control is not a tap.
                    for cx, margin in (fixed_switch, switch, minus, plus):
                        start = height - margin
                        drag(cx, start, start + 30, back=True)
                    drag(switch[0], height - 864, height - 4)
                    bottom()  # Also proves the Bluetooth switch stayed off.
                    assert preferences() is None
                yield tap, color
                if check_drag:
                    root_click(win, x + 86, y + 66, left)
                    wait_for(lambda: pixel(pixmap, 590, 510) == 0x112233)
                    root_click(win, 590, 510, left)
                    expect(p, "down 590 510", "up 590 510")
            finally:
                x11.XFreePixmap(display, pixmap)

    try:
        x11.XDeleteProperty(display, root, restore)
        x11.XDeleteProperty(display, root, fixed)
        x11.XDeleteProperty(display, root, geofence)
        with settings(check_drag=True) as (tap, color):
            assert color(fixed_switch) == off and single_preference(fixed) is None
            tap(fixed_switch)
            wait_for(lambda: color(fixed_switch) == on and single_preference(fixed) == 1)
            assert color(switch) == on and preferences() is None
            tap(switch)
            wait_for(lambda: color(switch) == off)
            assert preferences() == (0, 5)
            for _ in range(5):  # One extra tap at the lower limit.
                tap(minus)
            tap(switch)
            wait_for(lambda: color(switch) == on)
            assert color(minus) == disabled and color(plus) == enabled
            assert preferences() == (1, 1)
            assert geofence_preference() is None and color(geofence_switch) == off, (
                geofence_preference(), hex(color(geofence_switch)))
            tap(geofence_switch)
            wait_for(lambda: color(geofence_switch) == on and geofence_preference() == 1)
            tap(geofence_switch)
            wait_for(lambda: color(geofence_switch) == off and geofence_preference() == 0)
        publish(geofence, 1)
        # Replacing the viewer while full screen must restore both values.
        with settings(wide=True) as (tap, color):
            assert color(fixed_switch) == on
            tap(fixed_switch)
            wait_for(lambda: color(fixed_switch) == off and single_preference(fixed) == 0)
            assert color(switch) == on and color(minus) == disabled
            assert color(geofence_switch) == on
            tap(geofence_switch)
            wait_for(lambda: color(geofence_switch) == off and geofence_preference() == 0)
            tap(plus)
            wait_for(lambda: preferences() == (1, 2))
            for _ in range(9):  # One extra tap at the upper limit.
                tap(plus)
            tap(switch)
            wait_for(lambda: color(switch) == off)
            assert color(minus) == enabled and color(plus) == disabled
            assert preferences() == (0, 10)
        publish(fixed, 2)
        publish(geofence, 2)
        with settings() as (tap, color):
            assert color(fixed_switch) == off
            assert color(geofence_switch) == off
            assert color(switch) == off and color(plus) == disabled
            tap(minus)
            wait_for(lambda: preferences() == (0, 9))
        for invalid in ((0,), (0, 4, 1), (2, 3), (0, 0), (0, 11)):
            publish(restore, *invalid)
            with settings() as (tap, color):
                assert color(switch) == on
                tap(switch)
                wait_for(lambda: color(switch) == off)
                assert preferences() == (0, 5)
    finally:
        x11.XDeleteProperty(display, root, restore)
        x11.XDeleteProperty(display, root, fixed)
        x11.XDeleteProperty(display, root, geofence)
        x11.XDeleteProperty(display, root, layout)
        x11.XSync(display, False)
    print("OK: advanced settings scrolling, fixed size, automatic restore, delay and viewer restart")


def check_native_layout():
    root = x11.XDefaultRootWindow(display)
    layout = x11.XInternAtom(display, b"_ALLPLAY_LAYOUT_V1", False)
    request = x11.XInternAtom(display, b"_ALLPLAY_REQUEST_V1", False)
    cardinal = 6
    controls, can_expand, wide, multitouch = 1, 2, 4, 8
    contacts = b"_ALLPLAY_TOUCH_V1"

    def finger(slot, phase, x, y, w=1920, h=1040):
        host_message(win, contacts, (phase | (slot << 8), x, y, w, h))

    def publish(width, height, flags):
        values = (c.c_ulong * 3)(width, height, flags)
        x11.XChangeProperty(display, root, layout, cardinal, 32, 0, values, 3)
        x11.XSync(display, False)

    def take_request():
        kind, fmt, n, extra = c.c_ulong(), c.c_int(), c.c_ulong(), c.c_ulong()
        buf = c.c_void_p()
        assert x11.XGetWindowProperty(display, root, request, 0, 1, True, cardinal,
                                      c.byref(kind), c.byref(fmt), c.byref(n),
                                      c.byref(extra), c.byref(buf)) == 0
        if buf:
            try:
                assert (kind.value, fmt.value, n.value, extra.value) == (cardinal, 32, 1, 0)
                return c.c_ulong.from_address(buf.value).value
            finally:
                x11.XFree(buf)

    @contextmanager
    def window_pixels(width, height):
        def resized():
            g = geometry(win)
            return g["WIDTH"] == width and g["HEIGHT"] == height

        wait_for(resized)
        pixmap = composite.XCompositeNameWindowPixmap(display, win)
        try:
            yield lambda x, y: pixel(pixmap, x, y)
        finally:
            x11.XFreePixmap(display, pixmap)

    def check_settings_header(rgb, width, visible_height):
        # The display switch shares the header with Back. Neither of the
        # old width controls should send a layout request from this page.
        x, y = (width - 1180) // 2, (visible_height - 940) // 2
        wait_for(lambda: rgb(x + 86, y + 40) == 0xFFFFFF)
        assert rgb(x + 1030, y + 84) == 0xC7C9CD
        for center, color in ((890, 0x21B667), (1020, 0xC7C9CD)):
            root_click(win, x + center, y + 66, left)
            wait_for(lambda: rgb(x + 1030, y + 84) == color)
        root_click(win, x + 86, y + 66, left)
        wait_for(lambda: rgb(x + 86, y + 40) != 0xFFFFFF)
        assert take_request() is None

    # The plugin can be present before the viewer starts. Initially the
    # expand button on the main toolbar is disabled.
    publish(1180, 940, controls)
    try:
        with viewer("--qtcar-native", "--offscreen", "--layout", "--size", "1180x940",
                    "--host-rect", "1180x940+0+0", raw="1180x1020", name="AllPlayView") as (p, win):
            left = geometry(win)["X"]
            composite.XCompositeRedirectWindow(display, win, 0)
            x11.XSync(display, False)
            expect(p, "layout 1180 0", "viewport 1180 940")
            # Red padding must never appear in the visible 1180x940 content.
            padding = b"\x00\x00\xff\x00" * (1180 * 40)
            image = b"\x33\x22\x11\x00" * (1180 * 940)
            data = (1180).to_bytes(4, "little") + padding + image + padding
            assert p.stdin.write(data) == len(data)
            tag, xid, source = next_event(p).split()
            assert tag == b"surface" and int(xid) == win
            source = int(source)
            with window_pixels(1180, 940) as rgb:
                assert rgb(590, 0) == rgb(590, 939) == 0x112233
                assert rgb(35, 664) == 0x999999
                root_click(win, 50, 687, left)
                root_click(win, 50, 775, left)
                check_settings_header(rgb, 1180, 940)
                publish(1180, 940, controls | can_expand)
                wait_for(lambda: rgb(35, 664) == 0xFFFFFF)
                root_click(win, 50, 687, left)
                assert wait_for(take_request) == 1
                assert rgb(810, 40) == 0x112233
                # QtCar can leave the toolbar exposed during a temporary
                # popup. Accept only expand, even with the wide phone video.
                keep_wide_video, expand_only = 16, 0x200
                publish(1180, 940, controls | can_expand | multitouch | keep_wide_video)
                expect(p, "viewport 1920 1040")
                for x, y in ((590, 470), (50, 775)):
                    for phase in (1, 3):
                        finger(0, expand_only | phase, x, y, 1180, 940)
                finger(0, expand_only | 1, 50, 687, 1180, 940)
                finger(0, expand_only | 3, 590, 470, 1180, 940)
                assert next_event(p, .05) is None and take_request() is None
                assert rgb(35, 664) == 0xFFFFFF
                for phase in (1, 3):
                    finger(0, expand_only | phase, 50, 687, 1180, 940)
                assert wait_for(take_request) == 1
                publish(1180, 940, controls | can_expand)
                expect(p, "viewport 1180 940")
                root_pointer(win, 4, 590, 470, left)
                expect(p, "down 590 510")

            # A layout change must cancel the contact and redraw the last
            # complete frame, even while a new pipe frame is being received.
            assert p.stdin.write(data[:4096]) == 4096
            publish(1920, 1040, controls | wide)
            expect(p, "cancel 590 510", "viewport 1920 1040")
            with window_pixels(1920, 1040) as rgb:
                wait_for(lambda: rgb(960, 520) == 0x112233)
                # The centered image occupies x=307..1612, y=0..1039.
                for x in (0, 306, 1613, 1919):
                    assert rgb(x, 520) == 0
                    root_click(win, x, 520, left)
                for x, y, sx, sy in ((307, 0, 0, 40), (1612, 1039, 1179, 979)):
                    assert rgb(x, y) == 0x112233
                    root_click(win, x, y, left)
                    expect(p, f"down {sx} {sy}", f"up {sx} {sy}")
                for phase in (1, 3):
                    host_message(win, b"_CARPLAY_VIEW_TOUCH", (phase, 480, 260, 960, 520))
                expect(p, "down 590 510", "up 590 510")
                root_pointer(win, 4, 960, 520, left)
                publish(1920, 1040, controls | wide)
                publish(9999, 1040, controls)
                root_pointer(win, 5, 960, 520, left)
                expect(p, "down 590 510", "up 590 510")

                # The direct path keeps the same source pixmap across resizes.
                x11.XCreateGC.restype = c.c_void_p
                gc = c.c_void_p(x11.XCreateGC(display, source, 0, None))
                x11.XSetForeground(display, gc, 0x456789)
                x11.XFillRectangle(display, source, gc, 585, 505, 10, 10)
                x11.XFreeGC(display, gc)
                host_message(win, b"_ALLPLAY_FRAME_V1", (source, 1, 0, 0, 0))
                wait_for(lambda: rgb(960, 520) == 0x456789)
                root_click(win, 153, 853, left)  # Spare margin on the left.
                check_settings_header(rgb, 1920, 1040)
                root_click(win, 153, 765, left)
                assert wait_for(take_request) == 2
                wait_for(lambda: rgb(960, 520) == 0x456789)
                assert rgb(306, 520) == rgb(1613, 520) == 0
                assert p.stdin.write(data[4096:]) == len(data) - 4096
                wait_for(lambda: rgb(960, 520) == 0x112233)

            # A legacy receiver can still reconnect to the headerless host.
            publish(1180, 1020, controls)
            expect(p, "viewport 1180 1020")
            with window_pixels(1180, 1020) as rgb:
                wait_for(lambda: rgb(590, 0) == 0x112233)
                assert rgb(590, 1019) == 0x112233
                for y, source_y in ((0, 40), (510, 510), (1019, 979)):
                    root_click(win, 590, y, left)
                    expect(p, f"down 590 {source_y}", f"up 590 {source_y}")

            publish(1180, 1200, controls)
            expect(p, "viewport 1180 1200")
            with window_pixels(1180, 1200) as rgb:
                wait_for(lambda: rgb(590, 600) == 0x112233)
                assert rgb(590, 130) == rgb(590, 1069) == 0x112233
                for y in (129, 1070):
                    assert rgb(590, y) == 0
                    root_click(win, 590, y, left)
                root_click(win, 676, 1135, left)
                wait_for(lambda: rgb(86, 170) == 0xFFFFFF)
            x11.XDeleteProperty(display, root, layout)
            x11.XSync(display, False)
            expect(p, "viewport 1180 940")
            with window_pixels(1180, 940) as rgb:
                check_settings_header(rgb, 1180, 940)
                root_click(win, 590, 470, left)
                expect(p, "down 590 510", "up 590 510")
                assert take_request() is None

        publish(1180, 1020, controls | can_expand)
        # The cached idle page and the first phone frame have identical
        # dimensions. Their backgrounds and toolbar contrast must still change.
        with tempfile.TemporaryDirectory() as tmp, viewer(
                "--qtcar-native", "--offscreen", "--layout", "--size", "1180x1020",
                "--host-rect", "1180x1020+0+0", raw="1180x1020", name="AllPlayView",
                env=dict(os.environ, ALLPLAY_RAW_TIMING="1", ALLPLAY_PACING="off",
                         ALLPLAY_ROOTD_STATE=tmp+"/state", ALLPLAY_ROOTD_DEVICES=tmp+"/devices",
                         ALLPLAY_ROOTD_HOTSPOT=tmp+"/hotspot", ALLPLAY_ROOTD_PAIRING=tmp+"/pairing",
                         ALLPLAY_ROOTD_SOCK=tmp+"/sock")) as (p, win):
            left = geometry(win)["X"]
            composite.XCompositeRedirectWindow(display, win, 0)
            x11.XSync(display, False)
            expect(p, "layout 1180 0", "viewport 1180 1020")
            with window_pixels(1180, 1020) as rgb:
                def send_hd(flags, color):
                    tag = 1920 | (1 << 31) | flags
                    data = tag.to_bytes(4, "little") + color.to_bytes(4, "little") * (1920 * 1080)
                    assert p.stdin.write(data) == len(data)

                def check_page(center, padding, gear):
                    wait_for(lambda: rgb(590, 510) == center and rgb(646, 931) == gear)
                    for x in (0, 1179):
                        assert rgb(x, 0) == rgb(x, 1019) == padding
                    assert rgb(590, 177) == rgb(590, 842) == padding

                send_hd(1 << 17, 0xFFFFFF)
                check_page(0xFFFFFF, 0xFFFFFF, 0x202124)
                root_click(win, 676, 931, left)
                wait_for(lambda: rgb(1030, 124) == 0xC7C9CD)
                root_click(win, 86, 106, left)
                check_page(0xFFFFFF, 0xFFFFFF, 0x202124)
                send_hd(1 << 30, 0x664422)
                check_page(0x664422, 0, 0xFFFFFF)
                tag, xid, source = next_event(p).split()
                assert tag == b"surface" and int(xid) == win
                check_overlay_updates(win, left, int(source), rgb)
            print("OK: white idle page, settings round trip and normal video contrast")

        # A current supervisor delivers all 1020 rows. Distinct first and
        # last lines catch accidental cropping, stretching or a black margin.
        with viewer("--qtcar-native", "--offscreen", "--layout", "--size", "1180x1020",
                    "--host-rect", "1180x1020+0+0", raw="1180x1020", name="AllPlayView") as (p, win):
            left = geometry(win)["X"]
            composite.XCompositeRedirectWindow(display, win, 0)
            x11.XSync(display, False)
            expect(p, "layout 1180 0", "viewport 1180 1020")
            top = b"\x44\x55\x66\x00" * 1180
            middle = b"\x33\x22\x11\x00" * (1180 * 1018)
            bottom = b"\x77\x88\x99\x00" * 1180
            data = (1180).to_bytes(4, "little") + top + middle + bottom
            assert p.stdin.write(data) == len(data)
            tag, xid, source = next_event(p).split()
            assert tag == b"surface" and int(xid) == win
            sizes = ((1180, 1020), (1920, 1180), (1920, 1080), (1180, 1020))
            for index, (width, height) in enumerate(sizes):
                wide_flag = wide if width == 1920 else 0
                publish(width, height, controls | can_expand | wide_flag)
                if index:
                    expect(p, f"viewport {width} {height}")
                with window_pixels(width, height) as rgb:
                    wait_for(lambda: rgb(width // 2, 0) == 0x665544)
                    visible = 1080 if height == 1180 else height
                    last = rgb(width // 2, visible - 1)
                    if wide_flag:
                        # XRender bilinear scaling uses a 16.16 fixed-point
                        # step. The last row can blend slightly with its neighbor.
                        assert all(abs(((last >> shift) & 255) - value) <= 3
                                   for shift, value in ((16, 0x99), (8, 0x88), (0, 0x77)))
                        # The native Park window spans y=20..1199 on the
                        # display. The visible portion ends at local y=1079.
                        assert rgb(334, 540) == rgb(1584, 540) == 0
                        if height == 1180:
                            for y in (1080, 1112, 1179):
                                assert rgb(960, y) == rgb(1852, y) == 0
                                root_click(win, 960, y, left)
                            root_click(win, 1852, 1112, left)  # Old gear position.
                            root_pointer(win, 4, 960, 1079, left)
                            root_pointer(win, 6, 960, 1080, left)
                            root_pointer(win, 5, 960, 1081, left)
                            expect(p, "down 590 1019", "cancel 590 1019")
                        for x, y, sx, sy in ((335, 0, 0, 0), (960, 540, 590, 510),
                                             (1583, 1079, 1179, 1019)):
                            root_click(win, x, y, left)
                            expect(p, f"down {sx} {sy}", f"up {sx} {sy}")
                        assert rgb(1852, 1012) == 0
                        root_click(win, 167, 884, left)
                        wait_for(lambda: rgb(456, 110) == 0xFFFFFF)
                        if height == 1180:
                            assert rgb(960, 1080) == rgb(960, 1179) == 0
                        check_settings_header(rgb, width, visible)
                        root_click(win, 167, 796, left)
                        assert wait_for(take_request) == 2
                        wait_for(lambda: rgb(960, 540) == 0x112233)
                        if height == 1180:
                            # Simulate a direct VAAPI update to the shared
                            # pixmap, including the very last video row.
                            gc = c.c_void_p(x11.XCreateGC(display, int(source), 0, None))
                            x11.XSetForeground(display, gc, 0x456789)
                            x11.XFillRectangle(display, int(source), gc, 580, 1010, 20, 10)
                            x11.XFreeGC(display, gc)
                            host_message(win, b"_ALLPLAY_FRAME_V1", (int(source), 1, 0, 0, 0))
                            wait_for(lambda: rgb(960, 1079) == 0x456789)
                            assert rgb(960, 1080) == 0
                            assert p.stdin.write(data) == len(data)
                            wait_for(lambda: rgb(960, 1079) == last)
                        continue
                    assert last == 0x998877
                    assert rgb(590, 1) == rgb(590, 1018) == 0x112233
                    for x, y in ((0, 0), (1179, 0), (590, 510), (0, 1019), (1179, 1019)):
                        root_click(win, x, y, left)
                        expect(p, f"down {x} {y}", f"up {x} {y}")
            print("OK: 1080 visible rows in Park, bottom bar exclusion, toolbar and full-height return")

            # A new phone frame can arrive while the adapter changes the
            # destination. Keep the previous pixmap until all 1080 rows arrive.
            hd = ((1920).to_bytes(4, "little") +
                  b"\x22\x44\x66\x00" * (1920 * 1079) +
                  b"\x77\x88\x99\x00" * 1920)
            assert p.stdin.write(hd[:8192]) == 8192
            publish(1920, 1180, controls | wide)
            expect(p, "viewport 1920 1180")
            with window_pixels(1920, 1180) as rgb:
                wait_for(lambda: rgb(960, 540) == 0x112233)
                assert rgb(0, 540) == 0
                assert p.stdin.write(hd[8192:]) == len(hd) - 8192
                tag, xid, hd_source = next_event(p).split()
                assert tag == b"surface" and int(xid) == win and hd_source != source
                wait_for(lambda: rgb(0, 540) == 0x664422)
                for x in (0, 960, 1919):
                    assert rgb(x, 0) == rgb(x, 1078) == 0x664422
                    assert rgb(x, 1079) == 0x998877
                    assert rgb(x, 1080) == rgb(x, 1179) == 0
                root_click(win, 960, 1080, left)
                # The old gear covered Maps' minus key. Both zoom keys, the
                # last dock app and Home must remain visible and interactive.
                for x, y in ((0, 0), (1919, 0), (960, 540), (0, 1079), (1919, 1079),
                             (1852, 1012), (1872, 952), (1872, 1032), (58, 662), (58, 1022)):
                    if y < 1079:
                        assert rgb(x, y) == 0x664422
                    root_click(win, x, y, left)
                    expect(p, f"down {x} {y}", f"up {x} {y}")
                # The rail leaves video visible around and inside both glyphs,
                # including the former outline and separator.
                assert rgb(48, 778) == rgb(63, 871) == 0xFFFFFF
                for x, y in ((19, 783), (58, 783), (58, 840), (58, 871), (90, 871)):
                    assert rgb(x, y) == 0x664422
                root_pointer(win, 4, 160, 796, left)
                root_pointer(win, 6, 58, 796, left)
                root_pointer(win, 5, 58, 884, left)
                expect(p, "down 160 796", "move 58 796", "up 58 884")
                root_pointer(win, 4, 58, 796, left)
                root_pointer(win, 6, 58, 884, left)
                root_pointer(win, 5, 58, 884, left)
                root_click(win, 58, 840, left)  # Separator is inert.
                root_click(win, 58, 871, left)  # Hit the clear center of the gear.
                check_settings_header(rgb, 1920, 1080)
                wait_for(lambda: rgb(960, 540) == 0x664422)
                root_click(win, 58, 796, left)
                assert wait_for(take_request) == 2
                assert rgb(960, 540) == 0x664422
                gc = c.c_void_p(x11.XCreateGC(display, int(hd_source), 0, None))
                x11.XSetForeground(display, gc, 0x123456)
                # Mark both outermost columns and the rows that vertical cropping would lose.
                x11.XFillRectangle(display, int(hd_source), gc, 1919, 0, 1, 1080)
                x11.XFillRectangle(display, int(hd_source), gc, 940, 0, 40, 12)
                x11.XSetForeground(display, gc, 0x456789)
                x11.XFillRectangle(display, int(hd_source), gc, 0, 0, 1, 1080)
                x11.XFillRectangle(display, int(hd_source), gc, 940, 1068, 40, 12)
                x11.XFreeGC(display, gc)
                host_message(win, b"_ALLPLAY_FRAME_V1", (int(hd_source), 1, 0, 0, 0))
                wait_for(lambda: rgb(1919, 1079) == 0x123456)
            publish(1920, 1040, controls | wide)
            expect(p, "viewport 1920 1040")
            with window_pixels(1920, 1040) as rgb:
                # In Park and Drive only the vertical axis shrinks, from 1080 to 1040.
                wait_for(lambda: rgb(960, 0) == 0x123456)
                assert rgb(960, 1039) == 0x456789
                for y in (0, 520, 1039):
                    assert rgb(0, y) == 0x456789 and rgb(1919, y) == 0x123456
                for x in (1, 34, 1884, 1918):
                    assert rgb(x, 520) == 0x664422
                for x, y, sy in ((0, 0, 0), (1919, 0, 0), (34, 260, 270), (960, 520, 540),
                                 (1884, 780, 810), (0, 1039, 1079), (1919, 1039, 1079)):
                    root_click(win, x, y, left)
                    expect(p, f"down {x} {sy}", f"up {x} {sy}")
                # The toolbar follows the full-width video, centered at (56, 809).
                assert rgb(46, 747) == rgb(61, 840) == 0xFFFFFF
                assert rgb(56, 809) == rgb(56, 840) == 0x664422
                root_click(win, 56, 840, left)
                check_settings_header(rgb, 1920, 1040)
                root_click(win, 56, 765, left)
                assert wait_for(take_request) == 2
                # Native contact IDs travel independently of QtCar's
                # synthetic X mouse. Ignore duplicate taps and old sizes.
                owner = x11.XInternAtom(display, contacts, False)
                assert x11.XGetSelectionOwner(display, owner) == win

                publish(1920, 1040, controls | wide | multitouch)
                root_click(win, 960, 520, left)
                finger(0, 1, 590, 510, 1180, 1020)
                finger(0, 1, 960, 520)
                finger(1, 1, 1919, 1039)
                finger(0, 2, 0, 0)
                finger(0, 3, 0, 0)
                finger(1, 2, 1884, 780)
                finger(1, 3, 1884, 780)
                expect(p, "down 960 540", "down2 1919 1079", "move 0 0",
                       "up 0 0", "move2 1884 810", "up2 1884 810")
                # A second finger on the toolbar cannot open settings or
                # cancel the drag. Leaving the video releases just that slot.
                finger(0, 1, 960, 520)
                finger(1, 1, 56, 840)
                finger(1, 3, 56, 840)
                finger(1, 1, 1919, 1039)
                finger(1, 2, 1920, 1039)
                finger(0, 3, 960, 520)
                expect(p, "down 960 540", "down2 1919 1079", "cancel2 1919 1079", "up 960 540")
                assert rgb(960, 520) == 0x664422
                finger(0, 1, 960, 520)
                finger(1, 1, 0, 0)
                finger(0, 4, 0, 0)
                finger(1, 3, 0, 0)
                expect(p, "down 960 540", "down2 0 0", "cancel 960 540")
                finger(0, 1, 960, 520)
                finger(1, 1, 1919, 1039)
                expect(p, "down 960 540", "down2 1919 1079")
            print("OK: P/D 1920x1040 full width, all four edges, toolbar and independent touch axes")
            publish(1180, 1020, controls | can_expand | multitouch)
            expect(p, "cancel 960 540", "viewport 1180 1020")
            with window_pixels(1180, 1020) as rgb:
                # Same source, now 1180x664 centered in the right window.
                wait_for(lambda: rgb(590, 510) == 0x664422)
                assert rgb(590, 177) == rgb(590, 842) == 0
                finger(0, 1, 0, 178, 1180, 1020)
                finger(1, 1, 1179, 841, 1180, 1020)
                finger(0, 2, 0, 177, 1180, 1020)
                finger(1, 3, 590, 510, 1180, 1020)
                expect(p, "down 0 0", "down2 1919 1079", "up 0 0", "up2 960 540")
                for phase in (1, 3):
                    finger(0, phase, 504, 931, 1180, 1020)
                assert wait_for(take_request) == 1
                print("OK: two contacts, independent release, toolbar, cancel, resize and mouse suppression")
                publish(1180, 1020, controls | can_expand)
                root_click(win, 590, 177, left)
                root_click(win, 590, 842, left)
                for x, y, sx, sy in ((0, 178, 0, 0), (590, 510, 960, 540), (1179, 841, 1919, 1079)):
                    root_click(win, x, y, left)
                    expect(p, f"down {sx} {sy}", f"up {sx} {sy}")
                assert rgb(1112, 952) == 0
                # A borderless toolbar below the phone keeps the padding black.
                assert rgb(454, 921) == rgb(646, 931) == 0xFFFFFF
                for x in (419, 469, 590, 641, 748):
                    assert rgb(x, 931) == 0
                # Permissions can change while pressed, without a resize.
                root_pointer(win, 4, 504, 931, left)
                publish(1180, 1020, controls)
                wait_for(lambda: rgb(454, 921) == 0x999999)
                root_pointer(win, 5, 504, 931, left)
                root_click(win, 504, 931, left)
                root_click(win, 676, 931, left)
                check_settings_header(rgb, 1180, 1020)
                wait_for(lambda: rgb(590, 510) == 0x664422)
                publish(1180, 1020, controls | can_expand)
                wait_for(lambda: rgb(454, 921) == 0xFFFFFF)
                root_click(win, 504, 931, left)
                assert wait_for(take_request) == 1
                root_click(win, 590, 510, left)
                expect(p, "down 960 540", "up 960 540")
            publish(1920, 1180, controls | wide)
            expect(p, "viewport 1920 1180")
            with window_pixels(1920, 1180) as rgb:
                wait_for(lambda: rgb(1919, 1079) == 0x123456)
                assert p.stdin.write(data) == len(data)
                tag, xid, source = next_event(p).split()
                assert tag == b"surface" and int(xid) == win and source != hd_source
                wait_for(lambda: rgb(960, 540) == 0x112233)
                assert rgb(0, 540) == 0
            print("OK: native 1920x1080 raw and direct frames, narrow fit, touch and source swaps")

        # A replacement viewer can open while the app is already wide. The
        # first viewport must reflect QtCar, not the supervisor's startup size.
        publish(1920, 1040, controls | wide)
        with viewer("--qtcar-native", "--offscreen", "--layout", "--size", "1180x1020",
                    "--host-rect", "1180x1020+0+0", raw="1180x1020", name="AllPlayView") as (p, win):
            left = geometry(win)["X"]
            composite.XCompositeRedirectWindow(display, win, 0)
            x11.XSync(display, False)
            expect(p, "layout 1180 0", "viewport 1920 1040")
            assert p.stdin.write(hd) == len(hd)
            tag, xid, source = next_event(p).split()
            assert tag == b"surface" and int(xid) == win
            source = int(source)

            def direct(area):
                host_message(win, b"_ALLPLAY_FRAME_V1", (source, 1, area, 0, 0))

            def paint_backing(color, width=1920, height=1080):
                gc = c.c_void_p(x11.XCreateGC(display, source, 0, None))
                x11.XSetForeground(display, gc, color)
                x11.XFillRectangle(display, source, gc, 0, 0, width, height)
                x11.XFreeGC(display, gc)
                x11.XSync(display, False)

            def actual_size():
                root_id, x, y = c.c_ulong(), c.c_int(), c.c_int()
                w, h, border, depth = (c.c_uint() for _ in range(4))
                assert x11.XGetGeometry(display, win, c.byref(root_id), c.byref(x), c.byref(y),
                                        c.byref(w), c.byref(h), c.byref(border), c.byref(depth))
                return w.value, h.value

            # The phone reports 1188x1028. Only its top-left 1180x1020
            # is visible. Mark the extra eight columns and rows in yellow,
            # and the remainder of the full HD surface in red.
            red = b"\x00\x00\xff\x00"
            yellow = b"\x00\xff\xff\x00"
            padding = yellow * 8 + red * 732
            row = (b"\x01\x23\x45\x00" * 2 + b"\x33\x22\x11\x00" * 1176 +
                   b"\x10\x32\x54\x00" * 2 + padding)
            split = ((1920 | 0x10000).to_bytes(4, "little") +
                     (b"\x44\x55\x66\x00" * 1180 + padding) * 2 + row * 1016 +
                     (b"\x77\x88\x99\x00" * 1180 + padding) * 2 +
                     (yellow * 1188 + red * 732) * 8 + red * (1920 * 52))

            def check_split_edges(rgb):
                wait_for(lambda: rgb(590, 0) == 0x665544)
                assert rgb(0, 510) == 0x452301 and rgb(1179, 510) == 0x543210
                assert rgb(1177, 510) == rgb(590, 1017) == 0x112233
                assert rgb(1178, 510) == 0x543210 and rgb(590, 1018) == 0x998877
                for x in (0, 590, 1179):
                    assert rgb(x, 0) == 0x665544 and rgb(x, 1019) == 0x998877

            def check_split_fallback(rgb):
                # The same crop is centered in the 1920x1040 window while
                # waiting for full video. Never show the extra yellow band.
                wait_for(lambda: rgb(960, 520) == 0x112233)
                assert rgb(357, 520) == rgb(1561, 520) == rgb(1883, 520) == 0
                assert rgb(358, 520) == 0x452301 and rgb(1560, 520) == 0x543210
                assert rgb(960, 0) == 0x665544 and rgb(960, 1039) == 0x998877

            publish(1180, 1020, controls | can_expand)
            expect(p, "viewport 1180 1020")
            with window_pixels(1180, 1020) as rgb:
                wait_for(lambda: rgb(590, 510) == 0x664422)
                assert p.stdin.write(split[:8192]) == 8192
                root_pointer(win, 4, 590, 510, left)
                expect(p, "down 960 540")  # Old area until the final byte.
                assert p.stdin.write(split[8192:]) == len(split) - 8192
                expect(p, "cancel 960 540")
                check_split_edges(rgb)
                assert pixel(source, 1180, 510) == pixel(source, 590, 1020) == 0xFFFF00
                assert pixel(source, 1187, 1027) == 0xFFFF00
                assert pixel(source, 1188, 0) == pixel(source, 1179, 1028) == 0xFF0000
                for x, y in ((0, 0), (1179, 0), (40, 40), (590, 510), (0, 1019), (1179, 1019)):
                    root_click(win, x, y, left)
                    expect(p, f"down {x} {y}", f"up {x} {y}")
                # Once the video fills the window, the toolbar moves from
                # below the image to the left rail, with matching hit tests.
                root_click(win, 504, 931, left)
                expect(p, "down 504 931", "up 504 931")

                # A press asks only the phone. Dragging off the button or
                # losing permission must undo it without asking QtCar to move.
                for revoke in (False, True):
                    root_pointer(win, 4, 55, 749, left)
                    expect(p, "viewport 1920 1040")
                    assert take_request() is None
                    if revoke:
                        publish(1180, 1020, controls)
                    else:
                        root_pointer(win, 6, 200, 749, left)
                    expect(p, "viewport 1180 1020")
                    root_pointer(win, 5, 55, 749, left)
                    direct(1)
                    if revoke:
                        publish(1180, 1020, controls | can_expand)
                    root_click(win, 590, 510, left)
                    expect(p, "down 590 510", "up 590 510")
                    assert take_request() is None

                # A normal release precedes the new frame by about 420 ms.
                # Reusing the VA pixmap must not expose even one new pixel
                # in the current window before QtCar grants the resize.
                root_pointer(win, 4, 55, 749, left)
                expect(p, "viewport 1920 1040")
                root_pointer(win, 5, 55, 749, left)
                direct(1)
                time.sleep(.42)
                assert take_request() is None and actual_size() == (1180, 1020)
                assert rgb(590, 0) == 0x665544 and rgb(590, 1019) == 0x998877
                paint_backing(0x668844)
                direct(0)
                assert wait_for(take_request) == 1
                assert actual_size() == (1180, 1020) and rgb(590, 510) == 0x112233
                assert next_event(p, 0) is None
            publish(1920, 1040, controls | wide | multitouch)
            with window_pixels(1920, 1040) as rgb:
                wait_for(lambda: rgb(1919, 520) == 0x668844)
                finger(0, 1, 960, 520)
                finger(0, 3, 960, 520)
                expect(p, "down 960 540", "up 960 540")  # No repeated viewport.

                # Lose the shrink button's UP after the phone has already
                # switched. The old frame must stay visible, then the viewer
                # must request full width again without moving the window.
                start = time.monotonic()
                finger(0, 1, 56, 765)
                expect(p, "viewport 1180 1020")
                assert p.stdin.write(split) == len(split)
                wait_for(lambda: pixel(source, 1919, 520) == 0xFF0000)
                assert rgb(1919, 520) == 0x668844
                expect(p, "viewport 1920 1040")
                assert 1.35 <= time.monotonic() - start < 2.2
                assert take_request() is None and actual_size() == (1920, 1040)
                assert p.stdin.write(hd) == len(hd)
                wait_for(lambda: rgb(1919, 520) == 0x664422)
                finger(0, 3, 56, 765)  # A late UP must not trigger a shrink.
                finger(0, 1, 1919, 1039)
                finger(0, 3, 1919, 1039)
                expect(p, "down 1919 1079", "up 1919 1079")
                assert take_request() is None

                # This time the complete raw frame arrives before release.
                # The phone may be ready, but the user can still cancel.
                finger(0, 1, 56, 765)
                expect(p, "viewport 1180 1020")
                assert p.stdin.write(split) == len(split)
                time.sleep(.05)
                assert take_request() is None and actual_size() == (1920, 1040)
                assert rgb(1919, 520) == 0x664422
                finger(0, 3, 56, 765)
                start = time.monotonic()
                assert wait_for(take_request) == 2
                assert time.monotonic() - start < .35
                assert actual_size() == (1920, 1040) and rgb(1919, 520) == 0x664422
            publish(1180, 1020, controls | can_expand | multitouch)
            with window_pixels(1180, 1020) as rgb:
                wait_for(lambda: rgb(590, 0) == 0x665544)
                assert rgb(1179, 1019) == 0x998877
                finger(0, 1, 55, 749, 1180, 1020)
                expect(p, "viewport 1920 1040")
                finger(0, 4, 0, 0, 1180, 1020)
                expect(p, "viewport 1180 1020")
                direct(1)
                assert take_request() is None
                publish(1180, 1020, controls | can_expand)
                root_click(win, 55, 837, left)
                wait_for(lambda: rgb(86, 80) == 0xFFFFFF)
                direct(0)
                check_settings_header(rgb, 1180, 1020)
                wait_for(lambda: rgb(590, 0) == 0)
                direct(1)
                check_split_edges(rgb)
                publish(1180, 1020, controls | can_expand | multitouch)
                finger(0, 1, 0, 0, 1180, 1020)
                finger(1, 1, 1179, 1019, 1180, 1020)
                expect(p, "down 0 0", "down2 1179 1019")
                direct(1)
                direct(2)  # Unknown area must not reset contacts or change the crop.
                finger(1, 2, 590, 510, 1180, 1020)
                expect(p, "move2 590 510")
                direct(0)
                expect(p, "cancel 0 0")
                finger(0, 3, 0, 0, 1180, 1020)
                finger(1, 3, 590, 510, 1180, 1020)
                wait_for(lambda: rgb(590, 0) == 0)
                finger(0, 1, 590, 510, 1180, 1020)
                finger(0, 3, 590, 510, 1180, 1020)
                expect(p, "down 960 540", "up 960 540")
                direct(1)
                wait_for(lambda: rgb(590, 0) == 0x665544)

                # Once a compact frame has been seen, announce the new size
                # immediately, keeping the current window until a matching
                # frame arrives. A reused VA pixmap can change underneath it.
                finger(0, 1, 590, 510, 1180, 1020)
                finger(1, 1, 1179, 1019, 1180, 1020)
                expect(p, "down 590 510", "down2 1179 1019")
                publish(1920, 1040, controls | wide | multitouch)
                expect(p, "cancel 590 510", "viewport 1920 1040")
                finger(0, 1, 590, 510, 1180, 1020)
                finger(0, 1, 960, 520)
                paint_backing(0x556677)
                direct(1)  # Late old-area notification.
                publish(1920, 1040, controls | wide)
                root_click(win, 960, 520, left)
                time.sleep(.015)
                assert actual_size() == (1180, 1020) and rgb(590, 510) == 0x112233
                start = time.monotonic()
                direct(0)
                wait_for(lambda: actual_size() == (1920, 1040))
                assert time.monotonic() - start < .13
            with window_pixels(1920, 1040) as rgb:
                wait_for(lambda: rgb(1919, 520) == 0x556677)
                root_click(win, 960, 520, left)
                expect(p, "down 960 540", "up 960 540")
                # A partial pipe frame must not trigger the opposite resize.
                publish(1180, 1020, controls | can_expand)
                expect(p, "viewport 1180 1020")
                assert p.stdin.write(split[:8192]) == 8192
                root_click(win, 590, 510, left)
                assert actual_size() == (1920, 1040) and rgb(960, 520) == 0x556677
                assert p.stdin.write(split[8192:]) == len(split) - 8192
            with window_pixels(1180, 1020) as rgb:
                wait_for(lambda: rgb(590, 0) == 0x665544)
                assert rgb(590, 1019) == 0x998877
                # Reversing the request before the first frame must withdraw
                # the pending resize, release the input gate and its timer.
                publish(1920, 1040, controls | wide)
                expect(p, "viewport 1920 1040")
                publish(1180, 1020, controls | can_expand)
                expect(p, "viewport 1180 1020")
                root_click(win, 590, 510, left)
                expect(p, "down 590 510", "up 590 510")
                time.sleep(.68)
                assert actual_size() == (1180, 1020)
            # A driver alert can return QtCar to the right window before
            # X11 ever goes wide. The return bit must refresh even when
            # both host width changes coalesce into one property update.
            assist_return = 32
            for bit in (assist_return, 0):
                publish(1180, 1020, controls | bit)
                expect(p, "viewport 1180 1020")
                # Reacquire the redirected pixmap after the one-tick rebind.
                time.sleep(.06)
                with window_pixels(1180, 1020) as rgb:
                    wait_for(lambda: rgb(590, 0) == 0x665544)
                    assert rgb(590, 1019) == 0x998877
                    root_click(win, 590, 510, left)
                    expect(p, "down 590 510", "up 590 510")
                assert take_request() is None
            print("OK: driver alert rebind, right window pixels and touch")
            # No more video or X events. The poll deadline must still expire.
            start = time.monotonic()
            publish(1920, 1040, controls | wide)
            expect(p, "viewport 1920 1040")
            wait_for(lambda: actual_size() == (1920, 1040))
            assert .60 <= time.monotonic() - start < 1.2
            with window_pixels(1920, 1040) as rgb:
                check_split_fallback(rgb)
                assert p.stdin.write(hd) == len(hd)
                wait_for(lambda: rgb(1919, 520) == 0x664422)
                root_click(win, 1919, 1039, left)
                expect(p, "down 1919 1079", "up 1919 1079")
                assert pixel(source, 1919, 1079) == 0x998877
                paint_backing(0x224466)
                direct(0)
                wait_for(lambda: rgb(0, 520) == rgb(1919, 520) == 0x224466)

            # The VA writer may be partway through a new frame when the
            # minimized view returns directly to full width. The last area
            # notification still describes the previous full-screen frame.
            x11.XUnmapWindow(display, win)
            x11.XSync(display, False)
            invalid = 0xFF55BB
            paint_backing(invalid)
            paint_backing(0x775533, 1188, 1028)
            x11.XMapWindow(display, win)
            x11.XSync(display, False)
            expect(p, "viewport 1920 1040")  # Request one refresh, even for static video.
            # XComposite allocates a new window pixmap on Map. Reacquire it.
            with window_pixels(1920, 1040) as rgb:
                for flags in (wide, controls | wide):
                    publish(1920, 1040, flags)
                    assert next_event(p, .03) is None
                    assert actual_size() == (1920, 1040)
                    assert rgb(1180, 520) != invalid and rgb(1919, 520) != invalid
                # Only the completed frame may reveal the new pixels.
                paint_backing(0x6688AA)
                paint_backing(0x335577, 1188, 1028)
                direct(0)
                wait_for(lambda: rgb(0, 520) == 0x335577 and rgb(1919, 520) == 0x6688AA)
                for flags in (wide, controls | wide):
                    publish(1920, 1040, flags)
                    root_click(win, 1919, 1039, left)
                    expect(p, "down 1919 1079", "up 1919 1079")
                    assert rgb(0, 520) == 0x335577 and rgb(1919, 520) == 0x6688AA
            print("OK: full-screen remap, one static refresh and no unfinished VA pixels")
            # A direct X11 resize also reports the new size. The host still
            # supplies pointer coordinates in the 1920x1040 QtCar rectangle.
            sp.check_call(["xdotool", "windowsize", str(win), "1180", "1020"])
            expect(p, "viewport 1180 1020")
            direct(1)
            root_click(win, 960, 520, left)
            expect(p, "down 590 510", "up 590 510")
            print("OK: native split area, atomic resize, shared pixmap, timeout, reversal and touch")

        # A phone that stops responding after a successful compact frame
        # must not strand the user. Start the deadline at release, and never
        # spend a second timeout waiting for the frame after QtCar responds.
        publish(1180, 1020, controls | can_expand)
        with viewer("--qtcar-native", "--offscreen", "--layout", "--size", "1180x1020",
                    "--host-rect", "1180x1020+0+0", raw="1180x1020", name="AllPlayView") as (p, win):
            left = geometry(win)["X"]
            composite.XCompositeRedirectWindow(display, win, 0)
            x11.XSync(display, False)
            expect(p, "layout 1180 0", "viewport 1180 1020")
            assert p.stdin.write(split) == len(split)
            tag, xid, source = next_event(p).split()
            assert tag == b"surface" and int(xid) == win
            with window_pixels(1180, 1020) as rgb:
                wait_for(lambda: rgb(590, 0) == 0x665544)
                root_pointer(win, 4, 55, 749, left)
                expect(p, "viewport 1920 1040")
                time.sleep(.16)
                assert take_request() is None
                start = time.monotonic()
                root_pointer(win, 5, 55, 749, left)
                assert wait_for(take_request) == 1
                assert .60 <= time.monotonic() - start < 1.2
                assert actual_size() == (1180, 1020) and rgb(590, 0) == 0x665544
            start = time.monotonic()
            publish(1920, 1040, controls | wide)
            wait_for(lambda: actual_size() == (1920, 1040))
            assert time.monotonic() - start < .35
            with window_pixels(1920, 1040) as rgb:
                check_split_fallback(rgb)
                assert p.stdin.write(hd) == len(hd)
                wait_for(lambda: rgb(1919, 520) == 0x664422)
                root_click(win, 1919, 1039, left)
                expect(p, "down 1919 1079", "up 1919 1079")
                assert take_request() is None

                # A new source can replace the pixmap while QtCar still has
                # an unanswered resize request. It must be visible and accept
                # input immediately, even if QtCar never replies.
                root_click(win, 56, 765, left)
                expect(p, "viewport 1180 1020")
                host_message(win, b"_ALLPLAY_FRAME_V1", (int(source), 1, 1, 0, 0))
                assert wait_for(take_request) == 2
                assert p.stdin.write(data) == len(data)
                expect(p, "viewport 1920 1040")
                tag, xid, replacement = next_event(p).split()
                assert tag == b"surface" and int(xid) == win and replacement != source
                wait_for(lambda: rgb(960, 520) == 0x112233)
                root_click(win, 960, 520, left)
                expect(p, "down 590 510", "up 590 510")
                assert take_request() is None
            print("OK: lost shrink release, late UP and replacement while awaiting QtCar")
            print("OK: manual area preparation, grant, drag, cancel, revocation and single timeout")

        for mode, word in (("--qtcar-native", 1180 | 0x10000), ("--qtcar-native", 1920 | 0x20000),
                           ("--qtcar-native", 1920 | 0x1000000), ("--standalone", 1920 | 0x10000)):
            result = sp.run([sys.argv[1], mode, "--offscreen", "--layout", "--raw", "1180x1020",
                             "--size", "1180x1020", "--host-rect", "1180x1020+0+0"],
                            input=word.to_bytes(4, "little"), capture_output=True, timeout=3)
            assert result.returncode == 1 and b"Invalid layout frame width" in result.stderr
    finally:
        x11.XDeleteProperty(display, root, layout)
        x11.XDeleteProperty(display, root, request)
    print("OK: native QtCar controls, resize cancellation, bars, inverse touch, direct and raw video")


@contextmanager
def demo_viewer(executable, *options):
    size = "1180x1020"
    with viewer("--offscreen", "--size", size, "--host-rect", size + "+0+0",
                *options, raw=size) as (p, win):
        composite.XCompositeRedirectWindow(display, win, 0)
        x11.XSync(display, False)
        # The viewer sends touch events back through the demo's stdin.
        with sp.Popen([executable, "--input", *options], stdin=p.stdout, stdout=p.stdin) as demo:
            try:
                yield win, geometry(win)["X"]
                assert p.poll() is None and demo.poll() is None
            finally:
                demo.kill()


@contextmanager
def surface(win, width, height, *, color=None):
    # XComposite replaces the backing pixmap on every resize.
    def resized():
        fields = geometry(win)
        return (fields["WIDTH"], fields["HEIGHT"]) == (width, height)

    wait_for(resized)
    pixmap = composite.XCompositeNameWindowPixmap(display, win)

    def matches(x, y):
        rgb = pixel(pixmap, x, y)
        if color is not None:
            return rgb == color
        return rgb >> 16 < 135 and (rgb >> 8 & 255) > 200 and (rgb & 255) > 145

    try:
        yield matches
    finally:
        x11.XFreePixmap(display, pixmap)


def check_demo(executable):
    with demo_viewer(executable) as (win, left), surface(win, 1180, 1020) as teal:
        wait_for(lambda: teal(460, 856))
        root_click(win, 590, 856, left)
        wait_for(lambda: not teal(460, 856))
        dots = [(230, 310), (950, 310), (590, 520), (230, 730), (950, 730)]
        for x, y in dots:
            assert not teal(x + 30, y)
            root_click(win, x, y, left)
            wait_for(lambda: teal(x + 30, y))
        root_click(win, 945, 930, left)
        wait_for(lambda: all(not teal(x + 30, y) for x, y in dots))
        root_click(win, 146, 85, left)
        wait_for(lambda: teal(460, 856))
    print("OK: interactive demo, five targets, reset and return")


def check_layout(executable):
    # Check the wire format independently so an identical sizing bug at both
    # ends cannot hide a stretched image or a footer underneath the system bar.
    frames = sp.check_output([executable, "--input", "--layout"],
                             input=b"layout 1920 1\n", timeout=5)
    wide = 4 + 1180 * 1020 * 4
    assert int.from_bytes(frames[:4], "little") == 1180
    assert int.from_bytes(frames[wide:wide+4], "little") == 1920
    assert len(frames) == wide + 4 + 1920 * 1180 * 4
    assert max(frames[-100 * 1920 * 4:]) < 128  # Dark background only.
    del frames

    root = x11.XDefaultRootWindow(display)
    layout = x11.XInternAtom(display, b"_QEMU_CARPLAY_LAYOUT", False)
    request = x11.XInternAtom(display, b"_QEMU_CARPLAY_REQUEST", False)
    cardinal = 6  # XA_CARDINAL

    def publish(width, height, locked):
        values = (c.c_ulong * 3)(width, height, locked)
        x11.XChangeProperty(display, root, layout, cardinal, 32, 0, values, 3)
        x11.XSync(display, False)

    def take_request():
        kind, fmt, n, extra = c.c_ulong(), c.c_int(), c.c_ulong(), c.c_ulong()
        buf = c.c_void_p()
        assert x11.XGetWindowProperty(display, root, request, 0, 1, True, cardinal,
                                      c.byref(kind), c.byref(fmt), c.byref(n),
                                      c.byref(extra), c.byref(buf)) == 0
        if buf:
            try:
                assert (kind.value, fmt.value, n.value, extra.value) == (cardinal, 32, 1, 0)
                return c.c_ulong.from_address(buf.value).value
            finally:
                x11.XFree(buf)

    def drag(start_x, y, end_x, code):
        root_pointer(win, 4, start_x, y, left)
        root_pointer(win, 6, end_x, y, left)
        assert wait_for(take_request) == code  # Before release, even outside the left edge.
        root_pointer(win, 5, end_x, y, left)

    def check_edge(y):
        # Crossing the handle from QtCar's edge must produce neither touch
        # events nor resize requests. The first ordinary click is a barrier.
        for x, start_y in ((0, 300), (68, y), (99, y)):
            root_pointer(win, 4, x, start_y, left)
            root_pointer(win, 6, 150, y, left)
            root_pointer(win, 6, 220, y, left)
            root_pointer(win, 5, 220, y, left)
        root_click(win, 200, y, left)
        expect(p, "down 200 540", "up 200 540")
        assert take_request() is None
        for x in (2, 49):
            root_pointer(win, 4, x, y, left)
            root_pointer(win, 6, 155, y, left)
            root_pointer(win, 5, 270, y, left)
            assert wait_for(take_request) == 5
        for x, dx, dy in ((50, 200, 0), (0, 35, 0), (4, 150, 120)):
            root_pointer(win, 4, x, y, left)
            root_pointer(win, 6, x+dx, y+dy, left)
            root_pointer(win, 5, x+dx, y+dy, left)
        root_click(win, 200, y, left)
        expect(p, "down 200 540", "up 200 540")
        assert take_request() is None
        for x in (100, 199):
            root_click(win, x, y, left)
            assert wait_for(take_request) == 2

    try:
        # The demo's first frame is 1180 wide even when the host starts expanded.
        publish(1920, 1180, 0)
        with demo_viewer(executable, "--layout") as (win, left):
            assert wait_for(take_request) == 4
            with surface(win, 1920, 1180) as teal:
                wait_for(lambda: teal(830, 886))
                assert not teal(830, 991)  # The old vertically stretched button.
                root_click(win, 960, 886, left)
                wait_for(lambda: not teal(830, 886))
                root_click(win, 1690, 340, left)
                wait_for(lambda: teal(1720, 340))
                assert not teal(1719, 112)
                root_click(win, 1779, 115, left)
                assert wait_for(take_request) == 3
                publish(1920, 1180, 1)
                wait_for(lambda: teal(1719, 112))  # Lock icon turned teal.
                assert teal(154, 518) and not teal(72, 518)
                drag(150, 540, 220, 2)
            publish(1180, 1020, 1)
            with surface(win, 1180, 1020) as teal:
                wait_for(lambda: teal(980, 310))
                assert take_request() is None
                assert teal(64, 488)
                drag(68, 510, -15, 1)
            publish(1920, 1180, 1)
            with surface(win, 1920, 1180) as teal:
                wait_for(lambda: teal(1720, 340))
                # The selected disk has a native 49px radius along both axes.
                for dx, dy in ((1, 0), (0, 1), (-1, 0), (0, -1)):
                    assert teal(1690 + 46*dx, 340 + 46*dy)
                    assert not teal(1690 + 53*dx, 340 + 53*dy)
                assert take_request() is None
                root_click(win, 150, 540, left)
                assert wait_for(take_request) == 2
            # The 1040px QEMU viewport shows the same circles 20px higher.
            publish(1920, 1040, 1)
            with surface(win, 1920, 1040) as teal:
                wait_for(lambda: teal(1720, 320))
                for dx, dy in ((1, 0), (0, 1), (-1, 0), (0, -1)):
                    assert teal(1690 + 46*dx, 320 + 46*dy)
                    assert not teal(1690 + 53*dx, 320 + 53*dy)
                root_click(win, 960, 530, left)
                wait_for(lambda: teal(990, 530))
                root_click(win, 146, 95, left)
                wait_for(lambda: teal(830, 866))
                assert not teal(830, 810)
                root_click(win, 1779, 95, left)
                assert wait_for(take_request) == 3
                assert teal(154, 498) and not teal(72, 498)
                root_click(win, 150, 520, left)
                assert wait_for(take_request) == 2
                drag(150, 620, 220, 2)

            # The 104px native panel sits outside this viewport. Its entire
            # 1920x1080 source area fits at 1816/1920 scale starting at y=9.
            publish(1816, 1040, 1)
            with surface(win, 1816, 1040) as teal:
                wait_for(lambda: teal(785, 847))
                root_click(win, 908, 847, left)
                wait_for(lambda: not teal(785, 847))
                root_click(win, 1598, 331, left)
                wait_for(lambda: teal(1628, 331))
                for dx, dy in ((1, 0), (0, 1), (-1, 0), (0, -1)):
                    assert teal(1598 + 43*dx, 331 + 43*dy)
                    assert not teal(1598 + 50*dx, 331 + 50*dy)
                root_click(win, 1626, 115, left)  # Scaled lock icon.
                assert wait_for(take_request) == 3
                root_click(win, 142, 520, left)
                assert wait_for(take_request) == 2
                drag(142, 520, 180, 2)  # 38px here is 40px on the source.
            publish(1920, 1040, 1)
            with surface(win, 1920, 1040) as teal:
                wait_for(lambda: teal(1720, 320))
                assert not teal(1628, 331)

        # Encode the source row in the pixel value. QtCar supplies coordinates
        # local to the visible viewport, whose physical origin is (0, 60).
        size = "1180x1020"
        with viewer("--offscreen", "--layout", "--allplay", "--size", size,
                    "--host-rect", size + "+0+0", raw=size) as (p, win):
            assert wait_for(take_request) == 4
            expect(p, "layout 1920 1", "viewport 1920 1040")
            composite.XCompositeRedirectWindow(display, win, 0)
            x11.XSync(display, False)
            rows = b"".join((0x110000 + y).to_bytes(4, "little") * 1920 for y in range(1180))
            data = (1920).to_bytes(4, "little") + rows
            assert p.stdin.write(data) == len(data)
            left = geometry(win)["X"]
            wait_for(lambda: geometry(win)["HEIGHT"] == 1040)
            pixmap = composite.XCompositeNameWindowPixmap(display, win)
            try:
                wait_for(lambda: pixel(pixmap, 960, 0) == 0x110000 + 20)
                for y in (0, 519, 520, 1039):
                    assert pixel(pixmap, 960, y) == 0x110000 + y + 20
                    root_click(win, 960, y, left)
                    expect(p, f"down 960 {y+20}", f"up 960 {y+20}")
            finally:
                x11.XFreePixmap(display, pixmap)
            check_edge(520)
            # A panel change can land in the middle of a 1920x1180 frame.
            assert p.stdin.write(data[:4096]) == 4096
            publish(1816, 1040, 0)
            expect(p, "layout 1920 0", "viewport 1816 1040")
            assert p.stdin.write(data[4096:]) == len(data) - 4096
            wait_for(lambda: geometry(win)["WIDTH"] == 1816)
            pixmap = composite.XCompositeNameWindowPixmap(display, win)
            try:
                wait_for(lambda: pixel(pixmap, 908, 520) != 0)
                for y in (0, 8, 1031, 1039):
                    assert pixel(pixmap, 908, y) == 0
                    root_click(win, 908, y, left)
                for x, y in ((0, 9), (908, 520), (1815, 1030)):
                    sx, sy = x * 1920 // 1816, (y - 9) * 1920 // 1816
                    assert abs(pixel(pixmap, x, y) - (0x110000 + sy)) <= 1
                    root_click(win, x, y, left)
                    expect(p, f"down {sx} {sy}", f"up {sx} {sy}")
                assert take_request() is None
            finally:
                x11.XFreePixmap(display, pixmap)
            publish(1920, 1040, 0)
            expect(p, "viewport 1920 1040")
            assert p.stdin.write(data) == len(data)
            wait_for(lambda: geometry(win)["WIDTH"] == 1920)
            check_edge(520)
            publish(1920, 1180, 1)
            expect(p, "layout 1920 1", "viewport 1920 1180")
            assert p.stdin.write(data) == len(data)
            wait_for(lambda: geometry(win)["HEIGHT"] == 1180)
            check_edge(540)
            # AllPlay keeps its gear above the 100px system bar. The native
            # edge gesture still works while the settings page is open.
            with surface(win, 1920, 1180, color=0x21B667) as on:
                root_click(win, 1852, 1012, left)
                root_click(win, 1400, 316, left)
                wait_for(lambda: on(1400, 320))
                root_pointer(win, 4, 10, 540, left)
                root_pointer(win, 5, 210, 540, left)
                assert wait_for(take_request) == 5
            publish(1816, 1040, 1)
            expect(p, "viewport 1816 1040")
            assert p.stdin.write(data) == len(data)
            with surface(win, 1816, 1040, color=0x21B667) as on:
                wait_for(lambda: on(1348, 300))
                root_click(win, 404, 116, left)
                wait_for(lambda: not on(1348, 300))
                root_click(win, 908, 520, left)
                expect(p, "down 960 540", "up 960 540")
    finally:
        x11.XDeleteProperty(display, root, layout)
        x11.XDeleteProperty(display, root, request)
    print("OK: layout handshake, lock, drag, edge gestures, restored progress, 1040px crop, 1816px panel and inverse touch")


if __name__ == "__main__":
    if len(sys.argv) not in (2, 3) or not __debug__:
        sys.exit("Usage: python3 test_carplay_view.py ./carplay-view [./carplay-demo]")
    x11 = c.CDLL("libX11.so.6")
    composite = c.CDLL("libXcomposite.so.1")
    x11.XOpenDisplay.restype = x11.XGetImage.restype = c.c_void_p
    composite.XCompositeNameWindowPixmap.restype = c.c_ulong
    display = c.c_void_p(x11.XOpenDisplay(None))
    if not display:
        sys.exit("Run inside xvfb-run")

    with viewer("--host-rect", "1180x980+740+120") as (p, win):
        fields = geometry(win)
        assert [fields[k] for k in ("X", "Y", "WIDTH", "HEIGHT")] == [740, 120, 1180, 980]
        frame(p, win)
        move = ["mousemove", "--window", str(win)]
        sp.check_call(["xdotool", *move, "590", "40", "click", "1",
                       *move, "590", "490", "mousedown", "1",
                       *move, "295", "324", "mouseup", "1"])
        expect(p, "down 640 360", "move 320 180", "up 320 180")
        sp.check_call(["xdotool", "windowsize", str(win), "900", "360"])
        wait_for(lambda: pixel(win, 20, 180) == 0 and pixel(win, 450, 180) == 0x112233)
        sp.check_call(["xdotool", *move, "80", "180", "click", "1",
                       *move, "450", "180", "click", "1"])
        expect(p, "down 640 360", "up 640 360")
        p.stdin.close()
        assert p.wait(timeout=3) == 0 and not p.stdout.read()

    # A child lives inside its parent, even when the parent isn't at (0, 0).
    root = x11.XDefaultRootWindow(display)
    parent = x11.XCreateSimpleWindow(display, root, 20, 10, 1850, 1150, 0, 0, 0)
    x11.XMapWindow(display, parent)
    x11.XSync(display, False)
    for args in ([], ["--offscreen", "--host-rect", "100x100+0+0"],
                 ["--host-rect", "1180x980+740+120"]):
        assert sp.run([sys.argv[1], "--parent", hex(parent), *args],
                      capture_output=True, timeout=3).returncode in (1, 2)
    with viewer("--parent", hex(parent), "--host-rect", "1180x980+640+120") as (p, win):
        frame(p, win)
        # Parent-relative (1230,610) appears at screen (1250,620).
        sp.check_call(["xdotool", "mousemove", "1250", "620", "click", "1"])
        expect(p, "down 640 360", "up 640 360")
        x11.XDestroyWindow(display, parent)
        x11.XSync(display, False)
        assert p.wait(timeout=3) == 0

    with viewer("--offscreen", "--host-rect", "1180x980+740+120") as (p, win):
        left = geometry(win)["X"]
        assert left >= 1920
        composite.XCompositeRedirectWindow(display, win, 0)
        pixmap = composite.XCompositeNameWindowPixmap(display, win)
        x11.XSync(display, False)
        frame(p, pixmap)
        p.stdin.write(b"\x44\x55\x66\x00" * (1280 * 720))
        wait_for(lambda: pixel(pixmap, 590, 490) == 0x665544)
        root_click(win, 500, 610, left)  # Outside the host.
        root_click(win, 1330, 610, left)
        expect(p, "down 640 360", "up 640 360")
        host_touch(win, 1, 295, 245)
        host_touch(win, 2, 177, 162)
        host_touch(win, 4, 0, 0)
        expect(p, "down 640 360", "move 384 180", "cancel 384 180")
        x11.XFreePixmap(display, pixmap)
        p.stdin.write(b"incomplete frame")
        p.stdin.close()
        assert p.wait(timeout=3) > 0

    check_settings("--qtcar-native", "AllPlayView", 940)
    check_settings("--qtcar-native", "AllPlayView", 1020)
    check_settings("--standalone", "AllPlayLab", 1020)
    check_restore_settings()
    check_native_layout()
    if len(sys.argv) == 3:
        check_demo(sys.argv[2])
        check_layout(sys.argv[2])
    x11.XCloseDisplay(display)
    print("OK: X11 frames, letterbox, drag, resize, parent window, offscreen pixmap, root click, host touch, EOF")
