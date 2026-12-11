#!/usr/bin/env python3
"""Upload files from a drive the client redirects to a page's file chooser, through the file panel."""

import argparse
import hashlib
import json
from pathlib import Path
import queue
import re
import sys
import time
from urllib.parse import urlsplit

import e2e


SMALL = b"IronRDP client upload\n"
# Larger than one RDPDR read, so the copy takes several.
LARGE = bytes(range(256)) * 1024
# The file panel's rows at 1280x800: half the room below the toolbar holds nine 28-pixel rows under its header.
PANEL_TOP = 800 - (82 + 9 * 28)
FIRST_ROW = PANEL_TOP + 1 + 6 + 34 + 34 + 16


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

    def agent(self, *args, **kwargs):
        if args == ("daemon", "start"):
            args += ("--rdpdr-drive", "Up=" + str(self.client_drive))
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

    def open_chooser(self, name):
        offset = len(self.log())
        self.click(640, e2e.CHROME_HEIGHT + 80)
        self.wait_log("Page opened a file chooser drives=1 multiple=true", offset)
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
        # The drive, its root's only folder, then both files in it.
        offset = len(self.log())
        self.row(0)
        self.wait_log("Listed a client folder entries=1", offset)
        offset = len(self.log())
        self.row(0)
        self.wait_log("Listed a client folder entries=2", offset)
        self.row(0)
        self.row(1)
        self.expect("03-picked", [(900, FIRST_ROW, "e5f0fc"), (900, FIRST_ROW + 28, "cfe4fa")])
        offset = len(self.log())
        self.key(0x1c)
        uploaded = self.result("uploaded")
        expected = [
            {"name": "big.bin", "size": len(LARGE), "sha256": hashlib.sha256(LARGE).hexdigest()},
            {"name": "hello upload.txt", "size": len(SMALL), "sha256": hashlib.sha256(SMALL).hexdigest()},
        ]
        # oracle: the page reads the client's bytes under the client's names.
        if uploaded != expected:
            raise AssertionError("The page got {} instead of {}".format(uploaded, expected))
        self.wait_log("Uploaded client files to a page files=2", offset)
        self.content("04-uploaded", [(60, 240, "22cc88"), (640, 600, "204080")])
        staged = sorted(path.name for path in (self.profile / "uploads").rglob("*") if path.is_file())
        if staged != ["big.bin", "hello upload.txt"]:
            raise AssertionError("Unexpected staged copies: {}".format(staged))

        self.open_chooser("05-panel-again")
        self.key(0x01)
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
    parser.add_argument("--artifacts", default="server/browser/artifacts/uploads-e2e")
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
