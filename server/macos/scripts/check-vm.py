"""Check a running development VM listener with a dedicated, disconnected ironrdp-agent daemon."""

import argparse
import os
from pathlib import Path
import re
import subprocess
import tempfile
import time


SCRIPT = Path(__file__).resolve().with_name("parallels-vm.sh")
ROOT = SCRIPT.parents[3]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("mode", choices=["remoteapp", "desktop"])
    parser.add_argument("--endpoint", required=True)
    parser.add_argument("--agent", default="ironrdp-agent")
    args = parser.parse_args()

    def agent(*command):
        env = os.environ.copy()
        if command[0] == "connect":
            env["RDP_PASSWORD"] = (ROOT / "target/macos-server-dev/credentials").read_text().splitlines()[1]
        return subprocess.check_output(
            [args.agent, "--endpoint", args.endpoint, *command], text=True, env=env, timeout=20
        )

    def logs():
        return subprocess.check_output([SCRIPT, "logs"], text=True, timeout=30)

    if not re.search(r"^state: (Disconnected|Failed)$", agent("daemon", "status"), re.M):
        raise SystemExit("use a disconnected, dedicated daemon")
    previous = logs()
    expected = "Serving desktop" if args.mode == "desktop" else "Serving RemoteApp"
    if expected not in previous:
        raise SystemExit(f"expected {expected} in the managed listener log")

    with tempfile.TemporaryDirectory() as directory:
        def connect(mode):
            profile = Path(directory) / f"{mode}.rdp"
            env = {**os.environ, "IRONRDP_MODE": mode, "IRONRDP_ALIAS": "test-pattern",
                   "IRONRDP_NATIVE_PIXELS": "0", "IRONRDP_SHOW_CURSOR": "0", "IRONRDP_CLIPBOARD_TEXT": "0"}
            env.pop("IRONRDP_PUBLISH", None)
            profile.write_bytes(subprocess.check_output([SCRIPT, "profile"], env=env, timeout=15))
            options = ["--prop", "ironrdp_egfx:i:1"] if mode == "remoteapp" else []
            agent("connect", "--no-auto-start", "--no-prompt", "--rdp-file", str(profile), *options)

        connect("desktop" if args.mode == "remoteapp" else "remoteapp")
        for _ in range(50):
            status = agent("status")
            if "state: Failed" in status:
                break
            if "state: Connected" in status:
                agent("disconnect")
                raise SystemExit("wrong-mode client connected")
            time.sleep(0.2)
        reason = "Enhanced RemoteApp required" if args.mode == "remoteapp" else "desktop session required"
        if "state: Failed" not in status or reason not in logs()[len(previous):]:
            raise SystemExit(f"missing new server rejection: {reason}")
        print(f"Rejected wrong mode: {reason}")

        for attempt in (1, 2):
            connect(args.mode)
            try:
                frame = agent("wait-frame", "--after-frame", "0", "--timeout-ms", "10000")
                if "state: Connected" not in frame or not re.search(r"^frame: [1-9]\d*$", frame, re.M):
                    raise SystemExit("no initial frame")
                if args.mode == "remoteapp":
                    for _ in range(25):
                        if "IronRDP test pattern" in agent("rail", "windows"):
                            break
                        time.sleep(0.2)
                    else:
                        raise SystemExit("missing RemoteApp test window")
                print(f"{args.mode} connection {attempt}: fresh frame")
            finally:
                agent("disconnect")
            time.sleep(0.5)


if __name__ == "__main__":
    main()
