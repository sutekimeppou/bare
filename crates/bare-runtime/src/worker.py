"""Helpers installed in each fresh Python execution."""

import ast
import atexit
import asyncio
import io
import json
import os
import shutil
import socket
import struct
import subprocess
import sys
import tempfile
from contextlib import nullcontext
from threading import Lock
from pathlib import Path

BASH_LIMIT = 8 * 1024 * 1024
INLINE_LIMIT = 8 * 1024
PREVIEW_EDGE = 1024
SPILL_LIMIT = 32 * 1024 * 1024
spill_bytes = 0
spill_lock = Lock()
artifacts = Path(sys.argv[1])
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


def _utf16_length(value):
    return len(value.encode("utf-16-le", errors="surrogatepass")) // 2


def _store_json(value):
    encoded = json.dumps(value, allow_nan=False, ensure_ascii=False, separators=(",", ":"))
    # Count Unicode as JSON.stringify does: escape lone surrogates, but not pairs.
    utf16 = encoded.encode("utf-16-le", errors="surrogatepass")
    encoded = utf16.decode("utf-16-le", errors="surrogatepass")
    return encoded.encode("utf-8", errors="backslashreplace").decode("utf-8")


def _entry(key, value):
    encoded = _store_json(value)
    size = _utf16_length(encoded)
    if size > STORE_VALUE_LIMIT:
        raise ValueError(
            f"store() value has {size:,} UTF-16 code units of JSON; "
            f"the limit is {STORE_VALUE_LIMIT:,}. {STORE_HINT}"
        )
    return encoded, _utf16_length(key) + size


store_lock = Lock()
store_input = artifacts / "store-input.json"
store_output = artifacts / "store-output.json"
# Immutable JSON and its cost travel together. Loading always returns a fresh object.
store_changes = {}
store_values = {}
if store_input.exists():
    store_values = {k: _entry(k, v) for k, v in json.loads(store_input.read_bytes()).items()}


def store(key, value):
    """Save a small JSON value, or delete the key by passing None."""
    global store_values
    if not isinstance(key, str):
        raise TypeError("Store keys must be strings")

    entry = None if value is None else _entry(key, value)
    with store_lock:
        values = store_values.copy()
        if entry is None:
            if values.pop(key, None) is None:
                return
        else:
            values[key] = entry
        if sum(cost for _, cost in values.values()) > STORE_TOTAL_LIMIT:
            raise ValueError(
                f"The store is full: keys and values would exceed {STORE_TOTAL_LIMIT:,} "
                f"UTF-16 code units. Delete keys with store(key, None). {STORE_HINT}"
            )
        store_changes[key] = "null" if entry is None else entry[0]
        snapshot = ",".join(f"{json.dumps(k)}:{v}" for k, v in store_changes.items())
        staged = store_output.with_suffix(".tmp")
        staged.write_text("{" + snapshot + "}", encoding="utf-8")
        staged.replace(store_output)
        store_values = values


def load(key):
    """Read a saved value, or None if the key has not been saved."""
    if not isinstance(key, str):
        raise TypeError("Store keys must be strings")
    with store_lock:
        return json.loads(store_values[key][0]) if key in store_values else None


# Only observe successful calls made by tool code, not imports or worker I/O.
file_ops = set()
shell_ops = []
shell_bytes = 0
pending_io = {}


def save_activity():
    if shell_bytes > 1024 * 1024 or len(file_ops) >= 4096:
        return  # Fall back to the original invocation counts.
    if file_ops or shell_ops:
        files = [(op, path) for op, path in file_ops
                 if ("write", path) not in file_ops or os.path.isfile(path)]
        data = json.dumps((files, shell_ops))
        (artifacts / "activity").write_text(data, encoding="ascii")


def record_file(operation, path):
    if len(file_ops) < 4096 and isinstance(path, (Path, str, bytes)):
        try:
            path = os.path.abspath(os.fsdecode(path))
            if os.path.isfile(path):
                file_ops.add((operation, path))
        except FileNotFoundError:
            pass  # The script removed its current directory.


def opened(path, mode):
    record_file("write" if any(c in mode for c in "wax") else "read", path)


def path_return(code, offset, result):
    frame = sys._getframe(1)
    if not frame.f_back or frame.f_back.f_code.co_filename != "<bare>":
        return
    if code.co_name == "open":
        opened(result.name, result.mode)
    elif code.co_name in ("rename", "replace"):
        record_file("write", result)
    else:
        record_file(code.co_name.split("_")[0], frame.f_locals["self"])


