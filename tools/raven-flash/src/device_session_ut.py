# SPDX-License-Identifier: BSD-3-Clause
"""Private-PTY check that the helper flushes queued repeats and waits for a fresh key."""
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


def main():
    master, slave = pty.openpty()
    fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 30, 100, 0, 0))
    shell = termios.tcgetattr(slave)
    # Queue held-key repeats before the helper flushes and starts listening.
    os.write(master, b"\r\r\r")
    child = subprocess.Popen(
        [sys.argv[1], "--exact", sys.argv[2], "--nocapture"],
        stdin=slave,
        stdout=slave,
        stderr=slave,
        env=dict(os.environ, RAVEN_TEST_HELPER_PTY_CHILD="1", TERM="xterm-256color"),
    )
    transcript = bytearray()

    def clean():
        return ANSI.sub(b"", transcript)

    def wait_for(text, timeout=10):
        deadline = time.monotonic() + timeout
        while text not in clean():
            left = deadline - time.monotonic()
            if left <= 0 or not select.select([master], [], [], left)[0]:
                raise AssertionError(
                    (text, clean().decode(errors="replace")[-4000:])
                )
            transcript.extend(os.read(master, 16384))

    def drain(seconds=0.3):
        deadline = time.monotonic() + seconds
        while time.monotonic() < deadline:
            left = deadline - time.monotonic()
            if select.select([master], [], [], max(0.0, left))[0]:
                transcript.extend(os.read(master, 16384))

    try:
        wait_for(b"PTY_READY")
        drain(0.35)
        assert b"FLASH_STARTED" not in clean(), (
            "queued repeats must be flushed before the helper lists",
            clean().decode(errors="replace")[-2000:],
        )
        # The fresh activation plus extra repeats: only one session may start.
        os.write(master, b"\r\r\r")
        wait_for(b"FLASH_WRITTEN")
        status = child.wait(timeout=8)
        while select.select([master], [], [], 0)[0]:
            transcript.extend(os.read(master, 16384))
        assert status == 0, clean().decode(errors="replace")[-4000:]
        assert clean().count(b"FLASH_STARTED") == 1, clean().decode(errors="replace")[-4000:]
        assert termios.tcgetattr(slave) == shell, "terminal mode was not restored"
    finally:
        if child.poll() is None:
            child.kill()
            child.wait()
        os.close(master)
        os.close(slave)


main()
