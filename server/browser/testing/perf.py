#!/usr/bin/env python3
"""Measure ironrdp-browser's frame rate, input latency and CPU use with the rdp-perf-fixture client.

Starts the server on perf.html, connects the fixture at 1920x1080 with AVC420, and prints one line per scenario
(idle, caret, typing, scroll, small and medium animations) with the client-side frame rate, input-to-frame latency,
and the CPU time the server's process tree used. Writes the same to <artifacts>/perf.json.
"""

import argparse
import http.server
import json
import os
from pathlib import Path
import ssl
import subprocess
import sys
import threading
import time
import uuid

from e2e import interrupt_server, server_process_options

HERE = Path(__file__).resolve().parent
parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("--server-bin", required=True, help="Server bundle built against patched CEF")
parser.add_argument("--client-bin", required=True, help="Path to the rdp-perf-fixture binary")
parser.add_argument("--artifacts", default="server/browser/artifacts/perf")
parser.add_argument("--label", default="", help="Name for this run in the summary")
args = parser.parse_args()
SERVER = Path(args.server_bin).resolve(strict=True)
CLIENT = Path(args.client_bin).resolve(strict=True)
ARTIFACTS = Path(args.artifacts).resolve() / ("run-" + uuid.uuid4().hex)
ARTIFACTS.mkdir(parents=True)


def cpu_seconds(main_pid):
    """Returns (whole tree, main process) CPU seconds of the server's processes."""
    if sys.platform == "win32":
        name = SERVER.name.replace("'", "''")
        script = (f"Get-CimInstance Win32_Process -Filter \"Name = '{name}'\" | "
                  "ForEach-Object { '{0} {1} {2}' -f $_.ProcessId, $_.UserModeTime, $_.KernelModeTime }")
        output = subprocess.run(["powershell", "-NoProfile", "-Command", script], capture_output=True, text=True,
                                check=True).stdout
        total = main = 0.0
        for line in output.splitlines():
            pid, user, kernel = (int(field) for field in line.split())
            seconds = (user + kernel) / 1e7
            total += seconds
            if pid == main_pid:
                main = seconds
        return total, main
    ticks = os.sysconf("SC_CLK_TCK")
    total = main = 0.0
    for entry in Path("/proc").iterdir():
        if not entry.name.isdigit():
            continue
        try:
            if Path(entry / "exe").resolve() != SERVER:
                continue
            fields = (entry / "stat").read_text().rsplit(")", 1)[1].split()
        except OSError:
            continue
        seconds = (int(fields[11]) + int(fields[12])) / ticks
        total += seconds
        if int(entry.name) == main_pid:
            main = seconds
    return total, main


class Handler(http.server.BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def do_GET(self):
        body = (HERE / "perf.html").read_bytes()
        self.send_response(200)
        self.send_header("Content-Type", "text/html")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)


http_server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
threading.Thread(target=http_server.serve_forever, daemon=True).start()
results = []
server = client = None
try:
    with (ARTIFACTS / "server.log").open("w") as server_log, (ARTIFACTS / "client.log").open("w") as client_log:
        server = subprocess.Popen(
            [str(SERVER), "--bind-addr", "127.0.0.1:0", "--url", f"http://localhost:{http_server.server_port}/",
             "--artifacts", str(ARTIFACTS)],
            stdout=server_log, stderr=subprocess.STDOUT, env={**os.environ, "RUST_LOG": os.environ.get("RUST_LOG", "info")},
            **server_process_options(),
        )
        deadline = time.monotonic() + 40
        while not (ARTIFACTS / "server.addr").exists():
            if server.poll() is not None:
                raise RuntimeError(f"server exited before readiness: {server.returncode}")
            if time.monotonic() >= deadline:
                raise TimeoutError("server did not become ready")
            time.sleep(0.1)
        port = (ARTIFACTS / "server.addr").read_text().strip().rsplit(":", 1)[1]
        (ARTIFACTS / "server.der").write_bytes(ssl.PEM_cert_to_DER_cert((ARTIFACTS / "server.pem").read_text()))
        client = subprocess.Popen(
            [str(CLIENT), port, str(ARTIFACTS / "server.der")],
            stdout=subprocess.PIPE, stderr=client_log, text=True,
            env={**os.environ, "RUST_LOG": "warn", "RDP_PERF_PASSWORD": (ARTIFACTS / "server.password").read_text()},
        )
        started = {}
        for line in client.stdout:
            line = line.strip()
            if line.startswith("BEGIN "):
                started[line[6:]] = (time.monotonic(), cpu_seconds(server.pid))
            elif line.startswith("END "):
                name = line[4:]
                wall0, (total0, main0) = started[name]
                total1, main1 = cpu_seconds(server.pid)
                started[name] = (time.monotonic() - wall0, total1 - total0, main1 - main0)
            elif line.startswith("RESULT "):
                result = json.loads(line[7:])
                wall, total, main = started[result["scenario"]]
                result["cpu_tree_pct"] = round(100 * total / wall, 1)
                result["cpu_main_pct"] = round(100 * main / wall, 1)
                results.append(result)
                latency = result["latency_ms"]
                interval = result["interval_ms"]
                print(f"{result['scenario']:>17}: {result['fps']:5.1f} fps, frame interval p50 {interval['p50']:6.1f} "
                      f"p95 {interval['p95']:6.1f} ms, latency p50 {latency['p50']:6.1f} p95 {latency['p95']:6.1f} "
                      f"max {latency['max']:6.1f} ms, unanswered {result['unanswered']:3}, "
                      f"CPU tree {result['cpu_tree_pct']:5.1f}% main {result['cpu_main_pct']:5.1f}%", flush=True)
        if client.wait(timeout=30) != 0:
            raise RuntimeError(f"perf client exited with {client.returncode}")
finally:
    if client is not None and client.poll() is None:
        client.kill()
    if server is not None and server.poll() is None:
        interrupt_server(server)
        try:
            server.wait(timeout=30)
        except subprocess.TimeoutExpired:
            server.kill()
    (ARTIFACTS / "perf.json").write_text(json.dumps({"label": args.label, "results": results}, indent=2))
    http_server.shutdown()
print(f"Artifacts: {ARTIFACTS}")
