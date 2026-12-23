"""Run a program under ptrace and report how it touches the files below one directory.

    python _syscall_trace.py REPORT ROOT CANDIDATE ACTION PROGRAM [ARG...]

ACTION forces a race or an error at an exact system call on CANDIDATE that no file system state
can provoke:

- ``none``: only observe.
- ``grow``: extend the file to 32 MiB once its descriptor was opened and examined.
- ``fifo``: replace the file by ``CANDIDATE.fifo`` between the examination of the path and the open.
- ``ebadf``: fail the examination of the path with EBADF.

All threads of the program are traced, its child processes are not. Tracing ends when the program
executes another one. REPORT receives the JSON form of ``Report``; the exit code is the program's.
"""

import ctypes
import dataclasses
import errno
import json
import os
import platform
import signal
import struct
import sys
from pathlib import Path

GROWN_BYTES = 32 * 1024 * 1024

_TRACEME, _DETACH, _SYSCALL = 0, 17, 24
_SETOPTIONS, _GETREGSET, _SETREGSET, _GET_SYSCALL_INFO = 0x4200, 0x4204, 0x4205, 0x420E
_TRACESYSGOOD, _TRACECLONE, _TRACEEXEC, _EXITKILL = 0x1, 0x8, 0x10, 0x100000
_EVENT_EXEC = 4
_ENTRY, _EXIT = 1, 2
_NT_PRSTATUS = 1
_WALL = 0x40000000
# Where the general purpose registers hold the result of a system call.
_RESULT_OFFSET = {"x86_64": 10 * 8, "aarch64": 0}

_libc = ctypes.CDLL(None, use_errno=True)
_libc.ptrace.restype = ctypes.c_long
_libc.ptrace.argtypes = [ctypes.c_long, ctypes.c_long, ctypes.c_void_p, ctypes.c_void_p]


@dataclasses.dataclass
class Report:
    accesses: list[str] = dataclasses.field(default_factory=list)  # paths below ROOT, in order
    acted: bool = False
    opened: bool = False  # a file below ROOT had a descriptor at some point
    leaked: list[str] = dataclasses.field(default_factory=list)  # still open at exit or exec
    max_offset: int = 0  # how far any of these files was read
    memory_growth: int = 0  # private writable memory gained since the first access


class _Iovec(ctypes.Structure):
    _fields_ = (("base", ctypes.c_void_p), ("size", ctypes.c_size_t))


def _ptrace(request: int, pid: int, address: int = 0, data: int = 0) -> int:
    result = _libc.ptrace(request, pid, address, data)
    if result == -1:
        code = ctypes.get_errno()
        raise OSError(code, f"ptrace {request:#x}: {os.strerror(code)}")
    return result


def _set_result(pid: int, value: int) -> None:
    registers = ctypes.create_string_buffer(1024)
    vector = _Iovec(ctypes.addressof(registers), len(registers))
    _ptrace(_GETREGSET, pid, _NT_PRSTATUS, ctypes.addressof(vector))
    struct.pack_into("<q", registers, _RESULT_OFFSET[platform.machine()], value)
    _ptrace(_SETREGSET, pid, _NT_PRSTATUS, ctypes.addressof(vector))


def _string(pid: int, address: int) -> str:
    """The C string at an address, or "" when the argument is no pointer to one."""
    if not 4096 <= address < 1 << 56:
        return ""
    data = b""
    try:
        with open(f"/proc/{pid}/mem", "rb", buffering=0) as memory:
            while b"\0" not in data and len(data) < 4096:
                memory.seek(address + len(data))
                chunk = memory.read(4096 - (address + len(data)) % 4096)
                if not chunk:
                    return ""
                data += chunk
    except OSError:
        return ""
    return os.fsdecode(data.partition(b"\0")[0])


