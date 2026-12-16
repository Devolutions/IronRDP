#!/usr/bin/env python3
"""Verify that the questions pages ask reach the user in both places the browser puts them: the bottom bar of the
remote desktop for clients without the NOW-BROWSER channel, and the client itself for clients with it."""

import argparse
import json
import sys
import threading
import time

import e2e
from e2e import CHROME_HEIGHT, TIMEOUT

RESULTS = {}
RESULTS_CHANGED = threading.Condition()

MARKER = (448, 72, "8a2be2")
CONFIRM = (100, CHROME_HEIGHT + 48)
PROMPT = (100, CHROME_HEIGHT + 112)
NOTIFY = (100, CHROME_HEIGHT + 176)
ALERT = (100, CHROME_HEIGHT + 240)
# The bottom bar's question buttons, right-aligned in its last 36 pixels of an 800-pixel desktop.
BAR_Y = 782
ALLOW = (1120, BAR_Y)
DENY = (1206, BAR_Y)
DISMISS = (1262, BAR_Y)
ALLOW_FILL = (1086, BAR_Y, "0f6cbd")
# A question with one button, such as an alert, has it where Cancel would be.
ONLY_BUTTON_FILL = (1172, BAR_Y, "0f6cbd")


class PromptsHandler(e2e.FixtureHandler):
    def do_POST(self):
        length = int(self.headers.get("Content-Length", "0"))
        if self.path != "/report" or not 0 < length <= 65536:
            self.send_error(400)
            return
        entry = json.loads(self.rfile.read(length))
        with RESULTS_CHANGED:
            RESULTS[entry["name"]] = entry["value"]
            RESULTS_CHANGED.notify_all()
        self.send_response(204)
        self.end_headers()


