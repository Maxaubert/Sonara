"""Find, check and start the runtime (protocol v1, Discovery)."""
from __future__ import annotations

import json
import os
import subprocess
import sys
import time
from typing import Optional, Sequence

from .errors import E_NOT_RUNNING, E_START_FAILED, SonaraError

# Exit code of a second sonarad for the same user and home.
EXIT_ALREADY_RUNNING = 3
POLL = 0.05
# Whether ``port_holder`` can tell who holds a port on this platform.
OWNER_CHECK = os.name == "nt" or sys.platform == "darwin"
CREATE_NO_WINDOW = 0x08000000
CREATE_NEW_PROCESS_GROUP = 0x00000200

# Started runtimes outlive this process (they are shared and exit on their
# own when idle). Holding the Popen objects keeps Python from warning that a
# child is still running when they are garbage collected.
_started: list = []


def resolve_home(home: Optional[str] = None, env=None, platform: Optional[str] = None) -> str:
    """``home``, else ``SONARA_HOME``, else the platform default:
    ``%LOCALAPPDATA%\\Sonara`` on Windows, ``$HOME/Library/Application
    Support/Sonara`` on macOS (``platform`` is a ``sys.platform`` value; the
    runtime and the plugin's launchers use the same path)."""
    env = os.environ if env is None else env
    platform = sys.platform if platform is None else platform
    if home:
        return str(home)
    if env.get("SONARA_HOME"):
        return env["SONARA_HOME"]
    if platform == "darwin":
        if env.get("HOME"):
            # Joined with "/", as the runtime does: it is a POSIX path.
            return env["HOME"].rstrip("/") + "/Library/Application Support/Sonara"
        raise SonaraError(E_NOT_RUNNING, "no home folder: pass home, or set SONARA_HOME or HOME")
    if env.get("LOCALAPPDATA"):
        return os.path.join(env["LOCALAPPDATA"], "Sonara")
    raise SonaraError(E_NOT_RUNNING, "no home folder: pass home, or set SONARA_HOME or LOCALAPPDATA")


def read_runtime(home: str) -> Optional[dict]:
    """``runtime.json`` of ``home``, or None when missing or unreadable."""
    try:
        with open(os.path.join(home, "runtime.json"), encoding="utf-8") as f:
            info = json.load(f)
    except (OSError, ValueError):
        return None
    if not isinstance(info, dict):
        return None
    if not isinstance(info.get("pid"), int) or not isinstance(info.get("port"), int):
        return None
    if not isinstance(info.get("token"), str):
        return None
    return info


def pid_alive(pid: int) -> bool:
    """True while process ``pid`` exists."""
    if not isinstance(pid, int) or pid <= 0:
        return False
    if os.name == "nt":
        return _pid_alive_windows(pid)
    # A runtime this SDK started and that has ended (it was taken over)
    # stays a zombie until it is reaped, and signal 0 still finds a zombie:
    # reap it through its Popen, so it counts as ended. Other children of
    # the host are left alone: reaping them here would hide their exit code
    # from the host's own Popen.
    for proc in _started:
        if proc.pid == pid:
            if proc.poll() is not None:
                return False
            break
    try:
        os.kill(pid, 0)
    except ProcessLookupError:
        return False
    except PermissionError:
        return True
    return True


def _pid_alive_windows(pid: int) -> bool:
    # Not os.kill(pid, 0): on Windows that terminates the process.
    import ctypes
    from ctypes import wintypes

    k32 = ctypes.WinDLL("kernel32", use_last_error=True)
    k32.OpenProcess.restype = wintypes.HANDLE
    k32.OpenProcess.argtypes = [wintypes.DWORD, wintypes.BOOL, wintypes.DWORD]
    k32.GetExitCodeProcess.argtypes = [wintypes.HANDLE, ctypes.POINTER(wintypes.DWORD)]
    k32.CloseHandle.argtypes = [wintypes.HANDLE]
    process_query_limited_information = 0x1000
    still_active = 259
    handle = k32.OpenProcess(process_query_limited_information, False, pid)
    if not handle:
        # Access denied: it exists but belongs to someone else.
        return ctypes.get_last_error() == 5
    try:
        code = wintypes.DWORD()
        if not k32.GetExitCodeProcess(handle, ctypes.byref(code)):
            return True
        return code.value == still_active
    finally:
        k32.CloseHandle(handle)


def peer_pid(server_port: int, client_port: int) -> Optional[int]:
    """The pid that owns the server side of the loopback connection from
    ``client_port`` to ``server_port``, from Windows' TCP table; None when
    there is no such connection (the Rust client's check,
    ``crates/sonara-client/src/runtime.rs``)."""
    import ctypes
    import socket
    import struct
    from ctypes import wintypes

    af_inet = 2
    tcp_table_owner_pid_connections = 4
    error_insufficient_buffer = 122
    table = ctypes.WinDLL("iphlpapi").GetExtendedTcpTable
    table.restype = wintypes.DWORD
    table.argtypes = [ctypes.c_void_p, ctypes.POINTER(wintypes.DWORD), wintypes.BOOL, wintypes.ULONG,
                      ctypes.c_int, wintypes.ULONG]
    loopback = socket.inet_aton("127.0.0.1")
    size = wintypes.DWORD(0)
    buf = None
    # The table can grow between the size query and the read: retry.
    for _ in range(5):
        r = table(buf, ctypes.byref(size), False, af_inet, tcp_table_owner_pid_connections, 0)
        if r == 0 and buf is not None:
            # MIB_TCPTABLE_OWNER_PID: the row count, then rows of state,
            # local address and port, remote address and port (network byte
            # order, the port in the first two bytes), owning pid.
            raw = buf.raw
            count = struct.unpack_from("=I", raw)[0]
            for i in range(count):
                _, laddr, lport, raddr, rport, pid = struct.unpack_from("=I4s4s4s4sI", raw, 4 + i * 24)
                if (laddr == raddr == loopback and struct.unpack("!H", lport[:2])[0] == server_port
                        and struct.unpack("!H", rport[:2])[0] == client_port):
                    return pid
            return None
        if r not in (0, error_insufficient_buffer):
            return None
        # Room for rows added before the next call.
        size.value += 24 * 32
        buf = ctypes.create_string_buffer(size.value)
    return None


