#!/usr/bin/env python3
"""Loopback stand-ins for a real run's network, for the `live` and
`server` workloads.

A real run fetches its proxy lists over HTTPS, finds most proxies dead or
broken, and checks the rest all the way: through the proxy to check_url, a
verified TLS handshake, and the exit IP in the body. The other workloads stop
at a refused connect or an untrusted certificate. This server provides the
whole path on 127.0.0.1:

- an HTTPS site that serves the proxy list and answers checks with an exit IP;
- working HTTP, SOCKS4 and SOCKS5 proxies, which always tunnel to that site;
- broken ones, which refuse the request the way bad public proxies do;
- dead ones, listed on ports nothing listens on.

Its certificate must be trusted by the program under test, see pgo_train.sh.
Nothing here dials anything but the site.

Usage: python3 bench/live_server.py --port 18444 --cert leaf.pem --key leaf.key
"""

from __future__ import annotations

import argparse
import asyncio
import contextlib
import itertools
import ssl
import sys
from collections.abc import Awaitable, Callable, Iterator

# Per protocol. About one listed proxy in twenty works, as in public lists.
WORKING = 100
BROKEN = 100
DEAD = 2000
FIRST_PORT = 21000
FIRST_DEAD_PORT = 22000
SCHEMES = ("http", "socks4", "socks5")


def proxy_list() -> bytes:
    lines = []
    port = FIRST_PORT
    for count in (WORKING, BROKEN):
        for scheme in SCHEMES:
            lines.extend(f"{scheme}://127.0.0.1:{p}" for p in range(port, port + count))
            port += count
    for i, scheme in enumerate(SCHEMES):
        first = FIRST_DEAD_PORT + i * DEAD
        lines.extend(f"{scheme}://127.0.0.1:{p}" for p in range(first, first + DEAD))
    return ("\n".join(lines) + "\n").encode()


async def close(writer: asyncio.StreamWriter) -> None:
    writer.close()
    with contextlib.suppress(OSError, ssl.SSLError):
        await writer.wait_closed()


async def pipe(reader: asyncio.StreamReader, writer: asyncio.StreamWriter) -> None:
    try:
        while data := await reader.read(65536):
            writer.write(data)
            await writer.drain()
    except OSError:
        pass
    finally:
        await close(writer)


async def tunnel(reader: asyncio.StreamReader, writer: asyncio.StreamWriter, site: int) -> None:
    site_reader, site_writer = await asyncio.open_connection("127.0.0.1", site)
    await asyncio.gather(pipe(reader, site_writer), pipe(site_reader, writer))


async def http_proxy(
    reader: asyncio.StreamReader, writer: asyncio.StreamWriter, site: int, works: bool
) -> None:
    await reader.readuntil(b"\r\n\r\n")
    if not works:
        writer.write(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n")
        return
    writer.write(b"HTTP/1.1 200 Connection established\r\n\r\n")
    await tunnel(reader, writer, site)


async def socks4_proxy(
    reader: asyncio.StreamReader, writer: asyncio.StreamWriter, site: int, works: bool
) -> None:
    request = await reader.readexactly(8)
    await reader.readuntil(b"\0")  # user ID
    if request[4:7] == b"\0\0\0" and request[7]:  # SOCKS4a: a host name follows
        await reader.readuntil(b"\0")
    writer.write(b"\0" + (b"\x5a" if works else b"\x5b") + bytes(6))
    if works:
        await tunnel(reader, writer, site)


async def socks5_proxy(
    reader: asyncio.StreamReader, writer: asyncio.StreamWriter, site: int, works: bool
) -> None:
    _, methods = await reader.readexactly(2)
    await reader.readexactly(methods)
    writer.write(b"\x05\x00")
    *_, address_type = await reader.readexactly(4)
    if address_type == 3:
        (length,) = await reader.readexactly(1)
        await reader.readexactly(length)
    else:
        await reader.readexactly(16 if address_type == 4 else 4)
    await reader.readexactly(2)  # port
    # 0x05 is "connection refused".
    writer.write(b"\x05" + (b"\x00" if works else b"\x05") + b"\x00\x01" + bytes(6))
    if works:
        await tunnel(reader, writer, site)


async def site_handler(
    reader: asyncio.StreamReader, writer: asyncio.StreamWriter, listing: bytes, exits: Iterator[int]
) -> None:
    request = await reader.readuntil(b"\r\n\r\n")
    if request.startswith(b"GET /proxies.txt "):
        body = listing
    else:
        # Documentation addresses, varied like the exits of different proxies.
        body = f"203.0.113.{next(exits) % 254 + 1}\n".encode()
    writer.write(
        b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nConnection: close\r\n"
        + f"Content-Length: {len(body)}\r\n\r\n".encode()
        + body
    )
    await writer.drain()


Handler = Callable[[asyncio.StreamReader, asyncio.StreamWriter], Awaitable[None]]


def serve(handler: Callable[..., Awaitable[None]], *args: object) -> Handler:
    async def wrapped(reader: asyncio.StreamReader, writer: asyncio.StreamWriter) -> None:
        try:
            await handler(reader, writer, *args)
        except (OSError, ssl.SSLError, asyncio.IncompleteReadError, asyncio.LimitOverrunError):
            pass
        finally:
            await close(writer)

    return wrapped


async def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--port", type=int, required=True)
    parser.add_argument("--cert", required=True)
    parser.add_argument("--key", required=True)
    args = parser.parse_args()

    context = ssl.create_default_context(ssl.Purpose.CLIENT_AUTH)
    context.load_cert_chain(args.cert, args.key)
    context.set_alpn_protocols(["http/1.1"])

    servers = []
    port = FIRST_PORT
    for works, count in ((True, WORKING), (False, BROKEN)):
        for handler in (http_proxy, socks4_proxy, socks5_proxy):
            for p in range(port, port + count):
                servers.append(
                    await asyncio.start_server(
                        serve(handler, args.port, works), "127.0.0.1", p, backlog=512
                    )
                )
            port += count
    # Last, so that a client that reaches the site finds every proxy listening.
    servers.append(
        await asyncio.start_server(
            serve(site_handler, proxy_list(), itertools.count()), "127.0.0.1", args.port, ssl=context, backlog=1024
        )
    )
    print(f"READY {args.port}", flush=True)
    await asyncio.Event().wait()


if __name__ == "__main__":
    if sys.platform != "win32":
        import resource

        # Six hundred listeners plus two sockets per tunnelled check.
        soft, hard = resource.getrlimit(resource.RLIMIT_NOFILE)
        target = 8192 if hard == resource.RLIM_INFINITY else min(8192, hard)
        if soft < target:
            resource.setrlimit(resource.RLIMIT_NOFILE, (target, hard))
    asyncio.run(main())
