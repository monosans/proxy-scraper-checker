#!/usr/bin/env python3
"""Puts the server mode to work, for the `server` workload.

Starts COMMAND, which runs the program with bench/config.server.toml, and waits
until it has all the working proxies of bench/live_server.py. Then it does what
clients do: opens connections through the rotating proxy over HTTP and SOCKS5,
and asks the API for proxies. After that it stops the program and exits with
its exit code.

With --settled there is a pause before the stop, long enough for the pool's own
checks and for memory to go back to the system, as a server spends most of its
life waiting. The memory it still holds then goes to FILE, in KB. COMMAND is
time(1) then, with the program as its child. Or --pid names a program that
already runs, and stopping it is up to the caller.

Everything stays on 127.0.0.1.

Usage: python3 bench/server_load.py [--requests N] COMMAND...
       python3 bench/server_load.py --settled FILE COMMAND...
       python3 bench/server_load.py --settled FILE --pid PID
"""

from __future__ import annotations

import argparse
import asyncio
import json
import logging
import os
import pathlib
import signal
import ssl
import subprocess
import sys
import time

PORT = 18445
SITE_PORT = 18444
WORKING = 300
# A closed connection keeps its port for 30 seconds on macOS and two minutes on
# Windows, and both have only 16384 of them for three connections a request.
# Linux takes such a port again when it needs one.
REQUESTS = 20_000 if sys.platform == "linux" else 4_000
CLIENTS = 64
# Every proxy is checked again within 23 to 38 seconds after it's found.
PAUSE = 35.0
# Under QEMU the first round of checks takes minutes. A program that somebody
# else started runs natively, and if it ends nothing here notices.
READY_TIMEOUT = 900.0
NATIVE_READY_TIMEOUT = 120.0
REQUEST_TIMEOUT = 120.0


async def connect() -> tuple[asyncio.StreamReader, asyncio.StreamWriter]:
    for _ in range(10):
        try:
            return await asyncio.open_connection("127.0.0.1", PORT)
        except OSError as e:
            # ERROR_DUP_NAME: Windows picked the port of a closed connection. It
            # picks another one the next time.
            if getattr(e, "winerror", None) != 52:
                raise
    return await asyncio.open_connection("127.0.0.1", PORT)


async def api(path: str) -> bytes:
    reader, writer = await connect()
    try:
        writer.write(f"GET {path} HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n".encode())
        answer = await reader.read()
    finally:
        writer.close()
    head, _, body = answer.partition(b"\r\n\r\n")
    if not head.startswith(b"HTTP/1.1 200 "):
        raise ConnectionError(f"{path}: {head[:80]!r}")
    return body


async def wait_until_ready(process: subprocess.Popen[bytes] | None) -> None:
    deadline = time.monotonic() + (READY_TIMEOUT if process else NATIVE_READY_TIMEOUT)
    status: object = "nothing"
    while time.monotonic() < deadline:
        if process and process.poll() is not None:
            sys.exit(f"the program ended with {process.returncode}")
        try:
            left = deadline - time.monotonic()
            status = json.loads(await asyncio.wait_for(api("/status"), left))
        except (OSError, asyncio.TimeoutError):
            pass  # not listening yet
        else:
            if status["status"] == "ready":
                break
        await asyncio.sleep(0.1)
    ready = {"status": "ready", "proxies": WORKING}
    if not isinstance(status, dict) or not ready.items() <= status.items():
        sys.exit(f"the server has to find {WORKING} working proxies, it said {status}")


