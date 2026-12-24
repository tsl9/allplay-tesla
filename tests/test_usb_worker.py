"""Run the actual background loop with no dependency on a live service or USB."""
import fcntl
import json
import os
from pathlib import Path
import signal
import subprocess
import sys
import tempfile
import time

from test_usb_export import fixture, verify


def wait_for(check):
    end = time.monotonic() + 8
    while time.monotonic() < end:
        result = check()
        if result:
            return result
        time.sleep(0.05)
    raise AssertionError(f"timed out waiting for {check!r}")


def exercise(program, tmp):
    firmware = tmp / "firmware"
    files = fixture(firmware)
    output = tmp / "usb/allplay-debug"
    manifest = output / "manifest.json"
    run = firmware / "run"
    run.mkdir()
    lock = run / "allplay-usb.lock"
    log = run / "allplay-usb.log"
    base = firmware / "tmp/allplay-tesla"
    base.mkdir(parents=True)
    names = ["restart_media.log", "rootd.log", "rootd-inject.log", "supervisor.log", "extra.log"]
    for name in names:
        (base / name).write_text(f"startup {name}\n")
    (base / "phone-state").mkdir()
    (base / "phone-state/private.log").write_text("not an application log")
    (base / "link.log").symlink_to("phone-state/private.log")
    (base / "bluetooth.log").write_text("untrusted duplicate")
    (base / "rootd.log.1").write_text("archived")
    service = firmware / "var/log/qtcar"
    service.mkdir(parents=True)
    current = service / "current"
    current.write_bytes(b"all QtCar lines\nAllPlay: started\n" + b"line\n" * 30000)
    (service / "archived").write_text("rotated")
    logs = output / "logs"
    bluetooth = logs / "bluetooth.log"
    (firmware / "var/run").symlink_to("/run")
    (run / "btd").mkdir()
    (run / "btd-rear").mkdir()
    front = run / "btd/bt-front"
    front.write_text("hci1\n")
    (run / "btd-rear/bt-rear").write_text("hci0")
    interface = firmware / "sys/class/bluetooth/hci0/device"
    interface.mkdir(parents=True)
    (interface / "uevent").write_text("DRIVER=btusb\nPRODUCT=a12/1/8801\n"
                                      "SERIAL=secret\nADDRESS=AA:BB:CC:DD:EE:FF\n")
    hardware = ("sysfs seat=front hci=hci1 driver=unknown usb_vid=unknown usb_pid=unknown usb_revision=unknown\n"
                "sysfs seat=rear hci=hci0 driver=btusb usb_vid=0x0A12 usb_pid=0x0001 usb_revision=0x8801\n")
    unavailable = "allplay runtime=unavailable\n"
    snapshot = run / "allplay-rootd.bluetooth"
    runtime = ("allplay selected=front controller=hci1 advertising=yes attempts=0 fallback=no\n"
               "front service=available hardware=19776 software=5.77 patch=warm running=0x4D41\n"
               "rear service=available hardware=331 software=5.77\n")

    def launch():
        subprocess.run([program, "--background"], cwd=tmp, check=True, timeout=4)

    def completed():
        return manifest.exists() and json.loads(manifest.read_text())["complete"]

    launch()
    pid = wait_for(lambda: int(lock.read_text().strip() or "0"))
    assert pid > 1
    try:
        # The launching process has exited. Starting rootd again must not
        # create a second exporter. There is no drive yet.
        launch()
        assert int(lock.read_text()) == pid and not output.exists()
        qtcar = firmware / "usr/tesla/UI/bin/QtCar"
        qtcar.unlink()
        output.parent.mkdir()
        wait_for(manifest.exists)
        verify(output, files, missing="QtCar")
        wait_for(lambda: (logs / "qtcar.log").exists())
        assert {p.name for p in logs.iterdir()} == {*names, "qtcar.log", "allplay-usb.log", "bluetooth.log"}
        assert bluetooth.read_text() == hardware + unavailable
        assert (logs / "qtcar.log").read_bytes() == current.read_bytes()
        for name in names:
            assert (logs / name).read_bytes() == (base / name).read_bytes()
        before = (logs / "rootd.log").stat()
        with (base / "rootd.log").open("a") as f:
            f.write("new entry\n")
        wait_for(lambda: (logs / "rootd.log").read_text().endswith("new entry\n"))
        assert before.st_ino == (logs / "rootd.log").stat().st_ino
        qtcar.write_bytes(files["QtCar"])
        wait_for(completed)
        verify(output, files)
        # A live daemon can appear or change versions after manifest completion.
        with snapshot.open("w+") as held:
            snapshot.chmod(0o640)
            fcntl.lockf(held, fcntl.LOCK_EX)

            def publish(value):
                held.seek(0)
                held.write(value)
                held.truncate()
                held.flush()

            publish(runtime)
            wait_for(lambda: bluetooth.read_text() == hardware + runtime)
            newer = runtime.replace("5.77", "6.02")
            publish(newer)
            wait_for(lambda: bluetooth.read_text() == hardware + newer)
            publish(newer + "ADDRESS=AA:BB:CC:DD:EE:FF\n")
            wait_for(lambda: bluetooth.read_text() == hardware + unavailable)
            publish(runtime)
            wait_for(lambda: bluetooth.read_text() == hardware + runtime)
            snapshot.rename(run / "alternate")
            snapshot.symlink_to("alternate")
            wait_for(lambda: bluetooth.read_text() == hardware + unavailable)
            snapshot.unlink()
            (run / "alternate").rename(snapshot)
            wait_for(lambda: bluetooth.read_text() == hardware + runtime)
        # Losing the writer lock invalidates the old state even if its file survives.
        wait_for(lambda: bluetooth.read_text() == hardware + unavailable)
        bt_mtime = bluetooth.stat().st_mtime_ns
        # Sync continues after completion. Both rotation and truncation
        # replace the output. Unchanged files stay untouched.
        before = (logs / "rootd.log").stat()
        current.rename(service / "previous")
        current.write_text("fresh service log\n")
        (base / "supervisor.log").write_text("short")
        (logs / "extra.log").unlink()
        (logs / "extra.log").symlink_to(base / "phone-state/private.log")
        wait_for(lambda: (logs / "qtcar.log").read_text() == "fresh service log\n")
        wait_for(lambda: (logs / "supervisor.log").read_text() == "short")
        assert (logs / "rootd.log").stat().st_mtime_ns == before.st_mtime_ns
        assert bluetooth.stat().st_mtime_ns == bt_mtime
        assert (base / "phone-state/private.log").read_text() == "not an application log"
        assert log.read_text().count("export complete") == 1
        bluetooth.unlink()
        bluetooth.symlink_to(base / "phone-state/private.log")
        front.write_text("hci1/../../secret")
        (output / "QtCar").unlink()
        wait_for(lambda: (output / "QtCar").exists() and completed())
        verify(output, files)
        current.write_text("after symlink\n")
        wait_for(lambda: (logs / "qtcar.log").read_text() == "after symlink\n")
        assert bluetooth.is_symlink() and bluetooth.read_text() == "not an application log"
        # Quickly swap in an older directory under the same simulated id.
        other = tmp / "other/allplay-debug"
        other.mkdir(parents=True)
        (other / "manifest.json").write_text('{"complete":true}')
        output.parent.rename(tmp / "ejected")
        other.parent.rename(output.parent)
        wait_for(lambda: (output / "SHA256SUMS").exists() and completed())
        wait_for(lambda: (logs / "qtcar.log").exists())
        assert bluetooth.read_text() == hardware.replace("hci=hci1", "hci=unknown") + unavailable
        verify(output, files)
        assert log.read_text().count("waiting for writable") == 1
    finally:
        os.kill(pid, signal.SIGTERM)
        with lock.open() as fd:
            def released():
                try:
                    fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
                    return True
                except BlockingIOError:
                    return False
            wait_for(released)


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as directory:
        exercise(Path(sys.argv[1]).resolve(), Path(directory))
    print("PASS USB single worker, later insertion, partial retry and remount")
