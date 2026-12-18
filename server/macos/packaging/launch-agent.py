"""Print a per-user LaunchAgent for an existing macOS server installation."""

import argparse
import os
from pathlib import Path
import plistlib
import sys


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("directory", type=Path, help="directory containing the app, credentials and tls/")
    parser.add_argument("--desktop", action="store_true")
    parser.add_argument("--publish", action="append", default=[], metavar="ALIAS=BUNDLE_ID")
    parser.add_argument("--publish-launcher", action="store_true", help="allow launching any Mac app")
    args = parser.parse_args()
    if args.desktop == bool(args.publish or args.publish_launcher):
        parser.error("choose --desktop or at least one of --publish and --publish-launcher")
    directory = args.directory.resolve()
    app = directory / "IronRDPMacServer.app"
    binary = app / "Contents/MacOS/ironrdp-macos-server"
    cert = directory / "tls/cert.pem"
    key = directory / "tls/key.pem"
    credentials = directory / "credentials"
    for path in (binary, app / "Contents/Info.plist", cert, key, credentials):
        if not path.is_file() or not os.access(path, os.R_OK):
            parser.error(f"missing or unreadable file: {path}")
    if not os.access(binary, os.X_OK):
        parser.error(f"not executable: {binary}")
    for path in (credentials, key):
        metadata = path.stat()
        if metadata.st_uid != os.getuid() or metadata.st_mode & 0o077:
            parser.error(f"expected a private file owned by the current user: {path}")
    command = [
        "/usr/bin/open", "-n", "-g", "-W", str(app), "--args",
        "--bind", "127.0.0.1:3389", "--cert", str(cert), "--key", str(key),
        "--credentials-file", str(credentials),
    ]
    if args.desktop:
        command.append("--desktop")
    else:
        if args.publish_launcher:
            command.append("--publish-launcher")
        for publication in args.publish:
            alias, _, bundle = publication.partition("=")
            if not alias.strip() or not bundle.strip() or publication.startswith("-"):
                parser.error("--publish expects ALIAS=BUNDLE_ID")
            command.extend(["--publish", publication])
    plistlib.dump({
        "Label": "com.devolutions.ironrdp.macos-server",
        "LimitLoadToSessionType": "Aqua",
        "RunAtLoad": True,
        "ProgramArguments": command,
    }, sys.stdout.buffer)


if __name__ == "__main__":
    main()
