"""Helpers installed in each fresh Python execution."""

import ast
import asyncio
import copy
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
STORE_VALUE_LIMIT = int(sys.argv[5])
STORE_TOTAL_LIMIT = int(sys.argv[6])
STORE_HINT = (
    "Use store() for small state such as IDs, cursors, or summaries. "
    "Use image(path) for images. Keep large data in variables within a call "
    "or write it to a file for later calls."
)


def _utf16_length(value):
    return len(value.encode("utf-16-le", errors="surrogatepass")) // 2


def _store_json(value):
    encoded = json.dumps(value, allow_nan=False, ensure_ascii=False, separators=(",", ":"))
    # Count Unicode as JSON.stringify does: escape lone surrogates, but not pairs.
    utf16 = encoded.encode("utf-16-le", errors="surrogatepass")
    encoded = utf16.decode("utf-16-le", errors="surrogatepass")
    return encoded.encode("utf-8", errors="backslashreplace").decode("utf-8")


store_lock = Lock()
store_input = artifacts / "store-input.json"
store_values = json.loads(store_input.read_bytes()) if store_input.exists() else {}
store_output = artifacts / "store-output.json"
store_sizes = {
    key: _utf16_length(key) + _utf16_length(_store_json(value))
    for key, value in store_values.items()
}
store_total = sum(store_sizes.values())


def store(key, value):
    """Save a small JSON value, or delete the key by passing None."""
    global store_values, store_total

    if not isinstance(key, str):
        raise TypeError("Store keys must be strings")

    entry_size = 0
    if value is not None:
        encoded = _store_json(value)
        value_size = _utf16_length(encoded)
        if value_size > STORE_VALUE_LIMIT:
            raise ValueError(
                f"store() value has {value_size:,} UTF-16 code units of JSON; "
                f"the limit is {STORE_VALUE_LIMIT:,}. {STORE_HINT}"
            )

        entry_size = _utf16_length(key) + value_size
        value = json.loads(encoded)

    with store_lock:
        total = store_total - store_sizes.get(key, 0) + entry_size
        if total > STORE_TOTAL_LIMIT:
            raise ValueError(
                f"The store is full: keys and values would exceed {STORE_TOTAL_LIMIT:,} "
                f"UTF-16 code units. Delete keys with store(key, None). {STORE_HINT}"
            )

        values = store_values.copy()
        if value is None:
            if key not in values:
                return
            del values[key]
        else:
            values[key] = value

        snapshot = json.dumps(values, separators=(",", ":"))
        staged = store_output.with_suffix(".tmp")
        staged.write_text(snapshot, encoding="ascii")
        staged.replace(store_output)

        store_values = values
        store_total = total
        if value is None:
            del store_sizes[key]
        else:
            store_sizes[key] = entry_size


def load(key):
    """Read a saved value, or None if the key has not been saved."""
    if not isinstance(key, str):
        raise TypeError("Store keys must be strings")

    with store_lock:
        return copy.deepcopy(store_values.get(key))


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
    {
        "__name__": "__main__",
        "bash": bash,
        "text": text,
        "image": image,
        "mcp": Mcp(),
        "store": store,
        "load": load,
    },
)
if pending is not None:
    asyncio.run(pending)
