"""Disposable FoundationDB processes used by local tests and sizing runs."""

import contextlib
import json
import secrets
import shutil
import socket
import subprocess
import sys

from drill_support import wait_for


def stop(process):
    if process.poll() is None:
        process.kill()
    process.wait(timeout=15)


@contextlib.contextmanager
def reserved_addresses(count):
    """Keep every port bound until the caller hands it to its process."""
    with contextlib.ExitStack() as stack:
        held = {}
        for _ in range(count):
            sock = stack.enter_context(socket.socket())
            sock.bind(("127.0.0.1", 0))
            held[f"127.0.0.1:{sock.getsockname()[1]}"] = sock
        yield held


class Cluster:
    def __init__(self, directory, cleanup, count, *, cache_mib=256, memory_mib=4096):
        self.root = directory
        self.root.mkdir()
        self.cleanup = cleanup
        self.cache_mib = cache_mib
        self.memory_mib = memory_mib
        self.file = self.root / "test.cluster"
        self.processes = {}
        with reserved_addresses(count) as held:
            self.hosts = list(held)
            quorum = ",".join(self.hosts[:3])
            self.file.write_text(f"syncdrill:{secrets.token_hex(10)}@{quorum}\n")
            self.start(held)
        redundancy = "triple" if count >= 7 else "single"
        self.cli(f"configure new {redundancy} ssd", timeout=45)
        self.wait_healthy()

    def cli(self, command, timeout=8):
        output = subprocess.check_output(
            ["fdbcli", "-C", self.file, "--timeout", str(timeout), "--exec", command],
            text=True,
            cwd=self.root,
            timeout=timeout + 5,
        )
        if "ERROR:" in output:
            raise RuntimeError(output)
        return output.strip()

    def status(self):
        return json.loads(self.cli("status json"))

    def wait_healthy(self):
        def ready():
            for proc in self.processes.values():
                if proc.poll() is not None:
                    raise RuntimeError("private fdbserver exited")
            try:
                state = self.status()
                cluster = state["cluster"]
                data = cluster["data"]["state"]
                minimum = 3 if len(self.hosts) >= 7 else 1
                return (
                    state["client"]["database_status"]["available"]
                    and data["healthy"]
                    and data["min_replicas_remaining"] >= minimum
                    and cluster["recovery_state"]["name"] == "fully_recovered"
                )
            except (KeyError, ValueError, subprocess.SubprocessError):
                return False

        wait_for("healthy local cluster", ready, seconds=180)

    def start(self, held=None):
        for index, address in enumerate(self.hosts):
            if address in self.processes and self.processes[address].poll() is None:
                continue
            root = self.root / str(index)
            data = root / "data"
            data.mkdir(parents=True, exist_ok=True)
            command = [
                "fdbserver", "-C", self.file, "-d", data, "-L", root, "-p", address,
                "--locality-zoneid", f"zone{index}",
                "--locality-machineid", f"machine{index}",
                "--logsize", "10MiB", "-m", f"{self.memory_mib}MiB",
                "--cache-memory", f"{self.cache_mib}MiB",
            ]
            # fdbserver accepts a port number, not an inherited listener.
            # Release only this port, immediately before spawning. A restart
            # must reuse the original address from the cluster file.
            if held is not None:
                held[address].close()
            process = subprocess.Popen(command, cwd=root, stdout=sys.stderr)
            self.processes[address] = process
            self.cleanup.callback(stop, process)

    def lose_log(self):
        candidates = self.status()["cluster"]["processes"].values()
        # Prefer a non-coordinator, but placement can put all logs on
        # coordinators. Lose both log and storage files, including the ID.
        victim = min(
            (p for p in candidates
             if {"log", "storage"}.issubset(r["role"] for r in p["roles"])),
            key=lambda p: p["address"] in self.hosts[:3],
        )
        address = victim["address"]
        stop(self.processes[address])
        directory = self.root / str(self.hosts.index(address)) / "data"
        directory.rename(directory.with_name("lost"))
        return address, victim["locality"]["processid"]

    def crash(self):
        for process in self.processes.values():
            process.kill()
        for process in self.processes.values():
            process.wait(timeout=15)

    def agent(self):
        executable = shutil.which("backup_agent")
        if not executable:
            # Some packages install this mode of fdbbackup with a post-install link.
            executable = self.root / "backup_agent"
            executable.symlink_to(shutil.which("fdbbackup"))
        proc = subprocess.Popen([executable, "-C", self.file], cwd=self.root)
        self.cleanup.callback(stop, proc)
        return proc