class _Tracer:
    def __init__(self, root: str, candidate: str, action: str) -> None:
        self.report = Report()
        self._root = root
        self._candidate = candidate
        self._action = action
        self._candidate_accesses = 0
        self._entered: str | None = None  # the path of the system call in progress
        self._stops_with_descriptor = 0
        self._base_memory = 0

    def _below_root(self, path: str) -> bool:
        return path == self._root or path.startswith(self._root + "/")

    def syscall_stop(self, pid: int) -> None:
        info = ctypes.create_string_buffer(88)
        _ptrace(_GET_SYSCALL_INFO, pid, len(info), ctypes.addressof(info))
        kind = info.raw[0]
        if kind == _ENTRY:
            arguments = struct.unpack_from("<2Q", info.raw, 32)
            paths = (_string(pid, argument) for argument in arguments)
            self._entered = next(filter(self._below_root, paths), None)
            if self._entered is not None:
                self._enter_access(pid, self._entered)
        elif (
            kind == _EXIT
            and self._action == "ebadf"
            and self._entered == self._candidate
            and self._candidate_accesses == 1
        ):
            _set_result(pid, -errno.EBADF)
            self.report.acted = True
        if self.report.accesses:
            self.observe(pid)

    def _enter_access(self, pid: int, path: str) -> None:
        if not self.report.accesses:
            self._base_memory = self._memory(pid)
        self.report.accesses.append(path)
        if path != self._candidate:
            return
        self._candidate_accesses += 1
        if self._action == "fifo" and self._candidate_accesses == 2:
            os.replace(f"{path}.fifo", path)
            self.report.acted = True

    @staticmethod
    def _memory(pid: int) -> int:
        for line in Path(f"/proc/{pid}/status").read_text().splitlines():
            if line.startswith("VmData:"):
                return int(line.split()[1]) * 1024
        return 0

    def observe(self, pid: int) -> None:
        report = self.report
        report.memory_growth = max(report.memory_growth, self._memory(pid) - self._base_memory)
        report.leaked = []
        for descriptor in os.listdir(f"/proc/{pid}/fd"):
            try:
                target = os.readlink(f"/proc/{pid}/fd/{descriptor}")
                if not self._below_root(target):
                    continue
                position = Path(f"/proc/{pid}/fdinfo/{descriptor}").read_text().split()[1]
            except FileNotFoundError:
                continue  # Closed by another thread.
            report.leaked.append(target)
            report.max_offset = max(report.max_offset, int(position))
        if report.leaked:
            report.opened = True
            # The open returns, the examination starts, the examination returns.
            self._stops_with_descriptor += 1
            if self._action == "grow" and self._stops_with_descriptor == 3:
                os.truncate(self._candidate, GROWN_BYTES)
                report.acted = True


def _exit_code(status: int) -> int:
    code = os.waitstatus_to_exitcode(status)
    return 128 - code if code < 0 else code


def run(tracer: _Tracer, argv: list[str]) -> int:
    child = os.fork()
    if child == 0:
        _ptrace(_TRACEME, 0)
        os.kill(os.getpid(), signal.SIGSTOP)
        os.execv(argv[0], argv)
    os.waitpid(child, 0)
    _ptrace(_SETOPTIONS, child, 0, _TRACESYSGOOD | _TRACECLONE | _TRACEEXEC | _EXITKILL)
    _ptrace(_SYSCALL, child)
    known = {child}
    started = False
    while True:
        pid, status = os.waitpid(-1, _WALL)
        if not os.WIFSTOPPED(status):
            if pid == child:
                return _exit_code(status)
            continue
        stop, event = os.WSTOPSIG(status), status >> 16
        deliver = 0
        try:
            if stop == signal.SIGTRAP | 0x80:
                if started:
                    tracer.syscall_stop(pid)
            elif event == _EVENT_EXEC and started:
                tracer.observe(pid)
                _ptrace(_DETACH, pid)
                return _exit_code(os.waitpid(pid, 0)[1])
            elif event:
                started = started or event == _EVENT_EXEC
            elif pid in known:
                deliver = stop
            # Otherwise the SIGSTOP every new thread begins with.
            known.add(pid)
            _ptrace(_SYSCALL, pid, 0, deliver)
        except (ProcessLookupError, FileNotFoundError):
            continue  # Killed by another thread's exit; its wait status follows.


def main() -> int:
    report, root, candidate, action, *argv = sys.argv[1:]
    tracer = _Tracer(root, candidate, action)
    try:
        return run(tracer, argv)
    finally:
        Path(report).write_text(json.dumps(dataclasses.asdict(tracer.report)))


if __name__ == "__main__":
    sys.exit(main())
