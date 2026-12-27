"""Process metrics for the staged probe. Missing counters are left absent."""

import ctypes
import json
from pathlib import Path
import subprocess
import sys

MEMORY_KEYS = ["Rss", "Pss", "Pss_Anon", "Pss_File", "Pss_Shmem", "Swap", "SwapPss"]


def linux_metrics(pid):
    proc = Path(f"/proc/{pid}")
    stat = (proc / "stat").read_text().rsplit(")", 1)[1].split()
    status = dict(line.split(":", 1) for line in (proc / "status").read_text().splitlines())
    rollup = dict(line.split(":", 1) for line in (proc / "smaps_rollup").read_text().splitlines()[1:])
    result = {f"{key}_kib": int(rollup[key].split()[0]) for key in MEMORY_KEYS if key in rollup}
    return result | {
        "vm_swap_kib": int(status["VmSwap"].split()[0]),
        "major_faults": int(stat[9]),
        "minor_faults": int(stat[7]),
        "fd": len(list((proc / "fd").iterdir())),
        "threads": int(status["Threads"]),
        "mappings": len((proc / "maps").read_text().splitlines()),
    }


def windows_metrics(pid):
    from ctypes import wintypes as win

    class Counters(ctypes.Structure):
        _fields_ = [("cb", win.DWORD), ("faults", win.DWORD)] + [
            (name, ctypes.c_size_t) for name in (
                "peak_working_set", "working_set", "peak_paged_pool", "paged_pool",
                "peak_nonpaged_pool", "nonpaged_pool", "pagefile", "peak_pagefile", "private",
            )
        ]

    kernel = ctypes.WinDLL("kernel32", use_last_error=True)
    psapi = ctypes.WinDLL("psapi", use_last_error=True)
    kernel.OpenProcess.argtypes = (win.DWORD, win.BOOL, win.DWORD)
    kernel.OpenProcess.restype = win.HANDLE
    kernel.GetProcessHandleCount.argtypes = (win.HANDLE, ctypes.POINTER(win.DWORD))
    kernel.CloseHandle.argtypes = (win.HANDLE,)
    psapi.GetProcessMemoryInfo.argtypes = (win.HANDLE, ctypes.POINTER(Counters), win.DWORD)
    handle = kernel.OpenProcess(0x1000, False, pid)
    if not handle:
        raise ctypes.WinError(ctypes.get_last_error())
    try:
        counters = Counters()
        counters.cb = ctypes.sizeof(counters)
        if not psapi.GetProcessMemoryInfo(handle, ctypes.byref(counters), counters.cb):
            raise ctypes.WinError(ctypes.get_last_error())
        handles = win.DWORD()
        if not kernel.GetProcessHandleCount(handle, ctypes.byref(handles)):
            raise ctypes.WinError(ctypes.get_last_error())
        return {
            "private_bytes": counters.private,
            "working_set_bytes": counters.working_set,
            "page_faults_total": counters.faults,
            "handles": handles.value,
        }
    finally:
        kernel.CloseHandle(handle)


def counters(pid, collector):
    result = {}
    if sys.platform.startswith("linux"):
        result = linux_metrics(pid)
    elif sys.platform == "win32":
        result = windows_metrics(pid)
    if collector:
        output = subprocess.run([*collector, str(pid)], check=True, capture_output=True,
                                text=True, timeout=2)
        extra = json.loads(output.stdout)
        if not isinstance(extra, dict) or any(type(value) is not int or value < 0
                                               for value in extra.values()):
            raise ValueError("collector must return a JSON object of nonnegative integer counters")
        if result.keys() & extra.keys():
            raise ValueError("collector must not replace built-in counters")
        result.update(extra)
    return result