async def through_proxy(number: int, context: ssl.SSLContext) -> None:
    reader, writer = await connect()
    try:
        if number % 2:
            writer.write(
                f"CONNECT 127.0.0.1:{SITE_PORT} HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n".encode()
            )
            head = await reader.readuntil(b"\r\n\r\n")
            if not head.startswith(b"HTTP/1.1 200 "):
                raise ConnectionError(head.decode())
        else:
            address = bytes([127, 0, 0, 1]) + SITE_PORT.to_bytes(2, "big")
            writer.write(b"\x05\x01\x00")
            await reader.readexactly(2)
            writer.write(b"\x05\x01\x00\x01" + address)
            if (await reader.readexactly(10))[1]:
                raise ConnectionError("SOCKS5 refused")
        # StreamWriter.start_tls needs Python 3.11, and older ones run this too.
        loop = asyncio.get_running_loop()
        protocol = writer.transport.get_protocol()
        transport = await loop.start_tls(writer.transport, protocol, context)
        assert transport is not None
        transport.write(b"GET /ip HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n")
        answer = await reader.read()
        transport.close()
        if b"203.0.113." not in answer:
            raise ConnectionError(f"wrong answer {answer[:80]!r}")
    finally:
        writer.close()


async def put_to_work(requests: int) -> None:
    # The program doesn't look into the tunnel, so neither does this.
    context = ssl._create_unverified_context()  # noqa: S323
    failed = 0
    work = iter(range(requests))

    async def client() -> None:
        nonlocal failed
        for number in work:
            try:
                if number % 3 != 2:
                    request = through_proxy(number, context)
                else:
                    request = api("/proxies" if number % 30 == 2 else "/proxy")
                await asyncio.wait_for(request, REQUEST_TIMEOUT)
            except (OSError, ssl.SSLError, asyncio.IncompleteReadError, asyncio.TimeoutError) as e:
                failed += 1
                if failed <= 5:
                    print(f"request {number}: {e!r}", file=sys.stderr)

    await asyncio.gather(*(client() for _ in range(CLIENTS)))
    if failed:
        sys.exit(f"{failed} of {requests} requests failed")


def resident_kb(pid: int) -> int:
    if sys.platform == "linux":
        for line in pathlib.Path(f"/proc/{pid}/status").read_text().splitlines():
            if line.startswith("VmRSS:"):
                return int(line.split()[1])
        sys.exit(f"process {pid} has no VmRSS")
    if sys.platform == "win32":
        command = ["powershell", "-NoProfile", "-Command", f"(Get-Process -Id {pid}).WorkingSet64"]
        return int(subprocess.check_output(command)) // 1024
    return int(subprocess.check_output(["ps", "-o", "rss=", "-p", str(pid)]))


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--requests", type=int, default=REQUESTS)
    parser.add_argument("--settled")
    parser.add_argument("--pid", type=int)
    parser.add_argument("command", nargs=argparse.REMAINDER)
    args = parser.parse_args()
    # It warns about every connection that TLS was started on this way.
    logging.getLogger("asyncio").setLevel(logging.ERROR)

    process = None
    pid = args.pid
    if pid is None:
        flags = 0
        if sys.platform == "win32":
            # It can only stop a program that has a process group of its own, and
            # doesn't find one by a relative path with slashes.
            flags = subprocess.CREATE_NEW_PROCESS_GROUP
            args.command[0] = os.path.abspath(args.command[0])
        process = subprocess.Popen(args.command, creationflags=flags)
    try:
        asyncio.run(wait_until_ready(process))
        asyncio.run(put_to_work(args.requests))
        if args.settled:
            if process:
                pid = int(subprocess.check_output(["pgrep", "-P", str(process.pid)]))
            time.sleep(PAUSE)
            pathlib.Path(args.settled).write_text(f"{resident_kb(pid)}\n")
        if process is None:
            return
        if sys.platform == "win32":
            process.send_signal(signal.CTRL_BREAK_EVENT)
        else:
            os.kill(pid or process.pid, signal.SIGTERM)
        sys.exit(process.wait(60))
    finally:
        # Only what failed is still running.
        if process and process.poll() is None:
            if args.settled:
                subprocess.run(["pkill", "-KILL", "-P", str(process.pid)])
            process.kill()
            process.wait()


if __name__ == "__main__":
    main()
