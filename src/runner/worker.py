"""Helpers installed in each fresh Python execution."""

import ast
import asyncio
import json
import shutil
import socket
import struct
import subprocess
import sys
from threading import Lock
from pathlib import Path

OUTPUT_LIMIT = 24 * 1024
artifacts = Path(sys.argv[1])
image_count = 0
staged_image_bytes = 0
image_lock = Lock()
mcp_socket = sys.argv[2]
IMAGE_SOURCE_LIMIT = int(sys.argv[3])
IMAGE_STAGING_LIMIT = int(sys.argv[4])


def text(value):
    print(value)


def bash(command, capture=True):
    """Run Bash and capture stdout and stderr in stdout unless capture is False."""
    with subprocess.Popen(
        ["bash", "-c", command],
        stdin=subprocess.DEVNULL,
        stdout=subprocess.PIPE if capture else None,
        stderr=subprocess.STDOUT if capture else None,
    ) as process:
        with (artifacts / "commands").open("ab") as log:
            log.write(b".")

        output = None
        if capture:
            data = process.stdout.read(OUTPUT_LIMIT + 1)
            if len(data) > OUTPUT_LIMIT:
                shutil.copyfileobj(process.stdout, _Discard())
            output = data[:OUTPUT_LIMIT].decode("utf-8", errors="replace")
            if len(data) > OUTPUT_LIMIT:
                output += "\n[Captured output clipped]"

        return subprocess.CompletedProcess(command, process.wait(), stdout=output)


class _Discard:
    def write(self, _chunk):
        pass


def image(path):
    """Attach a PNG, JPEG, WebP, or GIF file to the tool result."""
    global image_count, staged_image_bytes

    path = Path(path)
    if not path.is_file():
        raise ValueError("Pass a path to an image file")

    with image_lock:
        with path.open("rb") as source:
            data = source.read(IMAGE_SOURCE_LIMIT + 1)
        if len(data) > IMAGE_SOURCE_LIMIT:
            raise ValueError(f"Source images must be {IMAGE_SOURCE_LIMIT // (1024 * 1024)} MiB or smaller")

        # Charge at least one block per file so tiny inputs cannot create unlimited artifacts.
        staged_bytes = max(len(data), 4096)
        if staged_image_bytes + staged_bytes > IMAGE_STAGING_LIMIT:
            raise ValueError(f"Staged images must total {IMAGE_STAGING_LIMIT // (1024 * 1024)} MiB or less per tool call")

        (artifacts / f"image-{image_count}").write_bytes(data)
        staged_image_bytes += staged_bytes
        image_count += 1


class Mcp:
    """Discover and call MCP tools through Bare."""

    def servers(self):
        if not mcp_socket:
            return []
        return self._request("servers")

    def tools(self, server, query=None):
        return self._request("tools", server=server, query=query)

    def describe(self, server, tool):
        return self._request("describe", server=server, tool=tool)

    def call(self, server, tool, arguments=None):
        if arguments is not None and not isinstance(arguments, dict):
            raise TypeError("MCP arguments must be a dict")
        return self._request(
            "call", server=server, tool=tool,
            arguments={} if arguments is None else arguments,
        )

    @staticmethod
    def _request(method, **fields):
        if not mcp_socket:
            raise RuntimeError("No MCP servers are enabled in Bare's config.json")
        payload = json.dumps({"method": method, **fields}).encode("utf-8")
        if len(payload) > 256 * 1024:
            raise ValueError("MCP request exceeded 256 KiB")

        with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as peer:
            peer.connect(mcp_socket)
            peer.sendall(struct.pack("!I", len(payload)) + payload)
            with peer.makefile("rb") as stream:
                header = stream.read(4)
                if len(header) != 4:
                    raise RuntimeError("Bare closed the MCP connection")
                size = struct.unpack("!I", header)[0]
                if size > 8 * 1024 * 1024:
                    raise RuntimeError("MCP response exceeded 8 MiB")
                reply = json.loads(stream.read(size))

        if "error" in reply:
            raise RuntimeError(reply["error"])
        return reply["result"]


source = sys.stdin.buffer.read()
sys.argv = ["<bare>"]
sys.path.insert(0, str(Path.cwd()))
script = compile(source, "<bare>", "exec", flags=ast.PyCF_ALLOW_TOP_LEVEL_AWAIT)
pending = eval(
    script,
    {"__name__": "__main__", "bash": bash, "text": text, "image": image, "mcp": Mcp()},
)
if pending is not None:
    asyncio.run(pending)
