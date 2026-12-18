import os
from pathlib import Path
import plistlib
import shutil
import subprocess
import sys
import tempfile
import textwrap
import unittest


SCRIPT = Path(__file__).with_name("parallels-vm.sh")
EXECUTABLE = "ironrdp-macos-server"


class LaunchAgentTests(unittest.TestCase):
    # oracle: mutant a login item exposes credentials, splits paths, or starts a desktop instead of an alias.
    def test_private_loopback_launch(self):
        with tempfile.TemporaryDirectory(prefix="RDP & test ") as directory:
            root = Path(directory).resolve()
            app = root / "IronRDPMacServer.app"
            binary = app / "Contents/MacOS" / EXECUTABLE
            binary.parent.mkdir(parents=True)
            binary.touch(mode=0o700)
            (app / "Contents/Info.plist").touch()
            (root / "tls").mkdir()
            (root / "tls/cert.pem").touch()
            (root / "tls/key.pem").touch(mode=0o600)
            credentials = root / "credentials"
            credentials.write_text("user\nnot-for-the-plist\n")
            credentials.chmod(0o600)
            tool = SCRIPT.parent.parent / "packaging/launch-agent.py"
            command = [sys.executable, str(tool), directory, "--publish", "editor=com.apple.TextEdit"]
            output = subprocess.check_output(command)
            self.assertNotIn(b"not-for-the-plist", output)
            agent = plistlib.loads(output)
            self.assertEqual(agent["LimitLoadToSessionType"], "Aqua")
            args = agent["ProgramArguments"]
            self.assertIn(str(app), args)
            self.assertEqual(args[args.index("--credentials-file") + 1], str(credentials))
            self.assertEqual(args[args.index("--bind") + 1], "127.0.0.1:3389")
            self.assertNotIn("--desktop", args)
            self.assertEqual(args[-2:], command[-2:])
            self.assertNotIn("--publish-launcher", args)
            launcher = command[:-2] + ["--publish-launcher"]
            result = subprocess.run(launcher, capture_output=True)
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertIn("--publish-launcher", plistlib.loads(result.stdout)["ProgramArguments"])
            self.assertNotEqual(subprocess.run(launcher + ["--desktop"], capture_output=True).returncode, 0)
            credentials.chmod(0o644)
            result = subprocess.run(command, capture_output=True)
            self.assertNotEqual(result.returncode, 0)
            self.assertEqual(result.stdout, b"")


class ModeTests(unittest.TestCase):
    # oracle: mutant rich or file sharing launches the server but leaves clipboard redirection off in mstsc.
    def test_profile_enables_only_explicit_clipboard_redirection(self):
        with tempfile.TemporaryDirectory() as directory:
            tool = Path(directory) / "prlctl"
            tool.write_text("#!/bin/sh\n[ \"$1\" = list ] || exit 1\necho 'IP Addresses: 10.211.55.8'\n")
            tool.chmod(0o755)
            for flag in ("CLIPBOARD_RICH", "CLIPBOARD_FILES", "WINDOWS_SHORTCUTS", "CLIENT_KEYBOARD_LAYOUT"):
                with self.subTest(flag=flag):
                    profile = subprocess.check_output(
                        ["/bin/bash", str(SCRIPT), "profile"],
                        env={"PATH": directory + os.pathsep + os.environ["PATH"], "IRONRDP_" + flag: "1"},
                        text=True,
                    )
                    self.assertIn("redirectclipboard:i:" + ("1" if flag.startswith("CLIPBOARD") else "0"), profile)
                    self.assertIn("drivestoredirect:s:\n", profile)

    # oracle: mutant a desktop profile starts a published program or a RemoteApp profile shares the desktop.
    def test_profiles_select_only_the_requested_mode(self):
        with tempfile.TemporaryDirectory() as directory:
            tool = Path(directory) / "prlctl"
            tool.write_text("#!/bin/sh\n[ \"$1\" = list ] || exit 1\necho 'IP Addresses: 10.211.55.8'\n")
            tool.chmod(0o755)
            for mode in ("desktop", "remoteapp"):
                with self.subTest(mode=mode):
                    profile = subprocess.check_output(
                        ["/bin/bash", str(SCRIPT), "profile"],
                        env={"PATH": directory + os.pathsep + os.environ["PATH"], "IRONRDP_MODE": mode,
                             "IRONRDP_PORT": "3391", "IRONRDP_ALIAS": "editor"},
                        text=True,
                    )
                    self.assertIn("full address:s:10.211.55.8:3391", profile)
                    self.assertNotIn("password", profile.lower())
                    self.assertIn("redirectclipboard:i:0", profile)
                    self.assertEqual("remoteapplicationmode:i:1" in profile, mode == "remoteapp")
                    self.assertEqual("remoteapplicationprogram:s:||editor" in profile, mode == "remoteapp")

    # oracle: mutant a conflicting launch replaces a running app-only listener with desktop sharing.
    def test_desktop_rejects_publications_before_vm_access(self):
        with tempfile.TemporaryDirectory() as directory:
            tool = Path(directory) / "prlctl"
            tool.write_text("#!/bin/sh\necho 'unexpected VM access' >&2\nexit 1\n")
            tool.chmod(0o755)
            result = subprocess.run(
                ["/bin/bash", str(SCRIPT), "start"],
                env={**os.environ, "PATH": directory + os.pathsep + os.environ["PATH"],
                     "IRONRDP_MODE": "desktop", "IRONRDP_PUBLISH": "editor=com.apple.TextEdit"},
                capture_output=True, text=True, timeout=10,
            )
        self.assertNotEqual(result.returncode, 0)
        self.assertNotIn("unexpected VM access", result.stderr)
        self.assertIn("IRONRDP_PUBLISH", result.stderr)


