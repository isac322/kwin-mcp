"""Run a program under ptrace and swap the helpers it starts from its own executable.

    python _exec_redirect.py STAND_IN PROGRAM [ARG...]

A child of PROGRAM that executes ``/proc/self/exe`` gets the file STAND_IN instead, once that
exists. No other file can take that place: the link leads to the running file whatever happens to
its path. STAND_IN overwrites the path in the child's memory, so it may not be longer.
"""

import ctypes
import os
import signal
import struct
import sys

from _syscall_trace import (
    _DETACH,
    _ENTRY,
    _EVENT_EXEC,
    _EXITKILL,
    _GET_SYSCALL_INFO,
    _SETOPTIONS,
    _SYSCALL,
    _TRACECLONE,
    _TRACEEXEC,
    _TRACEME,
    _TRACESYSGOOD,
    _WALL,
    _exit_code,
    _ptrace,
    _string,
)

OWN_PROGRAM = "/proc/self/exe"
_CONT = 7
_TRACEFORK, _TRACEVFORK = 0x2, 0x4


def _redirect(pid: int, stand_in: str) -> bool:
    """Whether the system call that starts here executes the own program; swaps it if so."""
    info = ctypes.create_string_buffer(88)
    _ptrace(_GET_SYSCALL_INFO, pid, len(info), ctypes.addressof(info))
    (address,) = struct.unpack_from("<Q", info.raw, 32)
    if info.raw[0] != _ENTRY or _string(pid, address) != OWN_PROGRAM:
        return False
    if os.path.exists(stand_in):
        with open(f"/proc/{pid}/mem", "r+b", buffering=0) as memory:
            memory.seek(address)
            memory.write(os.fsencode(stand_in) + b"\0")
    return True


def run(stand_in: str, argv: list[str]) -> int:
    program = os.fork()
    if program == 0:
        _ptrace(_TRACEME, 0)
        os.kill(os.getpid(), signal.SIGSTOP)
        os.execv(argv[0], argv)
    os.waitpid(program, 0)
    options = _TRACESYSGOOD | _TRACECLONE | _TRACEFORK | _TRACEVFORK | _TRACEEXEC | _EXITKILL
    _ptrace(_SETOPTIONS, program, 0, options)
    _ptrace(_CONT, program)
    threads, children = {program}, set()
    while True:
        pid, status = os.waitpid(-1, _WALL)
        if not os.WIFSTOPPED(status):
            if pid == program:
                return _exit_code(status)
            threads.discard(pid)
            children.discard(pid)
            continue
        stop, event = os.WSTOPSIG(status), status >> 16
        try:
            if pid not in threads | children:
                # The SIGSTOP every new task begins with.
                is_thread = os.path.exists(f"/proc/{program}/task/{pid}")
                (threads if is_thread else children).add(pid)
                stop = 0
            elif pid in children and (
                event == _EVENT_EXEC or (stop == signal.SIGTRAP | 0x80 and _redirect(pid, stand_in))
            ):
                children.discard(pid)
                _ptrace(_DETACH, pid)
                continue
            elif event or stop == signal.SIGTRAP | 0x80:
                stop = 0
            _ptrace(_CONT if pid in threads else _SYSCALL, pid, 0, stop)
        except ProcessLookupError:
            continue  # Killed by another thread's exit; its wait status follows.


if __name__ == "__main__":
    assert len(sys.argv[1]) <= len(OWN_PROGRAM), sys.argv[1]
    sys.exit(run(sys.argv[1], sys.argv[2:]))