# Audit supplies the arguments; C_RETURN confirms the operation succeeded.
def audit(event, args):
    if event not in ("open", "os.rename"):
        return
    # A custom opener may itself call open() before the outer call returns.
    frame = sys._getframe(1)
    if frame.f_code.co_filename == "<bare>":
        if event == "open" and args[1] is not None:
            pending_io[id(frame)] = args[:2]
        elif event == "os.rename":
            pending_io[id(frame)] = (args[1], "w") if args[3] == -1 else None


def io_failed(code, offset, func, first):
    pending_io.pop(id(sys._getframe(1)), None)


def io_return(code, offset, func, first):
    if func is open or func is os.replace or func is os.rename:
        if pending := pending_io.pop(id(sys._getframe(1)), None):
            opened(*pending)
    elif type(first) in (io.TextIOWrapper, io.BufferedReader, io.BufferedWriter, io.BufferedRandom, io.FileIO):
        name = getattr(func, "__name__", None)
        # Ordinary opens were already recorded, relative to the cwd at open time.
        if name in ("read", "readline", "readlines", "write", "writelines") and "+" in getattr(first, "mode", ""):
            record_file("write" if name.startswith("write") else "read", first.name)


def monitor(script):
    tool = 3
    events = sys.monitoring.events
    sys.monitoring.use_tool_id(tool, "Bare")
    sys.monitoring.register_callback(tool, events.PY_RETURN, path_return)
    for method in (Path.read_text, Path.read_bytes, Path.write_text, Path.write_bytes, Path.open, Path.rename, Path.replace):
        sys.monitoring.set_local_events(tool, method.__code__, events.PY_RETURN)
    sys.addaudithook(audit)
    sys.monitoring.register_callback(tool, events.C_RETURN, io_return)
    sys.monitoring.register_callback(tool, events.C_RAISE, io_failed)
    pending = [script]
    while pending:
        code = pending.pop()
        if not {"open", "rename", "replace", "read", "readline", "readlines", "write", "writelines"}.isdisjoint(code.co_names):
            sys.monitoring.set_local_events(tool, code, events.CALL)
        pending.extend(c for c in code.co_consts if isinstance(c, type(script)))
    atexit.register(save_activity)


def git_results(trace):
    # A later command can mask a failed commit or push. Pair Git's own exit
    # events with its arguments, excluding helpers and hooks spawned by Git.
    if trace is None:
        return []
    data = trace.read(1024 * 1024 + 1)
    if len(data) > 1024 * 1024:
        return []
    pending = {}
    results = []
    for line in data.splitlines():
        try:
            event = json.loads(line)
        except ValueError:
            return []  # Incomplete trace; use the shell status instead.
        match event:
            case {"event": "start", "sid": str(sid), "argv": [_, *args]} if "/" not in sid:
                pending[sid] = args
            case {"event": "exit", "sid": str(sid), "code": int(code)} if sid in pending:
                results.append((pending.pop(sid), code))
    return results


def bash(command):
    """Run Bash and capture stdout and stderr in stdout."""
    global shell_bytes
    try:
        cwd = os.getcwd()
    except FileNotFoundError:
        cwd = ""
    source = os.fsdecode(command) if cwd else ""
    trace_git = (
        "git" in source and ("commit" in source or "push" in source)
        and "GIT_TRACE2_EVENT" not in os.environ
    )
    log_file = tempfile.NamedTemporaryFile(dir=artifacts) if trace_git else nullcontext()
    with log_file as trace, subprocess.Popen(
        ["bash", "-c", command],
        env={**os.environ, "GIT_TRACE2_EVENT": trace.name} if trace else None,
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
        git = git_results(trace)
        shell_bytes += len(source) + len(cwd) + len(json.dumps(git)) + 16
        if shell_bytes <= 1024 * 1024:
            shell_ops.append((cwd, source, status, git))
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
monitor(script)
pending = eval(
    script,
    {
        "__name__": "__main__",
        "bash": bash,
        "print": show,
        "transcript": transcript,
        "image": image,
        "mcp": Mcp(),
        **({"classify": classify} if has_decisions else {}),
        "store": store,
        "load": load,
    },
)
if pending is not None:
    asyncio.run(pending)
