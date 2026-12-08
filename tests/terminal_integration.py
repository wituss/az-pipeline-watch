"""Run with: python3 tests/terminal_integration.py [path/to/az-pipeline-watch].

Uses ConPTY on Windows or POSIX PTY elsewhere, and a local az double.
"""

import errno
import json
import os
import re
from pathlib import Path
import select
import shutil
import struct
import subprocess
import sys
import tempfile
import time
import unittest

if os.name == "nt":
    from winpty import PtyProcess
    from winpty.enums import Backend
else:
    import fcntl
    import pty
    import termios


BINARY = Path(sys.argv.pop(1) if len(sys.argv) > 1 else
              "target/release/az-pipeline-watch").resolve()
URL = b"https://dev.azure.com/org/project/_build/results?buildId=123\n"
LOADING = b"Loading metadata pipeline..."


def fake_az_environment(root, api_error=False, scenario=None):
    fixture = (Path(__file__).parent / "fixtures" / "az").resolve()
    if os.name == "nt":
        # Real Azure CLI on Windows is a batch file, not an executable.
        (root / "az.cmd").write_text(
            '@"%WATCH_TEST_PYTHON%" "%WATCH_TEST_AZ_SCRIPT%" %*\r\n')
    else:
        mock = root / "az"
        shutil.copyfile(fixture, mock)
        mock.chmod(0o755)
    return dict(os.environ, PATH=f"{root}{os.pathsep}{os.environ['PATH']}",
                WATCH_TEST_STATE=str(root),
                WATCH_TEST_PYTHON=sys.executable,
                WATCH_TEST_AZ_SCRIPT=str(fixture),
                WATCH_TEST_SCENARIO=scenario or "",
                WATCH_TEST_API_ERROR="1" if api_error else "0")


