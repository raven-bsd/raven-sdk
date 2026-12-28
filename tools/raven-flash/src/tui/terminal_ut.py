# SPDX-License-Identifier: BSD-3-Clause
"""Drive the isolated Rust test on a private pseudo-terminal."""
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


def exercise(dismiss):
    master, slave = pty.openpty()
    fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 40, 120, 0, 0))
    shell = termios.tcgetattr(slave)
    child = subprocess.Popen(
        [sys.argv[1], "--exact", sys.argv[2], "--nocapture"],
        stdin=slave, stdout=slave, stderr=slave,
        env=dict(os.environ, RAVEN_TEST_PTY_CHILD="1", TERM="xterm-256color"),
    )
    transcript = bytearray()

    def wait_for(text):
        deadline = time.monotonic() + 8
        while text not in re.sub(rb"\x1b\[[0-9;?]*[a-zA-Z]", b"", transcript):
            left = deadline - time.monotonic()
            if left <= 0 or not select.select([master], [], [], left)[0]:
                raise AssertionError((text, re.sub(rb"\x1b\[[0-9;?]*[a-zA-Z]", b"", transcript).decode(errors="replace")[-5000:]))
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

    try:
        wait_for(b"Type the exact device path")
        assert not termios.tcgetattr(slave)[3] & termios.ICANON
        if dismiss is None:
            os.write(master, b"\x1b")
        else:
            os.write(master, b"/dev/testcard\r")
            wait_for(b"Image successfully written and verified")
            assert transcript.count(b"Type the exact device path") == 1
            assert not termios.tcgetattr(slave)[3] & (termios.ICANON | termios.ECHO)
            os.write(master, dismiss)
            wait_for(b"Destination")
            drain()
            os.write(master, b"q")
            drain(settle=0.05)
            os.write(master, b"y")
        status = child.wait(timeout=5)
        while select.select([master], [], [], 0)[0]:
            transcript.extend(os.read(master, 16384))
        assert status == 0, transcript[-1800:]
        assert termios.tcgetattr(slave) == shell
    finally:
        if child.poll() is None:
            child.kill()
            child.wait()
        os.close(master)
        os.close(slave)


for key in (None, b"\r", b"\x1b"):
    exercise(key)
