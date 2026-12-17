"""Run under a private display against a closed, synthetic 100k fixture."""

import asyncio
import collections
import math
from pathlib import Path
import shutil
import sqlite3
import sys
import tempfile
import time


async def respond(reader, writer):
    try:
        await reader.readuntil(b"\r\n\r\n")
        writer.write(b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\nload")
        await writer.drain()
    finally:
        writer.close()


async def fetch(proxy, origin, index):
    reader, writer = await asyncio.open_connection("127.0.0.1", proxy)
    try:
        host = f"127.0.0.1:{origin}"
        writer.write((f"GET http://{host}/load/{index} HTTP/1.1\r\n"
                      f"Host: {host}\r\nConnection: close\r\n\r\n").encode())
        await writer.drain()
        headers = await reader.readuntil(b"\r\n\r\n")
        if not headers.startswith(b"HTTP/1.1 200 ") or await reader.readexactly(4) != b"load":
            raise RuntimeError("unexpected fixture response")
    finally:
        writer.close()


async def stream(proxy, origin):
    start = time.monotonic()
    pending = set()
    for index in range(60000):
        await asyncio.sleep(max(0, start + index / 100 - time.monotonic()))
        pending.add(asyncio.create_task(asyncio.wait_for(fetch(proxy, origin, index), 15)))
        if len(pending) >= 64:
            done, pending = await asyncio.wait(pending, return_when=asyncio.FIRST_COMPLETED)
            for task in done:
                task.result()
    await asyncio.gather(*pending)
    print("60000 responses in seconds", time.monotonic() - start, flush=True)


async def measure(binary, project, origin):
    samples = collections.defaultdict(list)
    start = time.monotonic()
    process = await asyncio.create_subprocess_exec(
        binary, "--smoke-performance", "--open", project, stderr=asyncio.subprocess.PIPE)
    traffic = None
    try:
        async for raw in process.stderr:
            line = raw.decode(errors="replace").strip()
            if not line.startswith("perf "):
                print(line, flush=True)
                continue
            _, kind, *values = line.split()
            if kind == "listener":
                print("launch to listener seconds", time.monotonic() - start, flush=True)
                traffic = asyncio.create_task(stream(int(values[0].split(":")[1]), origin))
            elif kind == "gauge":
                status = Path(f"/proc/{process.pid}/status").read_text().splitlines()
                rss = next(row for row in status if row.startswith("VmRSS:"))
                print(line, rss, flush=True)
                if int(values[2]) >= 100000:
                    raise RuntimeError("history residency exceeded budget")
            elif kind == "failed":
                raise RuntimeError(line)
            else:
                samples[kind].append(int(values[0]))
            if traffic and traffic.done():
                traffic.result()
        if await process.wait() or traffic is None:
            raise RuntimeError("desktop probe failed")
        await traffic
    finally:
        if process.returncode is None:
            process.kill()
            await process.wait()
        if traffic and not traffic.done():
            traffic.cancel()
    for kind in ("scroll", "detail", "filter", "switch"):
        values = sorted(samples[kind])
        print(kind, len(values), "p95 ms", values[math.ceil(len(values) * .95) - 1] / 1000)
    with sqlite3.connect(project) as database:
        result = database.execute("SELECT COUNT(*), COUNT(DISTINCT path) FROM exchanges "
                                  "WHERE id > 100000 AND status_code = 200 AND state = 'complete'").fetchone()
        if result != (60000, 60000):
            raise RuntimeError(f"incorrect committed counts: {result}")
        print("committed", result)


async def main(binary, fixture):
    with tempfile.TemporaryDirectory() as directory:
        project = Path(directory) / "load.wbproj"
        shutil.copyfile(fixture, project)
        with sqlite3.connect(project) as database:
            if database.execute("SELECT COUNT(*), MAX(id) FROM exchanges").fetchone() != (100000, 100000):
                raise ValueError("expected a fresh 100k fixture")
        database.close()
        async with await asyncio.start_server(respond, "127.0.0.1", 0) as server:
            await asyncio.wait_for(measure(binary, project, server.sockets[0].getsockname()[1]), 720)


if __name__ == "__main__":
    asyncio.run(main(*sys.argv[1:]))