@unittest.skipUnless(sys.platform == "darwin", "the development VM tooling runs on macOS")
class ServerProcessTests(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory(prefix="ironrdp vm test ")
        self.addCleanup(directory.cleanup)
        self.home = Path(directory.name).resolve()
        self.tools = self.home / "tools"
        self.tools.mkdir()
        self.processes = []
        self.binary = (
            self.home / "ironrdp-macos-server" / "IronRDPMacServer.app"
            / "Contents" / "MacOS" / EXECUTABLE
        )
        self.write_tool("prlctl", """
            import os
            import subprocess
            import sys

            command = sys.argv[3]
            if command == "stat -f %Su /dev/console":
                print("vmuser")
            elif command == "id -u vmuser":
                print(os.getuid())
            elif command.startswith("launchctl asuser ") and command.endswith(" /bin/sh -s"):
                guard = '''
            kill() {
                for target in "$@"; do
                    [ "$target" = -0 ] && continue
                    case " $IRONRDP_TEST_PIDS " in
                        *" $target "*) ;;
                        *) echo "refusing to signal a process outside the test" >&2; return 99 ;;
                    esac
                done
                command kill "$@"
            }
            '''
                result = subprocess.run(["/bin/sh", "-s"], input=guard + sys.stdin.read(), text=True)
                sys.exit(result.returncode)
            else:
                sys.exit("unexpected guest command: " + command)
        """)
        self.write_tool("pgrep", """
            import os
            import subprocess
            import sys

            found = []
            for pid in os.environ["IRONRDP_TEST_PIDS"].split():
                state = subprocess.run(
                    ["/bin/ps", "-p", pid, "-o", "stat="], capture_output=True, text=True
                )
                if state.returncode == 0 and not state.stdout.strip().startswith("Z"):
                    found.append(pid)
            if found:
                print("\\n".join(found))
            sys.exit(0 if found else 1)
        """)
        self.write_tool("pkill", """
            import sys
            sys.exit("name-based termination is not allowed in this test")
        """)

    def write_tool(self, name, source):
        path = self.tools / name
        path.write_text("#!" + sys.executable + "\n" + textwrap.dedent(source))
        path.chmod(0o755)

    def start_process(self, path):
        path.parent.mkdir(parents=True, exist_ok=True)
        if not path.exists():
            shutil.copyfile("/bin/sleep", path)
            path.chmod(0o755)
            subprocess.run(
                ["/usr/bin/codesign", "--force", "--sign", "-", str(path)],
                check=True,
                capture_output=True,
            )
        process = subprocess.Popen([str(path), "60"])
        self.processes.append(process)
        self.addCleanup(self.stop_process, process)
        executable = subprocess.check_output(
            ["/bin/ps", "-p", str(process.pid), "-o", "comm="], text=True
        ).strip()
        self.assertEqual(executable, str(path))
        self.assertIsNone(process.poll(), "test process exited before the stop command")
        return process

    @staticmethod
    def stop_process(process):
        if process.poll() is None:
            process.terminate()
        try:
            process.wait(timeout=5)
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait(timeout=5)

    def stop_server(self):
        env = {
            **os.environ,
            "HOME": str(self.home),
            "PATH": str(self.tools) + os.pathsep + os.environ["PATH"],
            "IRONRDP_VM": "fixture",
            "IRONRDP_TEST_PIDS": " ".join(str(process.pid) for process in self.processes),
        }
        return subprocess.run(
            ["/bin/bash", str(SCRIPT), "stop"],
            env=env,
            capture_output=True,
            text=True,
            timeout=15,
        )

    # oracle: mutant process-name matching terminates an unrelated installation.
    def test_stop_preserves_another_installation_with_the_same_name(self):
        managed = self.start_process(self.binary)
        other = self.start_process(self.home / "another-installation" / EXECUTABLE)

        result = self.stop_server()

        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIsNotNone(managed.poll(), "the managed server is still running")
        self.assertIsNone(other.poll(), "another installation was terminated")

    # oracle: mutant a missing managed installation falls back to another server.
    def test_stop_without_a_managed_installation_leaves_other_servers_running(self):
        other = self.start_process(self.home / "another-installation" / EXECUTABLE)

        result = self.stop_server()

        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIsNone(other.poll(), "another installation was terminated")

    # oracle: mutant ambiguous process ownership terminates multiple instances.
    def test_stop_refuses_ambiguous_managed_processes(self):
        first = self.start_process(self.binary)
        second = self.start_process(self.binary)

        result = self.stop_server()

        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIsNone(first.poll(), "the first ambiguous process was terminated")
        self.assertIsNone(second.poll(), "the second ambiguous process was terminated")


if __name__ == "__main__":
    unittest.main()