class PromptsRunner(e2e.Runner):
    fixture_handler = PromptsHandler

    def start_fixture(self):
        super().start_fixture()
        # Notifications need a secure context, which localhost is.
        self.base_url = "http://localhost:{}/".format(self.http.server_port)
        self.report["fixture_url"] = self.base_url

    def ask(self, button, name):
        with RESULTS_CHANGED:
            RESULTS.pop(name, None)
        self.click(*button)

    def answer(self, name, expected):
        deadline = time.monotonic() + TIMEOUT
        with RESULTS_CHANGED:
            while name not in RESULTS:
                remaining = deadline - time.monotonic()
                if remaining <= 0:
                    raise TimeoutError("page never reported " + name)
                RESULTS_CHANGED.wait(remaining)
            value = RESULTS[name]
        self.steps.append({"name": name, "result": value})
        if value != expected:
            raise AssertionError("{} reported {!r}, expected {!r}".format(name, value, expected))

    def prompts(self):
        return json.loads(self.agent("browser", "--format", "json", "prompts"))

    def wait_prompts(self, name, condition):
        deadline = time.monotonic() + TIMEOUT
        while True:
            state = self.prompts()
            if condition(state):
                self.steps.append({"name": name, "prompts": state})
                return state
            if time.monotonic() >= deadline:
                raise TimeoutError("{}: browser prompts stayed {}".format(name, state))
            time.sleep(0.1)

    def open_fixture(self, generation, options=()):
        if self.server:
            self.agent("disconnect")
            self.stop_server()
        self.connect(self.start_server(generation, options))
        self.shortcut(0x26)
        self.agent("type-unicode", "--text", self.base_url + "prompts.html")
        self.key(0x1c)
        self.content(generation + "-fixture", [MARKER])

    def no_bar_question(self, name):
        _, image = self.capture(name)
        if e2e.color_matches(e2e.pixel(image, ALLOW_FILL[0], ALLOW_FILL[1]), e2e.rgb(ALLOW_FILL[2])):
            raise AssertionError(name + ": the bottom bar shows a question")
        self.steps.append({"name": name, "bottom_bar_question": False})

    def run(self):
        self.start_fixture()
        self.daemon_started = True
        self.server_side()
        self.server_declines()
        self.client_side()

    def server_side(self):
        """A client without the channel answers in the remote desktop's bottom bar."""
        self.agent("daemon", "start", "--no-browser-channel")
        self.open_fixture("bar")
        state = self.prompts()
        # oracle: a daemon started with --no-browser-channel declines the channel, so the browser keeps its prompts.
        if state["connected"] or state["prompts"]:
            raise AssertionError("bar: the channel opened without the client: {}".format(state))

        # oracle: HTML window.confirm() returns true for OK and false for Cancel.
        self.ask(CONFIRM, "confirm")
        self.expect("bar-01-confirm", [ALLOW_FILL])
        self.click(*ALLOW)
        self.answer("confirm", True)
        self.ask(CONFIRM, "confirm")
        self.expect("bar-02-confirm", [ALLOW_FILL])
        self.click(*DENY)
        self.answer("confirm", False)

        # oracle: HTML window.prompt() returns its default text when OK is chosen without typing.
        self.ask(PROMPT, "prompt")
        self.expect("bar-03-prompt", [ALLOW_FILL])
        self.click(*ALLOW)
        self.answer("prompt", "Ada")

        # oracle: Notifications API requestPermission() resolves "default" when the prompt closes unanswered.
        self.ask(NOTIFY, "notify")
        self.expect("bar-04-notify", [ALLOW_FILL])
        self.click(*DISMISS)
        self.answer("notify", "default")

        # oracle: HTML window.alert() returns once acknowledged.
        self.ask(ALERT, "alert")
        self.expect("bar-05-alert", [ONLY_BUTTON_FILL])
        self.click(*DENY)
        self.answer("alert", "closed")
        self.agent("disconnect")
        self.stop_server()
        self.agent("daemon", "stop", timeout=15)

    def server_declines(self):
        """A browser started with --client-prompts=false keeps its prompts from clients that have the channel."""
        self.agent("daemon", "start")
        self.open_fixture("declined", ("--client-prompts=false",))
        # oracle: NOW-BROWSER negotiation: the server's reply holds no prompt class, so the client draws none.
        self.wait_prompts("declined-channel", lambda state: state["connected"] and not state["client_ui"])
        self.ask(CONFIRM, "confirm")
        self.expect("declined-01-confirm", [ALLOW_FILL])
        if self.prompts()["prompts"]:
            raise AssertionError("declined: the client received a prompt")
        self.click(*ALLOW)
        self.answer("confirm", True)

    def client_side(self):
        """A client with the channel draws and answers the prompts itself."""
        self.open_fixture("client")
        self.wait_prompts("client-channel", lambda state: state["connected"] and state["client_ui"])

        def one(name, kind):
            state = self.wait_prompts(name, lambda state: len(state["prompts"]) == 1)
            prompt = state["prompts"][0]
            if prompt["kind"] != kind:
                raise AssertionError("{}: expected a {} prompt, got {}".format(name, kind, prompt))
            return prompt

        # oracle: HTML window.confirm(); the client's allow is OK.
        self.ask(CONFIRM, "confirm")
        prompt = one("client-01-confirm", "confirm")
        if prompt["message"] != "Proceed with the test?" or not prompt["origin"].startswith("localhost:"):
            raise AssertionError("client: confirm described as {}".format(prompt))
        self.no_bar_question("client-01-bar")
        self.agent("browser", "answer", "--id", str(prompt["id"]), "--decision", "allow")
        self.answer("confirm", True)

        # oracle: HTML window.prompt() returns the text the user entered.
        self.ask(PROMPT, "prompt")
        prompt = one("client-02-prompt", "prompt")
        if prompt["default_value"] != "Ada":
            raise AssertionError("client: prompt described as {}".format(prompt))
        self.agent("browser", "answer", "--id", str(prompt["id"]), "--decision", "allow", "--text", "Grace")
        self.answer("prompt", "Grace")

        # oracle: Notifications API requestPermission() resolves "granted" once the user allows.
        self.ask(NOTIFY, "notify")
        prompt = one("client-03-notify", "permission")
        if prompt["permissions"] != ["show notifications"] or prompt["scopes"] != ["once"]:
            raise AssertionError("client: permission described as {}".format(prompt))
        self.no_bar_question("client-03-bar")
        self.agent("browser", "answer", "--id", str(prompt["id"]), "--decision", "allow")
        self.answer("notify", "granted")

        # oracle: HTML window.alert() returns however it is closed.
        self.ask(ALERT, "alert")
        prompt = one("client-04-alert", "alert")
        self.agent("browser", "answer", "--id", str(prompt["id"]), "--decision", "dismiss")
        self.answer("alert", "closed")

        # oracle: NOW-BROWSER PROMPT_CANCEL: a page that navigates away takes its question back from the client.
        self.ask(CONFIRM, "confirm")
        prompt = one("client-05-confirm", "confirm")
        self.shortcut(0x26)
        self.agent("type-unicode", "--text", self.base_url + "prompts.html")
        self.key(0x1c)
        self.wait_prompts("client-05-withdrawn", lambda state: not state["prompts"])
        refused = self.agent_result("browser", "answer", "--id", str(prompt["id"]), "--decision", "allow")
        if refused.returncode == 0:
            raise AssertionError("client: a withdrawn prompt took an answer")
        self.content("client-06-fixture", [MARKER])


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--server-bin", required=True)
    parser.add_argument("--agent", required=True)
    parser.add_argument("--artifacts", default="server/browser/artifacts/prompts-e2e")
    args = parser.parse_args()
    runner = PromptsRunner(args)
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
