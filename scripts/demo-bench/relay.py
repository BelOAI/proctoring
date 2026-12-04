"""Keep signed S3 requests byte-for-byte identical on both sides of the API pod."""

import asyncio


async def pipe(reader, writer):
    while data := await reader.read(65536):
        writer.write(data)
        await writer.drain()
    writer.write_eof()


async def relay(reader, writer):
    upstream = None
    try:
        source, upstream = await asyncio.open_connection("storage", 9090)
        await asyncio.gather(pipe(reader, upstream), pipe(source, writer))
    except (OSError, RuntimeError):
        pass
    finally:
        if upstream is not None:
            upstream.close()
        writer.close()


async def main():
    async with await asyncio.start_server(relay, "127.0.0.1", 19090) as server:
        await server.serve_forever()


asyncio.run(main())