class TerminalSession:
    def __init__(self, *flags, api_error=False, delay_resource=None, scenario=None, columns=200):
        self.directory = tempfile.TemporaryDirectory(prefix="watch-integration-")
        self.root = Path(self.directory.name)
        if delay_resource:
            self.delay_call(delay_resource)
        env = fake_az_environment(self.root, api_error, scenario)
        if os.name == "nt":
            self.process = PtyProcess.spawn(
                [str(BINARY), *flags], env=env, dimensions=(40, columns),
                backend=Backend.ConPTY,
            )
        else:
            self.master, self.slave = pty.openpty()
            fcntl.ioctl(self.slave, termios.TIOCSWINSZ,
                        struct.pack("HHHH", 40, columns, 0, 0))
            self.settings = termios.tcgetattr(self.slave)
            self.process = subprocess.Popen(
                [str(BINARY), *flags], stdin=self.slave, stdout=self.slave,
                stderr=self.slave, env=env, close_fds=True,
            )
        self.output = bytearray()
        self.position = 0

    def __enter__(self):
        return self

    def __exit__(self, *_):
        try:
            if os.name == "nt":
                self.process.close(force=True)
            elif self.process.poll() is None:
                self.process.terminate()
                try:
                    self.process.wait(timeout=3)
                except subprocess.TimeoutExpired:
                    self.process.kill()
                    self.process.wait(timeout=3)
        finally:
            if os.name != "nt":
                os.close(self.master)
                os.close(self.slave)
            self.directory.cleanup()

    def alive(self):
        if os.name == "nt":
            return self.process.isalive()
        return self.process.poll() is None

    def send(self, data):
        if os.name == "nt":
            self.process.write(data.decode().replace("\n", "\r"))
        else:
            os.write(self.master, data)

    def read(self, timeout=0.1):
        if os.name == "nt":
            if select.select([self.process.fileobj], [], [], timeout)[0]:
                try:
                    self.output.extend(self.process.read(65536).encode())
                except EOFError:
                    pass
            return
        if select.select([self.master], [], [], timeout)[0]:
            try:
                self.output.extend(os.read(self.master, 65536))
            except OSError as error:
                if error.errno != errno.EIO:
                    raise

    def expect(self, text):
        marker = text.encode()
        deadline = time.monotonic() + 15
        while True:
            index = self.output.find(marker, self.position)
            if index != -1:
                self.position = index + len(marker)
                return
            if time.monotonic() >= deadline:
                raise AssertionError(
                    f"Did not see {text!r}. Output:\n"
                    f"{self.output.decode(errors='replace')}"
                )
            self.read()

    def choose_uat(self, autoapprove=False):
        self.expect("Azure DevOps build URL:")
        self.send(URL)
        self.expect("Select stages to approve")
        self.expect("Pipeline: Deploy service | Run: 20261104.1")
        self.expect("Title: Merge feature")
        self.expect("Repository: org/service | Commit author: Test Author")
        self.expect("> [ ] Build")
        self.send(b"\x1b[B")
        self.expect("> [ ] UAT")
        self.send(b" ")
        self.expect("> [x] UAT")
        self.send(b"\r")
        if not autoapprove:
            self.expect("Type 'approve'")

    def finish(self, expected_code=0, terminal_used=True):
        deadline = time.monotonic() + 15
        while self.alive() and time.monotonic() < deadline:
            self.read()
        if self.alive():
            raise AssertionError("Process did not exit")
        # Drain the final frame; ConPTY output is forwarded asynchronously.
        self.read(0.2)
        code = self.process.exitstatus if os.name == "nt" else self.process.returncode
        if code != expected_code:
            raise AssertionError(self.output.decode(errors="replace"))
        if os.name != "nt" and termios.tcgetattr(self.slave) != self.settings:
            raise AssertionError("Terminal settings were not restored")
        if terminal_used and (b"\x1b[?25l" not in self.output or b"\x1b[?25h" not in self.output):
            raise AssertionError("Cursor was not hidden and restored")

    def votes(self):
        path = self.root / "votes.jsonl"
        return [vote for line in path.read_text().splitlines()
                for vote in json.loads(line)] if path.exists() else []

    def request_exit(self):
        self.send(b"\x03")

    def delay_call(self, resource, patch=False):
        (self.root / "delay.json").write_text(
            json.dumps({"resource": resource, "patch": patch}))

    def wait_for_delayed_call(self):
        deadline = time.monotonic() + 5
        while not (self.root / "delay-started").exists():
            if time.monotonic() >= deadline:
                raise AssertionError("Azure call was not delayed")
            self.read()

    def release_call(self):
        (self.root / "delay-release").write_text("release")

    def expect_loading_animation(self):
        self.wait_for_delayed_call()
        calls = (self.root / "calls.jsonl").read_text()
        deadline = time.monotonic() + 5
        while len(set(re.findall(rb"Loading metadata pipeline\.\.\. ([|/\\-])", self.output))) < 2:
            if time.monotonic() >= deadline:
                raise AssertionError("Loading indicator did not animate")
            self.read()
        if (self.root / "calls.jsonl").read_text() != calls:
            raise AssertionError("Loading animation made extra Azure calls")

    def resize(self, columns):
        if os.name == "nt":
            self.process.setwinsize(40, columns)
        else:
            fcntl.ioctl(self.slave, termios.TIOCSWINSZ,
                        struct.pack("HHHH", 40, columns, 0, 0))

    def expect_layout(self, width=None, sections=3, contains=b""):
        deadline = time.monotonic() + 5
        while True:
            pending = self.output[self.position:]
            borders = list(re.finditer(rb"\+-[^\r\n]*?\+", pending))
            for index in range(len(borders) - sections * 2 + 1):
                group = borders[index:index + sections * 2]
                if not group[0][0].startswith(b"+-- Pipeline info "):
                    continue
                actual_width = len(group[0][0])
                if width is not None and actual_width != width:
                    continue
                frame = pending[group[0].start():group[-1].end()]
                if all(len(border[0]) == actual_width for border in group) and contains in frame:
                    self.position += group[-1].end()
                    return bytes(frame)
            if time.monotonic() >= deadline:
                raise AssertionError(f"Did not receive a shared-width layout of {width} columns")
            self.read()


