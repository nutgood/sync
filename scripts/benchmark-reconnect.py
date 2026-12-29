#!/usr/bin/env python3
"""Run the disposable PostgreSQL reconnect test with added network latency.

Python 3.11 and psycopg 3. See docs/impl/benchmarks/README.md for the
test database, S3 fixture and the Rust test binary. Only loopback is used.
"""
import argparse
import asyncio
import os
from pathlib import Path
import statistics
import sys
import tempfile
import time
from urllib.parse import urlsplit

import psycopg


async def requests(reader, writer):
    try:
        while data := await reader.read(256 * 1024):
            writer.write(data)
            await writer.drain()
    finally:
        writer.close()


async def responses(reader, writer, delay):
    # Timestamp on arrival. Sleeping after every socket write would charge a
    # full round trip for every buffer, even with pipelining or large replies.
    queue = asyncio.Queue(maxsize=64)

    async def receive():
        while data := await reader.read(256 * 1024):
            await queue.put((time.monotonic() + delay, data))
        await queue.put(None)

    try:
        async with asyncio.TaskGroup() as group:
            group.create_task(receive())
            while item := await queue.get():
                when, data = item
                await asyncio.sleep(max(0, when - time.monotonic()))
                writer.write(data)
                await writer.drain()
    finally:
        writer.close()


async def run_test(executable, case, env):
    """Run one ignored test and stream its output. A renamed test matches nothing and exits 0."""
    child = await asyncio.create_subprocess_exec(
        executable, "--ignored", "--exact", case, "--nocapture",
        env=env, stdout=asyncio.subprocess.PIPE, limit=1 << 24,
    )
    ran = False
    async for line in child.stdout:
        text = line.decode(errors="replace")
        print(text, end="", flush=True)
        ran |= "1 passed;" in text
    status = await child.wait()
    if status == 0 and not ran:
        print(f"{executable} has no test {case}", file=sys.stderr)
        return 1
    return status


async def run(args):
    key = "FSYNC_TEST_DATABASE_URL_FILE"
    url = urlsplit(Path(os.environ[key]).read_text().strip())
    if (url.scheme not in ("postgresql", "postgres") or url.hostname != "127.0.0.1"
            or not url.port or not url.netloc.endswith(f":{url.port}")
            or os.environ.get("FSYNC_TEST_FDB_CLUSTER_FILE")):
        raise ValueError("Use a disposable PostgreSQL URL at 127.0.0.1 with an explicit port")

    async def connect(client, output):
        try:
            source, sink = await asyncio.open_connection("127.0.0.1", url.port)
            async with asyncio.TaskGroup() as group:
                group.create_task(requests(client, sink))
                group.create_task(responses(source, output, args.delay_ms / 1000))
        except* OSError:
            output.close()  # Clients may discard their application connections.

    with tempfile.TemporaryDirectory() as tmp:
        async with await asyncio.start_server(connect, "127.0.0.1", 0) as server:
            port = server.sockets[0].getsockname()[1]
            dsn = url._replace(netloc=url.netloc.rsplit(":", 1)[0] + f":{port}").geturl()
            file = Path(tmp, "test-url")
            file.write_text(dsn + "\n")
            async with await psycopg.AsyncConnection.connect(dsn) as db:
                samples = []
                for _ in range(24):
                    start = time.monotonic()
                    await db.execute("SELECT 1")
                    samples.append(1000 * (time.monotonic() - start))
                median = statistics.median(samples[4:])
                print(f"POSTGRES added_ms={args.delay_ms} probe_ms={median:.3f}", flush=True)
            test = "subscribe_while_appending" if args.appending else "subscribe"
            if args.listing:
                test = "list_spaces"
            return await run_test(args.test_bin, f"reconnect::{test}_across_replicas",
                                  {**os.environ, key: str(file)})


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--test-bin", type=Path, required=True)
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--appending", action="store_true", help="Check live writes during reconnect")
    mode.add_argument("--listing", action="store_true", help="Time the initial inventory request")
    parser.add_argument("--delay-ms", type=int, choices=range(1, 21), default=1)
    raise SystemExit(asyncio.run(run(parser.parse_args())))
