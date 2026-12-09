#!/usr/bin/env python3
"""Check that the browser sends nothing while idle and only small chrome changes otherwise.

Drives the server headless through an isolated ironrdp-agent daemon, reads the agent's frame numbers and the server's
composition counters (IRONRDP_BROWSER_CHROME_STATS), and fails when an idle desktop produces a frame or chrome damage,
or when a hover, the loading spinner or a focused address field damage more than they show.
"""

import argparse
import json
import re
import sys
import time

import e2e
from e2e import CHROME_HEIGHT, TIMEOUT

STATS = re.compile(r"composes=(\d+) frames_sent=(\d+) chrome_renders=(\d+) chrome_damaged=(\d+) "
                   r"chrome_rects=(\d+) chrome_pixels=(\d+)")
STAT_NAMES = ("composes", "frames_sent", "chrome_renders", "chrome_damaged", "chrome_rects", "chrome_pixels")
CONTENT = (640, CHROME_HEIGHT + 400)
BACK = (23, 63)
ADDRESS = (400, 63)


class SlowFixtureHandler(e2e.FixtureHandler):
    """Serves slow.html after a delay, so the tab loads long enough to watch the spinner."""

    def do_GET(self):
        if self.path.startswith("/slow.html"):
            time.sleep(4)
            self.path = "/idle.html"
        super().do_GET()


class IdleRunner(e2e.Runner):
    fixture_handler = SlowFixtureHandler

    def __init__(self, args):
        super().__init__(args)
        self.env["IRONRDP_BROWSER_CHROME_STATS"] = "1"
        self.idle_seconds = args.idle_seconds
        self.report["measurements"] = self.measurements = []

    def navigate(self, page):
        self.shortcut(0x26)
        self.agent("type-unicode", "--text", self.base_url + page)
        self.key(0x1c)

    def frame(self):
        match = re.search(r"^frame: (\d+)$", self.agent("status"), re.M)
        return int(match.group(1)) if match else 0

    def stats_lines(self):
        log = (self.artifacts / "first" / "server.log").read_text(encoding="utf-8", errors="replace")
        return STATS.findall(re.sub(r"\x1b\[[0-9;]*m", "", log))

    def next_stats(self):
        """Waits for the server's next counter line, so the reading is no older than the call."""
        seen = len(self.stats_lines())
        deadline = time.monotonic() + TIMEOUT
        while time.monotonic() < deadline:
            found = self.stats_lines()
            if len(found) > seen:
                return dict(zip(STAT_NAMES, map(int, found[-1])))
            time.sleep(0.1)
        raise RuntimeError("The server logged no composition stats")

    def quiet(self, seconds=3):
        """Waits until no frame comes for `seconds`, so a measurement starts from rest; returns the frames waited out."""
        first = frame = self.frame()
        deadline = time.monotonic() + TIMEOUT
        while time.monotonic() < deadline:
            result = self.agent_result("wait-frame", "--after-frame", str(frame),
                                       "--timeout-ms", str(int(seconds * 1000)), timeout=seconds + TIMEOUT)
            if "frame wait timed out" in result.stdout:
                return frame - first
            frame = self.frame()
        raise AssertionError("Frames kept coming for {} s".format(TIMEOUT))

    def measure(self, name, action, settle=1.0):
        """Runs `action`, waits `settle` seconds, and records the frames and counters it caused."""
        settling = self.quiet()
        stats = self.next_stats()
        frame = self.frame()
        started = time.monotonic()
        action()
        time.sleep(settle)
        after_frame = self.frame()
        after = self.next_stats()
        result = {"name": name, "seconds": round(time.monotonic() - started, 1),
                  "frames": after_frame - frame, "frames_before_rest": settling}
        result.update({key: after[key] - stats[key] for key in STAT_NAMES})
        if result["chrome_rects"]:
            result["pixels_per_rect"] = result["chrome_pixels"] // result["chrome_rects"]
        self.measurements.append(result)
        print(json.dumps(result), flush=True)
        return result

    def expect_no_frame(self, seconds):
        """Waits `seconds` for a frame newer than the current one, which must not come."""
        frame = self.frame()
        result = self.agent_result("wait-frame", "--after-frame", str(frame),
                                   "--timeout-ms", str(int(seconds * 1000)), timeout=seconds + TIMEOUT)
        if "frame wait timed out" not in result.stdout:
            raise AssertionError("A frame came while idle: " + result.stdout.strip())
        return frame

    def run(self):
        self.start_fixture()
        self.daemon_started = True
        self.agent("daemon", "start")
        self.connect(self.start_server("first"))
        self.navigate("idle.html")
        self.content("idle-page", [(140, 100, "ff0000"), (380, 100, "0000ff"), (620, 100, "00ff00")])
        self.agent("mouse-move", "--x", str(CONTENT[0]), "--y", str(CONTENT[1]))

        # Idle: no frame for the whole window, and the chrome draws nothing.
        idle = self.measure("idle", lambda: self.expect_no_frame(self.idle_seconds), settle=0)
        assert idle["frames"] == 0 and idle["frames_sent"] == 0, idle
        assert idle["chrome_damaged"] == 0 and idle["chrome_rects"] == 0, idle

        # Pointer moves over the page reach the page, not the chrome.
        def sweep():
            for step in range(60):
                self.agent("mouse-move", "--x", str(100 + step * 15), "--y", str(CHROME_HEIGHT + 200 + step * 5))
        moves = self.measure("page-moves", sweep)
        assert moves["chrome_damaged"] == 0, moves

        # A hover and a leave damage the button, twice, and then nothing follows.
        def hover():
            self.agent("mouse-move", "--x", str(BACK[0]), "--y", str(BACK[1]))
            time.sleep(1)
            self.agent("mouse-move", "--x", str(CONTENT[0]), "--y", str(CONTENT[1]))
        hovered = self.measure("hover", hover)
        assert hovered["chrome_damaged"] == 2, hovered
        assert hovered["chrome_pixels"] <= 2 * 48 * 48, hovered
        self.expect_no_frame(5)

        # A focused address field with its caret shown changes nothing while nobody types.
        def focus():
            self.click(*ADDRESS)
            self.click(*ADDRESS)
            self.agent("mouse-move", "--x", str(CONTENT[0]), "--y", str(CONTENT[1]))
            time.sleep(1)
            self.expect_no_frame(10)
            # Clicking the page blurs the field.
            self.click(*CONTENT)
        self.measure("focused-address", focus)
        self.expect_no_frame(5)

        # The spinner runs while the slow page loads, damages only itself, and stops with the load.
        spinner = self.measure("loading", lambda: self.navigate("slow.html"), settle=6)
        steps = spinner["chrome_damaged"]
        assert steps >= 10, spinner
        assert spinner["pixels_per_rect"] <= 32 * 32 * 4, spinner
        self.expect_no_frame(10)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--server-bin", required=True)
    parser.add_argument("--agent", required=True)
    parser.add_argument("--artifacts", "--output", default="server/browser/artifacts/idle")
    parser.add_argument("--idle-seconds", type=float, default=30)
    args = parser.parse_args()
    runner = IdleRunner(args)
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
            json.dumps(runner.report, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
