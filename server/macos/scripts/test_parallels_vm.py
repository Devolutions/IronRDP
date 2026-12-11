import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import textwrap
import unittest


SCRIPT = Path(__file__).with_name("parallels-vm.sh")
EXECUTABLE = "ironrdp-macos-server"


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
