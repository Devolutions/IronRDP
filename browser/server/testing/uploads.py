#!/usr/bin/env python3
"""Upload files from a drive the client redirects to a page's file chooser, through the file panel."""

import argparse
import hashlib
import json
from pathlib import Path
import queue
import os
import re
import stat
import sys
import unicodedata
import time
from urllib.parse import urlsplit

import e2e


SMALL = b"IronRDP client upload\n"
# Larger than one RDPDR read, so the copy takes several.
LARGE = bytes(range(256)) * 1024
# The file panel's rows at 1280x800: half the room below the toolbar holds nine 28-pixel rows under its header.
PANEL_TOP = 800 - (82 + 9 * 28)
FIRST_ROW = PANEL_TOP + 1 + 6 + 34 + 34 + 16
# Scancodes the panel takes.
HOME, DOWN, SPACE, ENTER, ESCAPE = 0xE047, 0xE050, 0x39, 0x1C, 0x01


class UploadHandler(e2e.FixtureHandler):
    def do_POST(self):
        path = urlsplit(self.path).path
        body = self.rfile.read(int(self.headers.get("Content-Length", "0")))
        if path == "/uploaded":
            self.server.results.put(("uploaded", json.loads(body)))
        elif path == "/cancelled":
            self.server.results.put(("cancelled", None))
        else:
            self.send_error(404)
            return
        self.send_response(204)
        self.end_headers()


