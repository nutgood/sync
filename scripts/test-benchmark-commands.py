#!/usr/bin/env python3
"""Check that benchmark commands never replace a report or pass without running their test."""
import asyncio
import contextlib
import io
import os
from pathlib import Path
import runpy
import socket
import sys
import tempfile
import types
import unittest
from unittest import mock

SCRIPTS = Path(__file__).resolve().parent


def load(name, **modules):
    """Load a script without its optional dependencies."""
    fakes = {key.replace("_", "."): types.ModuleType(key.replace("_", ".")) for key in modules}
    for key, names in modules.items():
        for attribute in names:
            setattr(fakes[key.replace("_", ".")], attribute, None)
    with mock.patch.dict(sys.modules, fakes), mock.patch.object(sys, "path", [str(SCRIPTS), *sys.path]):
        return runpy.run_path(str(SCRIPTS / name))


def outcome(main, *arguments):
    errors = io.StringIO()
    with mock.patch.object(sys, "argv", ["command", *map(str, arguments)]):
        with contextlib.redirect_stderr(errors), contextlib.redirect_stdout(io.StringIO()):
            try:
                main()
            except SystemExit as stop:
                return stop.code, errors.getvalue()
    return 0, errors.getvalue()


class Commands(unittest.TestCase):
    def test_reconnect_fails_when_its_test_does_not_run(self):
        run_test = load("benchmark-reconnect.py", psycopg=())["run_test"]
        with tempfile.TemporaryDirectory() as tmp:
            binary = Path(tmp) / "test"

            def status(output, code):
                binary.write_text(f"#!/bin/sh\necho '{output}'\nexit {code}\n")
                binary.chmod(0o700)
                printed = io.StringIO()
                with contextlib.redirect_stdout(printed), contextlib.redirect_stderr(io.StringIO()):
                    result = asyncio.run(run_test(binary, "reconnect::case", dict(os.environ)))
                self.assertEqual(printed.getvalue(), output + "\n")
                return result

            self.assertEqual(status("test result: ok. 1 passed; 0 failed", 0), 0)
            self.assertEqual(status("test result: ok. 0 passed; 0 failed", 0), 1)
            self.assertEqual(status("test result: FAILED. 0 passed; 1 failed", 101), 101)

    def test_pgbench_gets_the_connection_settings_used_by_the_driver(self):
        driver = load("benchmark-postgres.py", psycopg=(), psycopg_conninfo=("conninfo_to_dict",))
        options = [types.SimpleNamespace(keyword=key, envvar=name) for key, name in [
            (b"dbname", b"PGDATABASE"), (b"application_name", b"PGAPPNAME"),
            (b"fallback_application_name", None),
        ]]
        libpq = mock.Mock()
        libpq.Conninfo.get_defaults.return_value = options
        with mock.patch.object(driver["psycopg"], "pq", libpq, create=True), \
                mock.patch.dict(driver["client_env"].__globals__, {"conninfo_to_dict": dict}), \
                mock.patch.dict(os.environ, {"PGHOST": "unrelated"}):
            env = driver["client_env"]({"dbname": "trial", "application_name": "test"})
            self.assertEqual(env["PGDATABASE"], "trial")
            self.assertEqual(env["PGAPPNAME"], "test")
            self.assertNotIn("PGHOST", env)
            with self.assertRaisesRegex(ValueError, "fallback_application_name"):
                driver["client_env"]({"fallback_application_name": "other"})

    def test_driver_and_pgbench_ignore_inherited_libpq_options(self):
        driver = load("benchmark-postgres.py", psycopg=(), psycopg_conninfo=("conninfo_to_dict",))
        libpq = mock.Mock()
        libpq.Conninfo.get_defaults.return_value = [
            mock.Mock(keyword=b"options", envvar=b"PGOPTIONS"),
        ]
        with (mock.patch.object(driver["psycopg"], "pq", libpq, create=True),
              mock.patch.dict(driver["client_env"].__globals__, conninfo_to_dict=dict),
              mock.patch.dict(os.environ, PGOPTIONS="-c synchronous_commit=off")):
            with driver["explicit_settings"]():
                self.assertNotIn("PGOPTIONS", os.environ)
                self.assertNotIn("PGOPTIONS", driver["client_env"]({}))
                setting = "-c synchronous_commit=on"
                self.assertEqual(driver["client_env"]({"options": setting})["PGOPTIONS"], setting)
            self.assertEqual(os.environ["PGOPTIONS"], "-c synchronous_commit=off")

    def test_database_ports_are_reserved_until_each_process_starts(self):
        cluster = load("fdb_support.py")["Cluster"]
        started = []
        with contextlib.ExitStack() as stack:
            directory = Path(stack.enter_context(tempfile.TemporaryDirectory()))

            def spawn(cmd, **kwargs):
                address = cmd[cmd.index("-p") + 1]
                def bind(endpoint):
                    host, port = endpoint.split(":")
                    sock = stack.enter_context(socket.socket())
                    sock.bind((host, int(port)))

                # The current address is free. All other coordinators
                # are either running or still reserved.
                bind(address)
                others = (directory / "db/test.cluster").read_text().strip().split("@")[1].split(",")
                for other in others:
                    if other != address:
                        with self.assertRaises(OSError):
                            bind(other)
                started.append(address)
                return mock.Mock()

            with (mock.patch.object(cluster, "cli"), mock.patch.object(cluster, "wait_healthy"),
                  mock.patch("subprocess.Popen", side_effect=spawn)):
                db = cluster(directory / "db", stack, 3)
                self.assertEqual(started, db.hosts)

    def test_existing_reports_are_kept(self):
        postgres = load("benchmark-postgres.py", psycopg=(), psycopg_conninfo=("conninfo_to_dict",))
        storage = load("test-storage.py")
        references = load("test-references.py")
        with tempfile.TemporaryDirectory() as tmp:
            report = Path(tmp) / "report"
            report.write_text("measured earlier")
            for main, option in [(postgres["main"], "--output"), (storage["run"], "--report"),
                                 (references["run"], "--report")]:
                with self.subTest(file=main.__globals__["__file__"]):
                    code, message = outcome(main, option, report)
                    self.assertEqual(code, 2)
                    self.assertIn(f"choose a new {option}", message)
                    self.assertEqual(report.read_text(), "measured earlier")


if __name__ == "__main__":
    unittest.main()
