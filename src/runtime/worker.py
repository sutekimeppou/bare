"""Helpers installed in each fresh Python execution."""

import ast
import atexit
import asyncio
import json
import os
import shutil
import socket
import struct
import subprocess
import sys
import tempfile
import traceback
from threading import Lock
from pathlib import Path

BASH_LIMIT = 8 * 1024 * 1024
INLINE_LIMIT = 8 * 1024
PREVIEW_EDGE = 1024
SPILL_LIMIT = 32 * 1024 * 1024
spill_bytes = 0
spill_lock = Lock()
artifacts = Path(sys.argv[1])
prelude = artifacts / "prelude.py"
prelude_path = os.path.realpath(prelude)
image_count = 0
staged_image_bytes = 0
image_lock = Lock()
bridge_socket = sys.argv[2]
IMAGE_SOURCE_LIMIT = int(sys.argv[3])
IMAGE_STAGING_LIMIT = int(sys.argv[4])
STORE_VALUE_LIMIT = int(sys.argv[5])
STORE_TOTAL_LIMIT = int(sys.argv[6])
transcript = Path(sys.argv[7])
output_dir = Path(sys.argv[8])
has_decisions = sys.argv[9:] == ["classify"]
STORE_HINT = (
    "Use store() for small state such as IDs, cursors, or summaries. "
    "Use image(path) for images. Keep large data in variables within a call "
    "or write it to a file for later calls."
)


def _entry(key, value, existing=False):
    encoded = json.dumps(value, allow_nan=False, ensure_ascii=False, separators=(",", ":"))
    size = len(encoded.encode())
    if not existing and size > STORE_VALUE_LIMIT:
        raise ValueError(
            f"store() value has {size:,} UTF-8 bytes of JSON; "
            f"the limit is {STORE_VALUE_LIMIT:,}. {STORE_HINT}"
        )
    return encoded, len(key.encode()) + size


store_lock = Lock()
store_input = artifacts / "store-input.json"
store_output = artifacts / "store-output.json"
# Immutable JSON and its cost travel together. Loading always returns a fresh object.
store_changes = {}
store_values = {}
if store_input.exists():
    store_values = {
        k: _entry(k, v, existing=True) for k, v in json.loads(store_input.read_bytes()).items()
    }

store_size = sum(cost for _, cost in store_values.values())


def store(key, value):
    """Save a small JSON value, or delete the key by passing None."""
    global store_changes, store_size
    if not isinstance(key, str):
        raise TypeError("Store keys must be strings")

    entry = None if value is None else _entry(key, value)
    with store_lock:
        if entry is None and key not in store_values:
            return
        size = store_size - store_values.get(key, (None, 0))[1] + (entry[1] if entry else 0)
        if size > STORE_TOTAL_LIMIT:
            raise ValueError(
                f"The store is full: keys and values would exceed {STORE_TOTAL_LIMIT:,} "
                f"UTF-8 bytes. Delete keys with store(key, None). {STORE_HINT}"
            )
        changes = store_changes.copy()
        changes[json.dumps(key, ensure_ascii=False)] = "null" if entry is None else entry[0]
        snapshot = "{" + ",".join(f"{k}:{v}" for k, v in changes.items()) + "}"
        staged = store_output.with_suffix(".tmp")
        staged.write_text(snapshot, encoding="utf-8")
        staged.replace(store_output)
        store_changes, store_size = changes, size
        if entry is None:
            del store_values[key]
        else:
            store_values[key] = entry


def load(key):
    """Read a saved value, or None if the key has not been saved."""
    if not isinstance(key, str):
        raise TypeError("Store keys must be strings")
    with store_lock:
        return json.loads(store_values[key][0]) if key in store_values else None


file_ops = set()
shell_ops = []
shell_bytes = 0


def save_activity():
    if shell_bytes > 1024 * 1024 or len(file_ops) >= 4096:
        return  # Fall back to the original invocation counts.
    if file_ops or shell_ops:
        files = [(op, path) for op, path in file_ops if os.path.isfile(path)]
        data = json.dumps((files, shell_ops))
        (artifacts / "activity").write_text(data, encoding="ascii")


def audit(event, args):
    if event not in ("open", "os.rename") or len(file_ops) >= 4096:
        return
    frame = sys._getframe(1)
    # Python 3.13 uses up to three pathlib frames before the script.
    for _ in range(4):
        if frame.f_code.co_filename in ("<bare>", "<prelude>"):
            break
        if not frame.f_back or not str(frame.f_globals.get("__name__")).startswith("pathlib"):
            return
        frame = frame.f_back
    else:
        return
    if event == "os.rename":
        path, write = args[1], True
    else:
        path, _, flags = args
        write = flags & (os.O_WRONLY | os.O_RDWR | os.O_CREAT | os.O_TRUNC)
    if isinstance(path, (str, bytes)):
        try:
            path = os.path.abspath(os.fsdecode(path))
            if os.path.realpath(path) != prelude_path:
                file_ops.add(("write" if write else "read", path))
        except OSError:
            pass