class UploadRunner(e2e.Runner):
    fixture_handler = UploadHandler

    def __init__(self, args):
        super().__init__(args)
        self.client_drive = self.artifacts / "client-drive"
        (self.client_drive / "Docs").mkdir(parents=True)
        (self.client_drive / "Docs" / "hello upload.txt").write_bytes(SMALL)
        (self.client_drive / "Docs" / "big.bin").write_bytes(LARGE)
        # The agent redirects whole volumes, and the drive backend follows no reparse point (so no subst letter),
        # so the client drive is the volume holding this run's folder, which the panel walks down to.
        self.volume = Path(self.client_drive.anchor)
        self.report["client_volume"] = str(self.volume)

    def agent(self, *args, **kwargs):
        if args == ("daemon", "start"):
            if sys.platform != "win32":
                raise RuntimeError("The agent redirects drives only on Windows")
            args += ("--rdpdr-drive", "Up=" + str(self.volume))
        return super().agent(*args, **kwargs)

    def log(self):
        path = self.artifacts / self.report["servers"][-1]["artifacts"] / "server.log"
        return re.sub(r"\x1b\[[0-9;]*m", "", path.read_text(encoding="utf-8"))

    def wait_log(self, marker, offset):
        deadline = time.monotonic() + e2e.TIMEOUT
        while time.monotonic() < deadline:
            for line in self.log()[offset:].splitlines():
                if marker in line:
                    return line
            time.sleep(0.02)
        raise AssertionError("Missing server log line: " + marker)

    def result(self, expected):
        try:
            kind, value = self.http.results.get(timeout=e2e.TIMEOUT)
        except queue.Empty:
            raise AssertionError("The page reported no " + expected) from None
        if kind != expected:
            raise AssertionError("The page reported {} instead of {}".format(kind, expected))
        return value

    def row(self, index):
        self.click(640, FIRST_ROW + 28 * index)

    @staticmethod
    def listing(directory):
        """The panel's rows for `directory`: no hidden or system entries, folders first, then names ignoring case."""
        rows = []
        with os.scandir(directory) as entries:
            for entry in entries:
                attributes = entry.stat(follow_symlinks=False).st_file_attributes
                if attributes & (stat.FILE_ATTRIBUTE_HIDDEN | stat.FILE_ATTRIBUTE_SYSTEM):
                    continue
                name = entry.name
                if (len(name.encode("utf-16-le")) > 510 or "/" in name or "\\" in name
                        or any(unicodedata.category(ch) == "Cc" for ch in name)):
                    continue
                rows.append((not attributes & stat.FILE_ATTRIBUTE_DIRECTORY, name.lower(), name))
        return [name for _, _, name in sorted(rows)]

    def enter_folder(self, index, directory):
        """Focus row `index`, open it, and wait for the panel to list `directory`."""
        offset = len(self.log())
        self.key(HOME)
        for _ in range(index):
            self.key(DOWN)
        self.key(ENTER)
        line = self.wait_log("Listed a client folder", offset)
        expected = len(self.listing(directory))
        if "entries={}".format(expected) not in line:
            raise AssertionError("The panel listed {} where {} has {} entries".format(line, directory, expected))

    def open_chooser(self, name):
        offset = len(self.log())
        self.click(640, e2e.CHROME_HEIGHT + 80)
        self.wait_log("File panel opened drives=1 mode=OpenMultiple", offset)
        self.expect(name, [(640, 790, "ffffff")])

    def run(self):
        self.start_fixture()
        self.http.results = queue.Queue()
        self.daemon_started = True
        self.agent("daemon", "start")
        endpoint = self.start_server("uploads")
        offset = len(self.log())
        self.connect(endpoint)
        self.wait_log("Client drive announced for uploads", offset)
        self.shortcut(0x26)
        self.agent("type-unicode", "--text", self.base_url + "uploads.html")
        self.key(0x1c)
        self.content("01-page", [(60, 240, "ff8800"), (640, 600, "204080")])

        self.open_chooser("02-panel-drives")
        # The drive, then each folder down to the client folder's Docs, then both files in it.
        self.enter_folder(0, self.volume)
        directory = self.volume
        for name in (self.client_drive / "Docs").relative_to(self.volume).parts:
            index = self.listing(directory).index(name)
            directory = directory / name
            self.enter_folder(index, directory)
        self.key(HOME)
        self.key(SPACE)
        self.key(DOWN)
        self.key(SPACE)
        self.expect("03-picked", [(900, FIRST_ROW, "cfe4fa"), (900, FIRST_ROW + 28, "cfe4fa"), (900, FIRST_ROW + 56, "ffffff")])
        offset = len(self.log())
        self.key(ENTER)
        uploaded = self.result("uploaded")
        expected = [
            {"name": "big.bin", "size": len(LARGE), "sha256": hashlib.sha256(LARGE).hexdigest()},
            {"name": "hello upload.txt", "size": len(SMALL), "sha256": hashlib.sha256(SMALL).hexdigest()},
        ]
        # oracle: the page reads the client's bytes under the client's names.
        if uploaded != expected:
            raise AssertionError("The page got {} instead of {}".format(uploaded, expected))
        self.wait_log("Uploaded what a page's chooser picked paths=2", offset)
        self.content("04-uploaded", [(60, 240, "22cc88"), (640, 600, "204080")])
        staged = sorted(path.name for path in (self.profile / "uploads").rglob("*") if path.is_file())
        if staged != ["big.bin", "hello upload.txt"]:
            raise AssertionError("Unexpected staged copies: {}".format(staged))

        self.open_chooser("05-panel-again")
        self.key(ESCAPE)
        self.result("cancelled")
        self.content("06-cancelled", [(60, 240, "8800ff"), (640, 600, "204080")])

        # oracle: mutant keeping client files after the client disconnects.
        self.agent("disconnect")
        deadline = time.monotonic() + e2e.TIMEOUT
        while any(path.is_file() for path in (self.profile / "uploads").rglob("*")):
            if time.monotonic() >= deadline:
                raise AssertionError("Staged uploads outlived the connection")
            time.sleep(0.1)
        # The client's own files are untouched.
        if (self.client_drive / "Docs" / "big.bin").read_bytes() != LARGE:
            raise AssertionError("The upload changed a client file")
        self.report["upload_checks"] = ["multiple-files", "cancel", "staged-copies-removed-on-disconnect"]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--server-bin", required=True)
    parser.add_argument("--agent", required=True)
    parser.add_argument("--artifacts", default="browser/server/artifacts/uploads-e2e")
    args = parser.parse_args()
    runner = UploadRunner(args)
    print("Artifacts: " + str(runner.artifacts), flush=True)
    failed = False
    try:
        runner.run()
    except Exception as error:
        runner.report["error"] = "{}: {}".format(type(error).__name__, error)
        print(runner.report["error"], file=sys.stderr)
        failed = True
    finally:
        if runner.cleanup():
            failed = True
        runner.report["passed"] = not failed
        (runner.artifacts / "report.json").write_text(
            json.dumps(runner.report, indent=2) + "\n", encoding="utf-8")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
