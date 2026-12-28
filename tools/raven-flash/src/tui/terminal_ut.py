# SPDX-License-Identifier: BSD-3-Clause
"""Drive the complete fake-session TUI flow on a private pseudo-terminal."""
import fcntl
import os
import pty
import re
import select
import struct
import subprocess
import sys
import termios
import time

ANSI = re.compile(rb"\x1b\[[0-9;?]*[a-zA-Z]")
WARNING = b"Writing will erase the installation on /dev/testcard."


def exercise(scenario, body):
    master, slave = pty.openpty()
    fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 40, 120, 0, 0))
    shell = termios.tcgetattr(slave)
    child = subprocess.Popen(
        [sys.argv[1], "--exact", sys.argv[2], "--nocapture"],
        stdin=slave,
        stdout=slave,
        stderr=slave,
        env=dict(
            os.environ,
            RAVEN_TEST_PTY_CHILD="1",
            RAVEN_TEST_PTY_SCENARIO=scenario,
            TERM="xterm-256color",
        ),
    )
    transcript = bytearray()

    def clean():
        return ANSI.sub(b"", transcript)

    def wait_for(text):
        deadline = time.monotonic() + 15
        while text not in clean():
            left = deadline - time.monotonic()
            if left <= 0 or not select.select([master], [], [], left)[0]:
                raise AssertionError(
                    (scenario, text, clean().decode(errors="replace")[-6000:])
                )
            transcript.extend(os.read(master, 16384))

    def drain(settle=0.1, limit=2.0):
        deadline = time.monotonic() + limit
        quiet_since = None
        while time.monotonic() < deadline:
            if select.select([master], [], [], 0.05)[0]:
                transcript.extend(os.read(master, 16384))
                quiet_since = None
            else:
                quiet_since = quiet_since or time.monotonic()
                if time.monotonic() - quiet_since >= settle:
                    break

    def send(data):
        os.write(master, data)
        drain(settle=0.06, limit=0.6)

    try:
        wait_for(b"/dev/testcard")
        # Tab focuses Destination; Enter explicitly selects the card and moves
        # focus to Flash without starting a write.
        send(b"\t")
        send(b"\r")
        body(wait_for, send)
        assert b"Type the exact device path" not in clean()
        assert b"Confirm destination" not in clean()
        # Quit from the still-usable dashboard through the default-No modal.
        send(b"q")
        send(b"y")
        status = child.wait(timeout=8)
        while select.select([master], [], [], 0)[0]:
            transcript.extend(os.read(master, 16384))
        assert status == 0, (scenario, transcript[-2500:])
        assert termios.tcgetattr(slave) == shell, (scenario, "terminal mode not restored")
    finally:
        if child.poll() is None:
            child.kill()
            child.wait()
        os.close(master)
        os.close(slave)


def happy(wait_for, send):
    wait_for(WARNING)
    assert ANSI.sub(b"", b"") == b""
    send(b"\r")
    wait_for(b"Image successfully written and verified")
    send(b"\x1b")  # Done -> dashboard
    wait_for(b"Destination")


def auth_refusal(wait_for, send):
    wait_for(b"authorization refused in fixture")
    send(b"\x1b")  # dismiss failure result modal
    wait_for(b"Destination")


def helper_disconnect(wait_for, _send):
    wait_for(b"simulated helper disconnect")


def cancel(wait_for, send):
    wait_for(WARNING)
    send(b"\x1b")
    wait_for(b"Flash cancelled")


def transfer_fail(wait_for, send):
    wait_for(WARNING)
    send(b"\r")
    wait_for(b"simulated helper disconnect during verification")
    wait_for(b"Deployment failed")
    send(b"\x1b")  # dismiss failed result screen
    wait_for(b"Destination")


for scenario, body in [
    ("happy", happy),
    ("auth-refusal", auth_refusal),
    ("helper-disconnect", helper_disconnect),
    ("cancel", cancel),
    ("transfer-fail", transfer_fail),
]:
    exercise(scenario, body)