def bash(command, cwd=None):
    """Run Bash and capture stdout and stderr in stdout."""
    global shell_bytes
    try:
        effective_cwd = os.path.abspath(os.fsdecode(cwd)) if cwd is not None else os.getcwd()
    except FileNotFoundError:
        effective_cwd = ""
    source = os.fsdecode(command) if effective_cwd else ""
    with subprocess.Popen(
        ["bash", "-c", command],
        cwd=cwd,
        stdin=subprocess.DEVNULL,
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
    ) as process:
        with (artifacts / "commands").open("ab") as log:
            log.write(b".")

        data = process.stdout.read(BASH_LIMIT + 1)
        if len(data) > BASH_LIMIT:
            shutil.copyfileobj(process.stdout, _Discard())

        status = process.wait()
        shell_bytes += len(source) + len(effective_cwd) + 16
        if shell_bytes <= 1024 * 1024:
            shell_ops.append((effective_cwd, source, status))
        if len(data) > BASH_LIMIT:
            raise RuntimeError(
                f"Bash exited with status {status} but output exceeded 8 MiB. Redirect large output to a file."
            )
        return subprocess.CompletedProcess(command, status, stdout=data.decode("utf-8", errors="replace"))


class _Discard:
    def write(self, _chunk):
        pass


def preview(text):
    global spill_bytes
    data = text.encode("utf-8", errors="backslashreplace")
    if len(data) <= INLINE_LIMIT:
        return text

    with spill_lock:
        if spill_bytes + len(data) > SPILL_LIMIT:
            notice = "Full output not saved: 32 MiB per-call limit"
        else:
            spill_bytes += len(data)
            try:
                with tempfile.NamedTemporaryFile(dir=output_dir, suffix=".txt", delete=False) as file:
                    file.write(data)
                notice = f"Full output: {file.name} ({len(data)} bytes)"
            except OSError as error:
                notice = f"Full output not saved: {error}"

    head = data[:PREVIEW_EDGE].decode("utf-8", errors="ignore")
    tail = data[-PREVIEW_EDGE:].decode("utf-8", errors="ignore")
    return f"{head}\n[{notice}]\n{tail}"


class PrintedValue:
    # Let print format each argument in order, after writing the preceding ones.
    def __init__(self, value):
        self.value = value

    def __str__(self):
        return preview(str(self.value))


def show(*values, file=None, **options):
    target = sys.stdout if file is None else file
    if target is sys.__stdout__ or target is sys.__stderr__:
        values = map(PrintedValue, values)
    print(*values, file=file, **options)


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
        if not bridge_socket:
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
        if not bridge_socket:
            raise RuntimeError("No MCP servers are enabled in Bare's config.json")
        payload = json.dumps({"method": method, **fields}).encode("utf-8")
        if len(payload) > 256 * 1024:
            raise ValueError("MCP request exceeded 256 KiB")

        return _rpc(b"M", payload)


def wait(id, terminate=False):
    """Collect a background execution once, optionally stopping it first."""
    if type(id) is not int or id <= 0 or not isinstance(terminate, bool):
        raise ValueError("Expected a positive execution ID and a boolean terminate flag")
    if not bridge_socket:
        raise RuntimeError(f"Unknown or already collected execution #{id}")
    return _rpc(b"W", json.dumps({"id": id, "terminate": terminate}).encode())


def classify(model, state, questions):
    if not isinstance(state, dict) or not isinstance(questions, dict):
        raise TypeError("state and questions must be dicts")
    payload = json.dumps(
        {"model": model, "state": state, "questions": questions},
        ensure_ascii=False, allow_nan=False, separators=(",", ":"),
    ).encode("utf-8")
    if len(payload) > 16 * 1024 * 1024:
        raise ValueError("Decision request exceeded 16 MiB")
    return _rpc(b"D", payload)


def _rpc(kind, payload):
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as peer:
        peer.connect(bridge_socket)
        peer.sendall(kind + struct.pack("!I", len(payload)) + payload)
        with peer.makefile("rb") as stream:
            header = stream.read(4)
            if len(header) != 4:
                raise RuntimeError("Bare closed the bridge connection")
            size = struct.unpack("!I", header)[0]
            if size > 8 * 1024 * 1024:
                raise RuntimeError("Bridge response exceeded 8 MiB")
            reply = json.loads(stream.read(size))

    if "error" in reply:
        raise RuntimeError(reply["error"])
    return reply["result"]


source = sys.stdin.buffer.read()
sys.argv = ["<bare>"]
sys.path.insert(0, str(Path.cwd()))
script = compile(source, "<bare>", "exec", flags=ast.PyCF_ALLOW_TOP_LEVEL_AWAIT)
sys.addaudithook(audit)
atexit.register(save_activity)
namespace = {
    "__name__": "__main__",
    "bash": bash,
    "wait": wait,
    "print": show,
    "transcript": transcript,
    "prelude": prelude,
    "image": image,
    "mcp": Mcp(),
    **({"classify": classify} if has_decisions else {}),
    "store": store,
    "load": load,
}
try:
    if startup := prelude.read_text(encoding="utf-8"):
        exec(compile(startup, "<prelude>", "exec"), namespace)
except (Exception, SystemExit):
    traceback.print_exc()
namespace["prelude"] = prelude

pending = eval(script, namespace)
if pending is not None:
    asyncio.run(pending)