def listens_on(pid: int, server_port: int) -> Optional[bool]:
    """Whether process ``pid`` has a socket listening on 127.0.0.1 at
    ``server_port``, from its file table on macOS (libproc); None when the
    table cannot be read (the process ended, or is another user's). The
    offsets are those of ``struct socket_fdinfo`` in ``<sys/proc_info.h>``,
    as in the Rust client (``crates/sonara-client/src/runtime.rs``)."""
    import ctypes
    import struct

    proc_pidlistfds = 1
    proc_pidfdsocketinfo = 3
    prox_fdtype_socket = 2
    socket_fdinfo = 792
    af_inet = sockinfo_tcp = 2
    tsi_s_listen = 1
    lib = ctypes.CDLL("/usr/lib/libproc.dylib")
    lib.proc_pidinfo.restype = ctypes.c_int
    lib.proc_pidinfo.argtypes = [ctypes.c_int, ctypes.c_int, ctypes.c_uint64, ctypes.c_void_p, ctypes.c_int]
    lib.proc_pidfdinfo.restype = ctypes.c_int
    lib.proc_pidfdinfo.argtypes = [ctypes.c_int, ctypes.c_int, ctypes.c_int, ctypes.c_void_p, ctypes.c_int]
    fds = b""
    # Read again if the list filled the buffer (files opened meanwhile).
    for _ in range(4):
        need = lib.proc_pidinfo(pid, proc_pidlistfds, 0, None, 0)
        if need <= 0:
            return None
        buf = ctypes.create_string_buffer((need // 8 + 16) * 8)
        got = lib.proc_pidinfo(pid, proc_pidlistfds, 0, buf, len(buf))
        if got <= 0:
            return None
        fds = buf.raw[:got - got % 8]
        if got < len(buf):
            break
    info = ctypes.create_string_buffer(socket_fdinfo)
    for fd, kind in struct.iter_unpack("=iI", fds):
        if kind != prox_fdtype_socket:
            continue
        if lib.proc_pidfdinfo(pid, fd, proc_pidfdsocketinfo, info, socket_fdinfo) != socket_fdinfo:
            continue
        raw = info.raw
        family, = struct.unpack_from("=i", raw, 184)
        soi_kind, = struct.unpack_from("=i", raw, 256)
        state, = struct.unpack_from("=i", raw, 344)
        port, = struct.unpack_from("!H", raw, 268)
        if (family == af_inet and soi_kind == sockinfo_tcp and state == tsi_s_listen
                and port == server_port and raw[324:328] == b"\x7f\0\0\1"):
            return True
    return False


def port_holder(pid: int, server_port: int, client_port: int) -> Optional[int]:
    """The pid at the server side of the loopback connection from
    ``client_port`` to ``server_port``; None when it cannot be told. On
    macOS only ``pid`` itself is looked at: 0 stands for any other process."""
    if sys.platform == "darwin":
        listens = listens_on(pid, server_port)
        return None if listens is None else pid if listens else 0
    return peer_pid(server_port, client_port)


def live_runtime(home: str) -> Optional[dict]:
    """``runtime.json`` of ``home`` when its pid is alive."""
    info = read_runtime(home)
    return info if info and pid_alive(info["pid"]) else None


def start_runtime(runtime_path: str, home: str, args: Sequence[str], timeout: float) -> dict:
    """Start ``runtime_path --home <home> [args]`` without a console window
    and wait up to ``timeout`` seconds for its ``runtime.json``. When another
    client started one at the same moment (the new process exits with code
    3), the other's ``runtime.json`` is used."""
    kwargs: dict = {
        "stdin": subprocess.DEVNULL,
        "stdout": subprocess.DEVNULL,
        "stderr": subprocess.DEVNULL,
        "close_fds": True,
    }
    if os.name == "nt":
        # Its own process group, so a Ctrl+C in this console does not end
        # a runtime other apps share.
        kwargs["creationflags"] = CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP
    else:
        kwargs["start_new_session"] = True
    # An absolute path: Windows does not find a relative one written with
    # forward slashes ("sonara/sonarad.exe"), which Node's spawn accepts (#274).
    exe = os.path.abspath(str(runtime_path))
    try:
        proc = subprocess.Popen([exe, "--home", str(home), *args], **kwargs)
    except OSError as e:
        raise SonaraError(E_START_FAILED, f"cannot start {runtime_path}: {e}") from None
    _started.append(proc)

    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        info = read_runtime(home)
        if info and info["pid"] == proc.pid:
            return info
        code = proc.poll()
        if code is not None:
            if code != EXIT_ALREADY_RUNNING:
                raise SonaraError(E_START_FAILED, f"{runtime_path} exited with code {code}")
            other = live_runtime(home)
            if other:
                return other
        time.sleep(POLL)
    raise SonaraError(E_START_FAILED, f"{runtime_path} wrote no runtime.json within {timeout} s")


def wait_exit(pid: int, timeout: float) -> bool:
    """Wait until process ``pid`` has ended; False if it still runs."""
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if not pid_alive(pid):
            return True
        time.sleep(POLL)
    return not pid_alive(pid)