class TerminalIntegrationTests(unittest.TestCase):
    def assert_stage_table(self, frame, expected=()):
        stages = frame.split(b"+-- Stages & approvals ", 1)[1]
        rows = []
        positions = None
        columns = [bytearray() for _ in range(4)]
        for line in stages.splitlines():
            if not (line.startswith(b"| ") and line.endswith(b" |")):
                continue
            body = line[2:-2]
            cells = body.split(b" | ")
            if len(cells) != 4:
                continue
            current = [match.start() for match in re.finditer(rb" \| ", body)]
            if positions is None:
                positions = current
            self.assertEqual(current, positions)
            rows.append(cells)
            for column, cell in zip(columns, cells):
                column.extend(cell)
        self.assertTrue(rows, frame.decode(errors="replace"))
        self.assertEqual([cell.strip() for cell in rows[0]],
                         [b"Stage", b"Status", b"Name", b"Approvals"])
        for index, value in expected:
            self.assertIn(re.sub(rb"\s+", b"", value),
                          re.sub(rb"\s+", b"", columns[index]))

    def test_monitor_resize_reflows_cached_data_during_delayed_read(self):
        with TerminalSession(URL.decode().strip(), "--interval", "30",
                             scenario="resumed", columns=200) as session:
            stage = b"UAT #2"
            frame = session.expect_layout(contains=stage)
            self.assert_stage_table(frame, [(0, stage), (1, b"pending"),
                                            (3, b"Approval UAT-new: pending")])
            wide = len(frame.splitlines()[0])
            self.assertLess(wide, 200)
            session.delay_call("builds")
            session.send(b"r")
            session.wait_for_delayed_call()
            calls = (session.root / "calls.jsonl").read_text()
            session.resize(40)
            frame = session.expect_layout(40, contains=stage)
            self.assert_stage_table(frame, [(0, stage), (3, b"Approval UAT-new: pending")])
            session.resize(30)
            frame = session.expect_layout(30, contains=b"Stage:")
            self.assertIn(b"Status:", frame)
            self.assertIn(b"Approvals:", frame)
            session.resize(200)
            frame = session.expect_layout(wide, contains=stage)
            self.assert_stage_table(frame, [(0, stage)])
            self.assertEqual((session.root / "calls.jsonl").read_text(), calls)
            session.request_exit()
            session.expect("Stopping monitoring; waiting")
            session.release_call()
            session.finish()
            self.assertEqual(session.votes(), [])

    def test_selector_resize_preserves_cursor_selection_and_does_not_read_api(self):
        with TerminalSession("--once", scenario="resumed", columns=200) as session:
            session.expect("Azure DevOps build URL:")
            session.send(URL)
            session.expect("> [ ] UAT #2")
            session.send(b" ")
            marker = b"> [x] UAT #2"
            frame = session.expect_layout(sections=2, contains=marker)
            self.assert_stage_table(frame, [(0, marker), (3, b"can approve now: yes")])
            wide = len(frame.splitlines()[0])
            self.assertLess(wide, 200)
            calls = (session.root / "calls.jsonl").read_text()
            session.resize(40)
            frame = session.expect_layout(40, sections=2, contains=b"> [x]")
            self.assert_stage_table(frame, [(0, marker), (3, b"Approval UAT-new: pending")])
            session.resize(30)
            session.expect_layout(30, sections=2, contains=b"Stage: > [x] UAT #2")
            session.resize(200)
            frame = session.expect_layout(wide, sections=2, contains=marker)
            self.assert_stage_table(frame, [(0, marker)])
            self.assertEqual((session.root / "calls.jsonl").read_text(), calls)
            session.send(b"\r")
            session.expect("Type 'approve'")
            session.send(b"approve\n")
            session.expect("Confirmed approval vote for UAT")
            session.finish()
            self.assertEqual([v["approvalId"] for v in session.votes()], ["UAT-new"])

    def test_monitor_resize_preserves_exit_confirmation(self):
        with TerminalSession(URL.decode().strip(), "--interval", "30", columns=200) as session:
            session.expect_layout(contains=b"Build 123:")
            session.send(b"q")
            prompt = b"Are you sure you want to exit?"
            frame = session.expect_layout(contains=prompt)
            wide = len(frame.splitlines()[0])
            calls = (session.root / "calls.jsonl").read_text()
            session.resize(60)
            session.expect_layout(60, contains=prompt)
            session.resize(200)
            session.expect_layout(wide, contains=prompt)
            self.assertEqual((session.root / "calls.jsonl").read_text(), calls)
            session.send(b"n")
            session.request_exit()
            session.finish()
            self.assertEqual(session.votes(), [])

    def test_loading_animates_before_stage_selection(self):
        with TerminalSession("--once", delay_resource="builds") as session:
            session.expect("Azure DevOps build URL:")
            session.send(URL)
            session.expect_loading_animation()
            session.release_call()
            session.expect("Select stages to approve")
            after_loading = session.position
            session.send(b"\x1b")
            session.expect("Are you sure you want to exit?")
            session.send(b"y")
            session.finish()
            self.assertNotIn(LOADING, session.output[after_loading:])
            self.assertEqual(session.votes(), [])

    def test_loading_finishes_before_retry_confirmation(self):
        with TerminalSession("--retry-approval-timeouts", "--once",
                             scenario="resumed", delay_resource="builds") as session:
            session.expect("Azure DevOps build URL:")
            session.send(URL)
            session.expect_loading_animation()
            session.release_call()
            session.expect("Type 'retry'")
            start = session.position
            session.send(b"retry\n")
            session.expect("Select stages to approve")
            self.assertIn(LOADING, session.output[start:])
            session.send(b"\x1b")
            session.expect("Are you sure you want to exit?")
            session.send(b"y")
            session.finish()
            self.assertEqual(session.votes(), [])
            self.assertFalse((session.root / "retries.jsonl").exists())

    def test_loading_animates_in_once_and_list_modes(self):
        for flag in ["--once", "--list-stages"]:
            with self.subTest(flag=flag), TerminalSession(
                    URL.decode().strip(), flag, delay_resource="builds") as session:
                session.expect_loading_animation()
                session.release_call()
                session.expect("Build 123:")
                after_loading = session.position
                session.finish(terminal_used=False)
                self.assertNotIn(LOADING, session.output[after_loading:])
                self.assertEqual(session.votes(), [])

    def test_loading_does_not_return_on_later_monitor_refreshes(self):
        with TerminalSession(URL.decode().strip(), "--interval", "30",
                             delay_resource="builds") as session:
            session.expect_loading_animation()
            session.release_call()
            session.expect("Build 123:")
            after_loading = session.position
            session.expect("Next refresh: 30s")
            session.delay_call("timeline")
            session.send(b"r")
            session.wait_for_delayed_call()
            session.expect("Next refresh: now")
            session.release_call()
            session.expect("Next refresh: 30s")
            session.request_exit()
            session.finish()
            self.assertNotIn(LOADING, session.output[after_loading:])

    def test_initial_loading_error_clears_indicator_and_preserves_terminal(self):
        for flags, terminal_used in [
                (("--once",), False),
                ((URL.decode().strip(), "--interval", "30"), True)]:
            with self.subTest(flags=flags), TerminalSession(
                    *flags, delay_resource="builds") as session:
                if flags == ("--once",):
                    session.expect("Azure DevOps build URL:")
                    session.send(URL)
                session.expect_loading_animation()
                (session.root / "fail-build").write_text("fail")
                session.release_call()
                session.expect("Simulated initial build failure")
                after_error = session.position
                session.finish(expected_code=1, terminal_used=terminal_used)
                self.assertNotIn(LOADING, session.output[after_error:])
                self.assertEqual(session.votes(), [])

    def test_redirected_loading_is_one_plain_line(self):
        for flags in [("--once",), ("--list-stages",), ("--interval", "1")]:
            with self.subTest(flags=flags), tempfile.TemporaryDirectory(
                    prefix="watch-plain-") as directory:
                root = Path(directory)
                result = subprocess.run(
                    [str(BINARY), URL.decode().strip(), *flags],
                    env=fake_az_environment(root, scenario="plain-monitor"),
                    stdin=subprocess.DEVNULL, capture_output=True, timeout=15,
                )
                self.assertEqual(result.returncode, 0, result.stderr.decode())
                self.assertEqual(result.stdout.count(LOADING), 1)
                self.assertTrue(result.stdout.startswith(LOADING + b"\n") or
                                result.stdout.startswith(LOADING + b"\r\n"))
                self.assertNotIn(b"\x1b", result.stdout)
                self.assertIn(b"Build 123:", result.stdout)
                matches = list(re.finditer(rb"\+-[^\r\n]*?\+", result.stdout))
                borders = [match[0] for match in matches]
                self.assertTrue(borders)
                per_frame = 4 if "--list-stages" in flags else 6
                self.assertEqual(len(borders) % per_frame, 0)
                for start in range(0, len(borders), per_frame):
                    frame = borders[start:start + per_frame]
                    self.assertEqual(len({len(border) for border in frame}), 1)
                    self.assertLessEqual(len(frame[0]), 100)
                    rendered = result.stdout[matches[start].start():matches[start + per_frame - 1].end()]
                    self.assert_stage_table(rendered)
                self.assertFalse((root / "votes.jsonl").exists())
                self.assertFalse((root / "retries.jsonl").exists())

    def test_resumed_not_started_pipeline_can_select_and_approve(self):
        with TerminalSession("--once", scenario="resumed") as session:
            session.expect("Azure DevOps build URL:")
            session.send(URL)
            session.expect("Select stages to approve")
            session.expect("> [ ] UAT #2")
            session.send(b" \r")
            session.expect("Type 'approve'")
            session.send(b"approve\n")
            frame = session.expect_layout(contains=b"UAT #2")
            self.assert_stage_table(frame, [(0, b"UAT #2"), (1, b"pending"),
                                            (3, b"Approval UAT-new: approved")])
            self.assertIn(b"Confirmed approval vote for UAT", frame)
            session.finish()
            self.assertEqual([v["approvalId"] for v in session.votes()], ["UAT-new"])
            self.assertFalse((session.root / "retries.jsonl").exists())
            self.assertNotIn(b"Attempt:", session.output)
            self.assertNotIn(b"(attempt ", session.output)

    def test_compact_listing_uses_inline_attempt_only_after_retry(self):
        for scenario, label, status, approval in [
                ("resumed", b"UAT #2", b"pending", b"Approval UAT-new: pending; can approve now: yes"),
                ("timeout", b"UAT", b"completed/skipped", b"Approval UAT-old: timedOut; can approve now: no")]:
            with self.subTest(scenario=scenario), TerminalSession(
                    URL.decode().strip(), "--list-stages", scenario=scenario, columns=80) as session:
                frame = session.expect_layout(sections=2, contains=label)
                self.assert_stage_table(frame, [(0, label), (1, status), (2, b"UAT"), (3, approval)])
                session.finish(terminal_used=False)
                self.assertNotIn(b"Attempt:", session.output)
                self.assertNotIn(b"#1", session.output)

    def test_compact_monitor_has_no_empty_rows_in_narrow_terminal(self):
        with TerminalSession(URL.decode().strip(), "--interval", "30",
                             scenario="resumed", columns=80) as session:
            session.expect("Next refresh: 30s")
            frame = session.expect_layout(contains=b"UAT #2")
            self.assert_stage_table(frame, [(0, b"UAT #2"), (1, b"pending")])
            start = session.position
            session.send(b"q")
            session.expect("Are you sure you want to exit?")
            session.send(b"y")
            session.finish()
            self.assertNotRegex(session.output[start:], rb"\| +\|\r?\n")
            self.assertEqual(session.votes(), [])

    def test_retry_uses_empty_patch_response_and_preserves_approval_scope(self):
        with TerminalSession(URL.decode().strip(), "--retry-approval-timeouts",
                             "--approve-through", "UAT", "--once",
                             scenario="timeout") as session:
            session.expect("Confirmed new attempt for UAT")
            session.expect("Confirmed new attempt for PRD")
            session.expect("Confirmed approval vote for UAT")
            session.finish(terminal_used=False)
            retries = [json.loads(line)["stage"] for line in
                       (session.root / "retries.jsonl").read_text().splitlines()]
            self.assertEqual(retries, ["UAT", "PRD"])
            self.assertEqual([v["approvalId"] for v in session.votes()], ["UAT-new"])

    def test_full_timeout_retry_approval_completion(self):
        with TerminalSession(URL.decode().strip(), "--retry-approval-timeouts",
                             "--approve-all", "--interval", "1",
                             scenario="complete-after-approval") as session:
            session.expect("Confirmed new attempt for PRD")
            session.expect("Confirmed approval vote for PRD")
            session.expect("Build 123: completed / succeeded")
            session.finish()
            self.assertEqual(len((session.root / "retries.jsonl").read_text().splitlines()), 2)
            self.assertEqual({v["approvalId"] for v in session.votes()}, {"UAT-new", "PRD-new"})

    def test_completion_between_retry_scan_and_monitor_does_not_skip_timeouts(self):
        with TerminalSession(URL.decode().strip(), "--retry-approval-timeouts",
                             "--interval", "1", scenario="late-timeout") as session:
            session.expect("Build 123: completed / succeeded")
            session.expect("Confirmed new attempt for PRD")
            session.request_exit()
            session.finish()
            self.assertEqual(len((session.root / "retries.jsonl").read_text().splitlines()), 2)
            self.assertEqual(session.votes(), [])

    def test_retry_requires_its_own_confirmation_even_with_autoapprove(self):
        with TerminalSession("--retry-approval-timeouts", "--autoapprove", "--once",
                             scenario="timeout") as session:
            session.expect("Azure DevOps build URL:")
            session.send(URL)
            session.expect("INCLUDING PRODUCTION")
            session.expect("Type 'retry'")
            self.assertFalse((session.root / "retries.jsonl").exists())
            session.send(b"retry\n")
            session.expect("Select stages to approve")
            session.expect("> [ ] Build")
            session.send(b"\x1b[B \r")
            session.expect("Confirmed new attempt for UAT")
            session.expect("Confirmed approval vote for UAT")
            session.finish()
            self.assertEqual([v["approvalId"] for v in session.votes()], ["UAT-new"])

    def test_declining_retry_still_handles_manually_resumed_pipeline(self):
        with TerminalSession("--retry-approval-timeouts", "--once",
                             scenario="resumed") as session:
            session.expect("Azure DevOps build URL:")
            session.send(URL)
            session.expect("Type 'retry'")
            session.send(b"no\nyes\n")
            session.expect("Automatic retry disabled.")
            session.expect("> [ ] UAT")
            session.send(b" \r")
            session.expect("Type 'approve'")
            session.send(b"approve\n")
            session.expect("Confirmed approval vote for UAT")
            session.finish()
            self.assertFalse((session.root / "retries.jsonl").exists())

    def test_timeout_retry_dry_run_and_default_monitor_are_read_only(self):
        for flags in [(), ("--retry-approval-timeouts", "--dry-run")]:
            with self.subTest(flags=flags), TerminalSession(
                    URL.decode().strip(), "--once", *flags, scenario="timeout") as session:
                session.expect("DRY RUN: would retry PRD" if flags else "Build 123: completed")
                session.finish(terminal_used=False)
                self.assertEqual(session.votes(), [])
                self.assertFalse((session.root / "retries.jsonl").exists())

    def test_retry_failure_is_not_repeated(self):
        with TerminalSession(URL.decode().strip(), "--retry-approval-timeouts",
                             "--once", scenario="retry-error") as session:
            session.expect("retry write failed or uncertain")
            session.finish(expected_code=1, terminal_used=False)
            self.assertEqual(len((session.root / "retries.jsonl").read_text().splitlines()), 1)
            self.assertEqual(session.votes(), [])

    def test_stop_during_retry_verifies_attempt_without_retrying_next_stage(self):
        with TerminalSession(URL.decode().strip(), "--retry-approval-timeouts",
                             scenario="timeout") as session:
            session.delay_call("stages", patch=True)
            # The first stage write starts after several read-only queries.
            session.wait_for_delayed_call()
            session.request_exit()
            session.expect("Stopping monitoring; waiting")
            session.release_call()
            session.finish()
            self.assertEqual(len((session.root / "retries.jsonl").read_text().splitlines()), 1)
            calls = [json.loads(line) for line in (session.root / "calls.jsonl").read_text().splitlines()]
            stage_index = next(i for i, call in enumerate(calls) if "stages" in call)
            self.assertTrue(all("timeline" in call for call in calls[stage_index + 1:]))
            self.assertEqual(session.votes(), [])

    def test_refresh_timers_and_keyboard_work_during_delayed_call(self):
        with TerminalSession(URL.decode().strip(), "--interval", "30") as session:
            session.expect("Next refresh: 30s")
            session.delay_call("builds")
            session.send(b"r")
            session.expect("Next refresh: now")
            session.wait_for_delayed_call()
            calls = (session.root / "calls.jsonl").read_text()
            start = session.position
            deadline = time.monotonic() + 2.2
            while time.monotonic() < deadline:
                session.read()
            frames = session.output[start:]
            watcher = re.findall(rb"Watcher: (\d+):(\d+):(\d+)", frames)
            pipeline = re.findall(rb"Pipeline: (\d+):(\d+):(\d+)", frames)
            self.assertGreaterEqual(len(set(watcher)), 2)
            self.assertGreaterEqual(len(set(pipeline)), 2)
            self.assertNotRegex(frames, rb"Next refresh: \d+s")
            session.send(b"rrr+")
            session.expect("Refresh interval: 25s")
            session.send(b"-")
            session.expect("Refresh interval: 30s")
            session.send(b"+q")
            session.expect("Are you sure you want to exit?")
            # Confirmation is a UI state, not a blocking input loop.
            start = session.position
            deadline = time.monotonic() + 1.2
            while time.monotonic() < deadline:
                session.read()
            self.assertIn(b"Next refresh: now", session.output[start:])
            session.send(b"n")
            session.expect("Next refresh: now")
            self.assertEqual((session.root / "calls.jsonl").read_text(), calls)
            session.release_call()
            session.expect("Next refresh: 25s")
            calls = (session.root / "calls.jsonl").read_text()
            session.expect("Next refresh: 24s")
            self.assertEqual((session.root / "calls.jsonl").read_text(), calls)
            session.request_exit()
            session.finish()
            self.assertEqual(session.votes(), [])

    def test_initial_refresh_remains_responsive_and_stops_before_next_read(self):
        with TerminalSession(URL.decode().strip(), "--interval", "30",
                             delay_resource="builds") as session:
            session.wait_for_delayed_call()
            session.expect("Next refresh: now | Pipeline: -")
            session.request_exit()
            session.expect("Stopping monitoring; waiting")
            self.assertTrue(session.alive())
            calls = (session.root / "calls.jsonl").read_text()
            session.release_call()
            session.expect("Monitoring stopped.")
            session.finish()
            self.assertEqual((session.root / "calls.jsonl").read_text(), calls)

    def test_two_escapes_work_during_refresh(self):
        with TerminalSession(URL.decode().strip(), "--interval", "30") as session:
            session.expect("Next refresh: 30s")
            session.delay_call("timeline")
            session.send(b"r")
            session.wait_for_delayed_call()
            session.send(b"\x1b")
            session.expect("Press Esc again within one second")
            session.send(b"\x1b")
            session.expect("Stopping monitoring; waiting")
            session.release_call()
            session.finish()
            self.assertEqual(session.votes(), [])

    def test_delayed_error_is_reported_after_stop(self):
        with TerminalSession(URL.decode().strip(), "--interval", "30",
                             api_error=True) as session:
            session.expect("Next refresh: 30s")
            session.delay_call("timeline")
            session.send(b"r")
            session.wait_for_delayed_call()
            session.request_exit()
            session.expect("Stopping monitoring; waiting")
            session.release_call()
            session.expect("Simulated Azure API failure")
            session.finish(expected_code=1)

    def test_stopping_during_patch_still_verifies_vote(self):
        with TerminalSession("--interval", "30") as session:
            session.choose_uat()
            session.delay_call("approvals", patch=True)
            session.send(b"approve\n")
            session.wait_for_delayed_call()
            session.request_exit()
            session.expect("Stopping monitoring; waiting")
            session.release_call()
            session.expect("Confirmed approval vote for UAT")
            session.finish()
            self.assertEqual(
                [vote["approvalId"] for vote in session.votes()], ["UAT-approval"])
            calls = [json.loads(line) for line in
                     (session.root / "calls.jsonl").read_text().splitlines()]
            patch_index = next(i for i, call in enumerate(calls)
                               if "--http-method" in call)
            self.assertEqual(len(calls[patch_index + 1:]), 1)
            self.assertIn("approvalIds=UAT-approval", calls[-1])

    def test_confirmed_q_during_approval_read_prevents_patch(self):
        with TerminalSession("--interval", "30") as session:
            session.choose_uat()
            session.delay_call("approvals")
            session.send(b"approve\n")
            session.wait_for_delayed_call()
            session.send(b"q")
            session.expect("Are you sure you want to exit?")
            session.send(b"y")
            session.expect("Stopping monitoring; waiting")
            calls = (session.root / "calls.jsonl").read_text()
            session.release_call()
            session.finish()
            self.assertEqual((session.root / "calls.jsonl").read_text(), calls)
            self.assertEqual(session.votes(), [])

    def test_selects_pending_stage_and_approves_only_uat(self):
        with TerminalSession("--interval", "1") as session:
            session.choose_uat()
            self.assertEqual(session.votes(), [])
            session.send(b"approve\n")
            session.expect("Confirmed approval vote for UAT")
            # A second cycle must not repeat a vote already submitted.
            session.send(b"r")
            session.expect("Approval UAT-approval: approved")
            session.request_exit()
            session.finish()
            self.assertEqual(
                [vote["approvalId"] for vote in session.votes()], ["UAT-approval"]
            )
            self.assertIn("stage=UAT", session.votes()[0]["comment"])

    def test_dry_run_never_submits_patch(self):
        with TerminalSession("--dry-run", "--once") as session:
            session.choose_uat()
            session.send(b"approve\n")
            session.expect("DRY RUN: would approve UAT-approval for UAT")
            session.finish()
            self.assertEqual(session.votes(), [])

    def test_escape_cancels_without_approving(self):
        with TerminalSession() as session:
            session.expect("Azure DevOps build URL:")
            session.send(URL)
            session.expect("Select stages to approve")
            session.send(b"\x1b")
            session.expect("Are you sure you want to exit?")
            session.send(b"y")
            session.expect("Selection cancelled.")
            session.finish()
            self.assertEqual(session.votes(), [])

    def test_declining_confirmation_does_not_approve(self):
        with TerminalSession() as session:
            session.choose_uat()
            session.send(b"no\n")
            session.expect("Are you sure you want to exit?")
            self.assertEqual(session.votes(), [])
            session.send(b"yes\n")
            session.expect("Approval cancelled.")
            session.finish()
            self.assertEqual(session.votes(), [])

    def test_declining_exit_returns_to_approval_confirmation(self):
        with TerminalSession("--once") as session:
            session.choose_uat()
            session.send(b"wrong\n")
            session.expect("Are you sure you want to exit?")
            self.assertEqual(session.votes(), [])
            session.send(b"no\n")
            session.expect("Type 'approve'")
            session.send(b"approve\n")
            session.expect("Confirmed approval vote for UAT")
            session.finish()
            self.assertEqual(
                [vote["approvalId"] for vote in session.votes()], ["UAT-approval"]
            )

    def test_autoapprove_skips_token_but_only_approves_selected_stages(self):
        with TerminalSession("--autoapprove", "--once") as session:
            session.choose_uat(autoapprove=True)
            session.expect("Confirmed approval vote for UAT")
            session.finish()
            self.assertNotIn(b"Type 'approve'", session.output)
            self.assertEqual(
                [vote["approvalId"] for vote in session.votes()], ["UAT-approval"]
            )

    def test_autoapprove_dry_run_never_writes(self):
        with TerminalSession("--autoapprove", "--dry-run", "--once") as session:
            session.choose_uat(autoapprove=True)
            session.expect("DRY RUN: would approve UAT-approval for UAT")
            session.finish()
            self.assertEqual(session.votes(), [])

    def test_api_error_is_reported_and_restores_terminal(self):
        with TerminalSession(api_error=True) as session:
            session.choose_uat()
            session.send(b"approve\n")
            session.expect("Simulated Azure API failure")
            session.finish(expected_code=1)
            self.assertEqual(session.votes(), [])

    def test_refresh_interval_and_ctrl_c(self):
        with TerminalSession("--dry-run", "--interval", "30") as session:
            session.choose_uat()
            session.send(b"approve\n")
            session.expect("Refresh interval: 30s")
            session.expect("DRY RUN: would approve UAT-approval for UAT")
            session.send(b"+")
            session.expect("Next refresh: 25s")
            session.expect("Refresh interval: 25s")
            session.send(b"-")
            session.expect("Next refresh: 30s")
            session.expect("Refresh interval: 30s")
            session.send(b"r")
            session.expect("DRY RUN: would approve UAT-approval for UAT")
            session.request_exit()
            session.expect("Monitoring stopped.")
            session.finish()
            self.assertEqual(session.votes(), [])

    def test_timers_tick_without_polling_azure(self):
        with TerminalSession(URL.decode().strip(), "--interval", "30") as session:
            session.expect("Next refresh: 30s | Pipeline: 00:01:")
            calls = (session.root / "calls.jsonl").read_text()
            session.expect("Next refresh: 29s")
            session.expect("Next refresh: 28s")
            self.assertEqual((session.root / "calls.jsonl").read_text(), calls)
            elapsed = re.findall(rb"Watcher: 00:00:(\d+)", session.output)
            self.assertGreaterEqual(int(elapsed[-1]), 2)
            pipeline = re.findall(rb"Pipeline: 00:01:(\d+)", session.output)
            self.assertGreater(int(pipeline[-1]), int(pipeline[0]))
            session.send(b"r")
            session.expect("Build 123: inProgress")
            session.expect("Next refresh: 30s")
            session.request_exit()
            session.finish()
            self.assertEqual(session.votes(), [])

    def test_monitoring_frames_put_timers_below_metadata(self):
        with TerminalSession(URL.decode().strip(), "--interval", "30") as session:
            session.expect("+-- Pipeline info ")
            session.expect("Commit author: Test Author")
            session.expect("+-- Timers ")
            session.expect("Watcher:")
            session.expect("+-- Stages & approvals ")
            self.assertNotIn(b"Requested for:", session.output)
            session.send(b"+")
            session.expect("+-- Timers ")
            session.expect("Next refresh: 25s")
            session.expect("Refresh interval: 25s")
            session.request_exit()
            session.finish()

    def test_accidental_exit_keys_can_be_declined_without_stopping_watcher(self):
        with TerminalSession(URL.decode().strip(), "--interval", "30") as session:
            session.expect("+-- Stages & approvals ")
            for key, decline in [(b"q", b"n"), (b"q", b"\x1b")]:
                session.send(key)
                session.expect("Are you sure you want to exit?")
                session.send(decline)
                session.expect("+-- Pipeline info ")
                self.assertTrue(session.alive())
            session.send(b"r")
            session.expect("Build 123: inProgress")
            session.request_exit()
            session.finish()
            self.assertEqual(session.votes(), [])

    def test_monitoring_exits_only_on_two_quick_escapes(self):
        with TerminalSession(URL.decode().strip(), "--interval", "30") as session:
            session.expect("Next refresh: 30s")
            session.send(b"\x1b")
            session.expect("Press Esc again within one second to exit")
            session.expect("Next refresh: 28s")
            self.assertTrue(session.alive())
            session.send(b"\x1b")
            session.expect("Press Esc again within one second to exit")
            session.expect("Next refresh: 26s")
            self.assertTrue(session.alive())
            session.send(b"\x1b")
            session.expect("Press Esc again within one second to exit")
            session.send(b"\x1b")
            session.expect("Monitoring stopped.")
            session.finish()
            self.assertNotIn(b"Are you sure", session.output)

    def test_declining_selection_exit_preserves_selected_stages(self):
        with TerminalSession("--dry-run", "--once") as session:
            session.expect("Azure DevOps build URL:")
            session.send(URL)
            session.expect("> [ ] Build")
            session.send(b" ")
            session.expect("> [x] Build")
            session.send(b"\x1b")
            session.expect("Are you sure you want to exit?")
            session.send(b"n")
            session.expect("> [x] Build")
            session.send(b"\r")
            session.expect("Type 'approve'")
            session.send(b"approve\n")
            session.finish()
            self.assertEqual(session.votes(), [])


if __name__ == "__main__":
    unittest.main(verbosity=2)
