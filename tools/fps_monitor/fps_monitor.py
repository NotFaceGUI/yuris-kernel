#!/usr/bin/env python3
# -*- coding: utf-8 -*-
"""YU-RIS 内核 / 外部进程只读 FPS 监控与曲线报告工具（不影响性能）
=====================================================================
两种数据源：
1. `--source shm`（内核，默认）：
   内核桌面宿主开启 `--fps-monitor` 后创建命名共享内存，每帧只写一次
   64 位帧计数；本工具以只读方式映射并每 200ms 采样一次。不注入、不 hook。
2. `--source mem`（任意固定地址帧计数的外部进程）：
   用 `ReadProcessMemory` 每 200ms 读取 `--addr` 处的 64 位帧计数。
   需要显式给出 `--pid`（或 `--exe`）与 `--addr`，本工具不内置任何游戏常量。

浮窗显示实时 FPS（默认 1 秒滑动平均），同时写出与原工具一致的 CSV、SVG 曲线
与 Markdown 报告，默认输出到 `<repo>/target/tmp/fps-monitor/runs/<时间>/`。

热键（全局轮询，仅读键盘状态）：
  F8  : 在曲线上打一个标记（例如快进开始/结束）
  F9  : 显示/隐藏浮窗
  F10 : 结束并生成报告
也可以直接关闭被监控进程或 Ctrl+C 结束。
"""
from __future__ import annotations

import argparse
import ctypes
import ctypes.wintypes as wt
import datetime
import json
import math
import signal
import struct
import sys
import time
from pathlib import Path

try:
    import tkinter as tk
except Exception as exc:  # pragma: no cover
    print(f"[fatal] 无法导入 tkinter: {exc}")
    raise

# ---------------------------------------------------------------------------
# Win32 只读接口
# ---------------------------------------------------------------------------
k32 = ctypes.WinDLL("kernel32", use_last_error=True)
u32 = ctypes.WinDLL("user32", use_last_error=True)

PROCESS_VM_READ = 0x0010
PROCESS_QUERY_LIMITED_INFORMATION = 0x1000
TH32CS_SNAPPROCESS = 0x00000002
FILE_MAP_READ = 0x0004

k32.OpenProcess.argtypes = [wt.DWORD, wt.BOOL, wt.DWORD]
k32.OpenProcess.restype = wt.HANDLE
k32.CloseHandle.argtypes = [wt.HANDLE]
k32.CloseHandle.restype = wt.BOOL
k32.ReadProcessMemory.argtypes = [
    wt.HANDLE,
    ctypes.c_void_p,
    ctypes.c_void_p,
    ctypes.c_size_t,
    ctypes.POINTER(ctypes.c_size_t),
]
k32.ReadProcessMemory.restype = wt.BOOL
k32.CreateToolhelp32Snapshot.argtypes = [wt.DWORD, wt.DWORD]
k32.CreateToolhelp32Snapshot.restype = wt.HANDLE
k32.OpenFileMappingW.argtypes = [wt.DWORD, wt.BOOL, wt.LPCWSTR]
k32.OpenFileMappingW.restype = wt.HANDLE
k32.MapViewOfFile.argtypes = [wt.HANDLE, wt.DWORD, wt.DWORD, wt.DWORD, ctypes.c_size_t]
k32.MapViewOfFile.restype = ctypes.c_void_p
k32.UnmapViewOfFile.argtypes = [ctypes.c_void_p]
k32.UnmapViewOfFile.restype = wt.BOOL

u32.GetAsyncKeyState.argtypes = [ctypes.c_int]
u32.GetAsyncKeyState.restype = ctypes.c_short
u32.GetWindowLongW.argtypes = [wt.HWND, ctypes.c_int]
u32.GetWindowLongW.restype = ctypes.c_long
u32.SetWindowLongW.argtypes = [wt.HWND, ctypes.c_int, ctypes.c_long]
u32.SetWindowLongW.restype = ctypes.c_long
u32.GetParent.argtypes = [wt.HWND]
u32.GetParent.restype = wt.HWND


class PROCESSENTRY32W(ctypes.Structure):
    _fields_ = [
        ("dwSize", wt.DWORD),
        ("cntUsage", wt.DWORD),
        ("th32ProcessID", wt.DWORD),
        ("th32DefaultHeapID", ctypes.c_void_p),
        ("th32ModuleID", wt.DWORD),
        ("cntThreads", wt.DWORD),
        ("th32ParentProcessID", wt.DWORD),
        ("pcPriClassBase", ctypes.c_long),
        ("dwFlags", wt.DWORD),
        ("szExeFile", wt.WCHAR * 260),
    ]


# 内核 `--fps-monitor` 导出的共享内存布局（与 host-desktop/src/fps_monitor.rs 一致）
SHM_DEFAULT_NAME = r"Local\yuris_kernel_fps_v1"
SHM_MAGIC = 0x5046_5259  # "YRFP" 小端
SHM_VERSION = 1
SHM_FRAME_OFFSET = 16  # u64 帧计数

VK_F8 = 0x77
VK_F9 = 0x78
VK_F10 = 0x79


def list_processes() -> list[tuple[int, str]]:
    snap = k32.CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0)
    if snap in (None, 0, -1, ctypes.c_void_p(-1).value):
        return []
    out: list[tuple[int, str]] = []
    try:
        pe = PROCESSENTRY32W()
        pe.dwSize = ctypes.sizeof(PROCESSENTRY32W)
        ok = k32.Process32FirstW(snap, ctypes.byref(pe))
        while ok:
            out.append((int(pe.th32ProcessID), pe.szExeFile))
            ok = k32.Process32NextW(snap, ctypes.byref(pe))
    finally:
        k32.CloseHandle(snap)
    return out


def find_game_pid(wanted: list[str]) -> tuple[int, str] | None:
    wanted_l = {w.lower() for w in wanted}
    for pid, name in list_processes():
        if name.lower() in wanted_l:
            return pid, name
    return None


def process_name(pid: int) -> str | None:
    for p, name in list_processes():
        if p == pid:
            return name
    return None


def process_alive(pid: int) -> bool:
    return process_name(pid) is not None


def open_process(pid: int):
    h = k32.OpenProcess(PROCESS_VM_READ | PROCESS_QUERY_LIMITED_INFORMATION, False, pid)
    return h if h else None


def read_u64(handle, addr: int) -> int | None:
    buf = ctypes.create_string_buffer(8)
    n = ctypes.c_size_t(0)
    ok = k32.ReadProcessMemory(
        handle, ctypes.c_void_p(addr), buf, 8, ctypes.byref(n)
    )
    if not ok or n.value != 8:
        return None
    return struct.unpack("<Q", buf.raw)[0]


def read_u32(handle, addr: int) -> int | None:
    buf = ctypes.create_string_buffer(4)
    n = ctypes.c_size_t(0)
    ok = k32.ReadProcessMemory(
        handle, ctypes.c_void_p(addr), buf, 4, ctypes.byref(n)
    )
    if not ok or n.value != 4:
        return None
    return struct.unpack("<I", buf.raw)[0]


class MemSource:
    """外部进程固定地址 64 位帧计数（ReadProcessMemory 只读）。"""

    kind = "mem"

    def __init__(self, args):
        self.args = args
        self.handle = None
        self.addr = None
        self.pid = None
        self.exe = None
        self.desc = ""

    @property
    def attached(self) -> bool:
        return self.handle is not None

    def try_attach(self) -> bool:
        if self.handle is not None:
            return True
        if self.args.pid:
            pid = self.args.pid
            name = process_name(pid) or (self.args.exe[0] if self.args.exe else f"pid:{pid}")
        else:
            if not self.args.exe:
                return False
            found = find_game_pid(self.args.exe)
            if not found:
                return False
            pid, name = found
        h = open_process(pid)
        if not h:
            return False
        addr = int(self.args.addr, 0) if isinstance(self.args.addr, str) else int(self.args.addr)
        if read_u64(h, addr) is None:
            k32.CloseHandle(h)
            return False
        self.handle = h
        self.addr = addr
        self.pid = pid
        self.exe = name
        self.desc = f"process memory {hex(addr)} (+0 u64)"
        return True

    def read(self):
        if self.handle is None or self.addr is None:
            return None
        return read_u64(self.handle, self.addr)

    def alive(self) -> bool:
        return self.handle is not None

    def close(self):
        if self.handle is not None:
            try:
                k32.CloseHandle(self.handle)
            except Exception:
                pass
        self.handle = None


class ShmSource:
    """内核 `--fps-monitor` 导出的命名共享内存（只读映射）。"""

    kind = "shm"

    def __init__(self, args):
        self.args = args
        self.name = args.mapping_name
        self.handle = None
        self.view = None
        self.pid = None
        self.exe = None
        self.desc = f"shared memory {self.name} (+{SHM_FRAME_OFFSET} u64)"
        self.last_alive_check = 0.0

    @property
    def attached(self) -> bool:
        return self.view is not None

    def try_attach(self) -> bool:
        if self.view is not None:
            return True
        h = k32.OpenFileMappingW(FILE_MAP_READ, False, self.name)
        if not h:
            return False
        view = k32.MapViewOfFile(h, FILE_MAP_READ, 0, 0, 64)
        if not view:
            k32.CloseHandle(h)
            return False
        try:
            raw = ctypes.string_at(view, 64)
            magic, version, pid, _res = struct.unpack_from("<IIII", raw, 0)
        except Exception:
            k32.UnmapViewOfFile(view)
            k32.CloseHandle(h)
            return False
        if magic != SHM_MAGIC or version != SHM_VERSION:
            k32.UnmapViewOfFile(view)
            k32.CloseHandle(h)
            return False
        if self.args.pid and pid != self.args.pid:
            k32.UnmapViewOfFile(view)
            k32.CloseHandle(h)
            return False
        self.handle = h
        self.view = view
        self.pid = pid
        self.exe = process_name(pid) or f"pid:{pid}"
        return True

    def read(self):
        if self.view is None:
            return None
        try:
            return ctypes.c_uint64.from_address(self.view + SHM_FRAME_OFFSET).value
        except Exception:
            return None

    def alive(self) -> bool:
        if self.pid is None:
            return False
        now = time.perf_counter()
        if now - self.last_alive_check < 1.0:
            return True
        self.last_alive_check = now
        return process_alive(self.pid)

    def close(self):
        if self.view is not None:
            try:
                k32.UnmapViewOfFile(self.view)
            except Exception:
                pass
        if self.handle is not None:
            try:
                k32.CloseHandle(self.handle)
            except Exception:
                pass
        self.view = None
        self.handle = None


def is_down(vk: int) -> bool:
    return bool(u32.GetAsyncKeyState(vk) & 0x8000)


def iso_now() -> str:
    return datetime.datetime.now().astimezone().isoformat(timespec="milliseconds")


def percentile(sorted_vals: list[float], p: float) -> float:
    if not sorted_vals:
        return 0.0
    if len(sorted_vals) == 1:
        return sorted_vals[0]
    idx = (len(sorted_vals) - 1) * p / 100.0
    lo = int(math.floor(idx))
    hi = min(lo + 1, len(sorted_vals) - 1)
    frac = idx - lo
    return sorted_vals[lo] * (1.0 - frac) + sorted_vals[hi] * frac


# ---------------------------------------------------------------------------
# 报告与曲线
# ---------------------------------------------------------------------------
def build_summary(
    samples: list[dict],
    markers: list[dict],
    meta: dict,
) -> dict:
    """samples: [{t, wall, tick, fps_inst, fps_1s}, ...]"""
    valid = [s for s in samples if s.get("fps_inst") is not None and s["fps_inst"] >= 0]
    fps_vals = sorted(float(s["fps_inst"]) for s in valid)
    fps_1s_vals = sorted(float(s["fps_1s"]) for s in valid if s.get("fps_1s") is not None)
    duration = 0.0
    total_ticks = 0
    if len(valid) >= 2:
        duration = max(0.0, valid[-1]["t"] - valid[0]["t"])
        total_ticks = int(valid[-1]["tick"] - valid[0]["tick"])
    overall = (total_ticks / duration) if duration > 0 else 0.0

    bins_def = [
        ("≥59.5", 59.5, float("inf")),
        ("50–59.5", 50.0, 59.5),
        ("40–50", 40.0, 50.0),
        ("30–40", 30.0, 40.0),
        ("20–30", 20.0, 30.0),
        ("10–20", 10.0, 20.0),
        ("1–10", 1.0, 10.0),
        ("<1 (卡死/暂停)", 0.0, 1.0),
    ]
    bins = []
    n = len(valid)
    for label, lo, hi in bins_def:
        cnt = sum(1 for v in fps_vals if lo <= v < hi)
        bins.append(
            {
                "label": label,
                "count": cnt,
                "pct": (100.0 * cnt / n) if n else 0.0,
            }
        )

    def low_periods(thresh: float, min_dur: float = 0.4, limit: int = 12) -> list[dict]:
        periods = []
        cur_start = None
        cur_vals: list[float] = []
        cur_t0 = 0.0
        for s in valid:
            v = float(s["fps_inst"])
            if v < thresh:
                if cur_start is None:
                    cur_start = s["t"]
                    cur_vals = [v]
                else:
                    cur_vals.append(v)
                cur_t0 = s["t"]
            else:
                if cur_start is not None:
                    dur = cur_t0 - cur_start
                    if dur >= min_dur:
                        periods.append(
                            {
                                "start": cur_start - valid[0]["t"],
                                "end": cur_t0 - valid[0]["t"],
                                "dur": dur,
                                "avg": sum(cur_vals) / len(cur_vals),
                                "min": min(cur_vals),
                            }
                        )
                    cur_start = None
        if cur_start is not None:
            dur = cur_t0 - cur_start
            if dur >= min_dur:
                periods.append(
                    {
                        "start": cur_start - valid[0]["t"],
                        "end": cur_t0 - valid[0]["t"],
                        "dur": dur,
                        "avg": sum(cur_vals) / len(cur_vals),
                        "min": min(cur_vals),
                    }
                )
        periods.sort(key=lambda x: x["dur"], reverse=True)
        return periods[:limit]

    # 每 5 秒分桶
    buckets = []
    if valid:
        t0 = valid[0]["t"]
        bucket_len = 5.0
        max_t = valid[-1]["t"] - t0
        b = 0
        while b * bucket_len <= max_t + 1e-9:
            lo = b * bucket_len
            hi = lo + bucket_len
            vals = [
                float(s["fps_inst"])
                for s in valid
                if lo <= (s["t"] - t0) < hi
            ]
            if vals:
                buckets.append(
                    {
                        "start": lo,
                        "avg": sum(vals) / len(vals),
                        "min": min(vals),
                        "max": max(vals),
                    }
                )
            b += 1

    return {
        "meta": meta,
        "duration_s": duration,
        "total_ticks": total_ticks,
        "overall_fps": overall,
        "sample_count": n,
        "fps": {
            "mean": (sum(fps_vals) / n) if n else 0.0,
            "min": fps_vals[0] if fps_vals else 0.0,
            "max": fps_vals[-1] if fps_vals else 0.0,
            "p1": percentile(fps_vals, 1),
            "p5": percentile(fps_vals, 5),
            "p25": percentile(fps_vals, 25),
            "p50": percentile(fps_vals, 50),
            "p75": percentile(fps_vals, 75),
            "p95": percentile(fps_vals, 95),
            "p99": percentile(fps_vals, 99),
        },
        "fps_1s": {
            "min": fps_1s_vals[0] if fps_1s_vals else 0.0,
            "p50": percentile(fps_1s_vals, 50),
            "mean": (sum(fps_1s_vals) / len(fps_1s_vals)) if fps_1s_vals else 0.0,
            "max": fps_1s_vals[-1] if fps_1s_vals else 0.0,
        },
        "bins": bins,
        "low_below_50": low_periods(50.0),
        "low_below_30": low_periods(30.0),
        "low_below_10": low_periods(10.0),
        "buckets_5s": buckets,
        "markers": markers,
    }


def make_svg(samples: list[dict], summary: dict, out_path: Path) -> None:
    valid = [s for s in samples if s.get("fps_inst") is not None]
    if not valid:
        out_path.write_text("<svg xmlns='http://www.w3.org/2000/svg' width='800' height='200'><text x='20' y='100'>没有样本</text></svg>", encoding="utf-8")
        return
    t0 = valid[0]["t"]
    tmax = max(1.0, valid[-1]["t"] - t0)
    max_fps = max([float(s["fps_inst"]) for s in valid] + [float(s.get("fps_1s") or 0) for s in valid] + [65.0])
    ymax = max(70.0, math.ceil(max_fps * 1.1 / 10.0) * 10.0)
    W, H = 1280, 460
    left, right, top, bottom = 64, 24, 36, 44
    pw, ph = W - left - right, H - top - bottom

    def x_of(t: float) -> float:
        return left + (t / tmax) * pw

    def y_of(v: float) -> float:
        return top + (1.0 - min(max(v, 0.0), ymax) / ymax) * ph

    parts = [
        f'<svg xmlns="http://www.w3.org/2000/svg" width="{W}" height="{H}" viewBox="0 0 {W} {H}" font-family="Segoe UI, Microsoft YaHei, sans-serif">',
        f'<rect x="0" y="0" width="{W}" height="{H}" fill="#ffffff"/>',
        f'<text x="{left}" y="24" font-size="16" font-weight="bold" fill="#111">FPS 曲线（总时长 {summary["duration_s"]:.1f}s，平均 {summary["overall_fps"]:.2f} FPS）</text>',
    ]
    # y grid
    step = 10 if ymax <= 120 else 20
    v = 0.0
    while v <= ymax + 1e-6:
        y = y_of(v)
        color = "#d62728" if abs(v - 60) < 1e-6 else ("#ff7f0e" if abs(v - 30) < 1e-6 else "#e8e8e8")
        dash = ' stroke-dasharray="6,4"' if color != "#e8e8e8" else ""
        parts.append(f'<line x1="{left}" y1="{y:.1f}" x2="{W-right}" y2="{y:.1f}" stroke="{color}" stroke-width="1"{dash}/>')
        parts.append(f'<text x="{left-8}" y="{y+4:.1f}" font-size="11" text-anchor="end" fill="#444">{v:.0f}</text>')
        v += step
    # x ticks
    tick_step = 10.0 if tmax > 60 else (5.0 if tmax > 20 else 2.0)
    k = 0.0
    while k <= tmax + 1e-6:
        x = x_of(k)
        parts.append(f'<line x1="{x:.1f}" y1="{top}" x2="{x:.1f}" y2="{H-bottom}" stroke="#f0f0f0" stroke-width="1"/>')
        parts.append(f'<text x="{x:.1f}" y="{H-bottom+18}" font-size="11" text-anchor="middle" fill="#444">{k:.0f}s</text>')
        k += tick_step
    # axes labels
    parts.append(f'<text x="{left}" y="{H-10}" font-size="11" fill="#666">时间</text>')
    parts.append(f'<text x="12" y="{top-10}" font-size="11" fill="#666">FPS</text>')
    # markers
    for i, m in enumerate(summary.get("markers", []), 1):
        tm = max(0.0, float(m["t"]) - valid[0]["t"])
        x = x_of(tm)
        parts.append(f'<line x1="{x:.1f}" y1="{top}" x2="{x:.1f}" y2="{H-bottom}" stroke="#9467bd" stroke-width="1.5" stroke-dasharray="3,3"/>')
        parts.append(f'<text x="{x+3:.1f}" y="{top+12}" font-size="10" fill="#9467bd">M{i}</text>')
    # inst polyline (light)
    pts_inst = " ".join(f'{x_of(s["t"]-t0):.1f},{y_of(float(s["fps_inst"])):.1f}' for s in valid)
    parts.append(f'<polyline points="{pts_inst}" fill="none" stroke="#1f77b4" stroke-width="1" opacity="0.35"/>')
    # 1s avg line
    pts_1s = " ".join(
        f'{x_of(s["t"]-t0):.1f},{y_of(float(s["fps_1s"])):.1f}'
        for s in valid
        if s.get("fps_1s") is not None
    )
    if pts_1s:
        parts.append(f'<polyline points="{pts_1s}" fill="none" stroke="#1f77b4" stroke-width="2"/>')
    parts.append(f'<text x="{W-right-250}" y="{top+12}" font-size="11" fill="#1f77b4">粗线=1秒平均 细线=200ms 瞬时；红虚线=60 橙虚线=30</text>')
    parts.append("</svg>")
    out_path.write_text("\n".join(parts), encoding="utf-8")


def write_report(
    out_dir: Path,
    summary: dict,
    samples: list[dict],
    markers: list[dict],
) -> tuple[Path, Path]:
    meta = summary["meta"]
    lines: list[str] = []
    lines.append("# FPS 监控报告\n")
    lines.append(f"- 生成时间：{datetime.datetime.now().astimezone().isoformat(timespec='seconds')}")
    lines.append(f"- 进程：`{meta.get('exe', '?')}` (pid {meta.get('pid', '?')})")
    lines.append(
        f"- 数据源：`{meta.get('source', '?')}` — `{meta.get('source_desc', hex(meta.get('addr') or 0))}`"
        "（只读采样，每 200ms 一次）"
    )
    lines.append(f"- 采样时长：{summary['duration_s']:.2f} 秒")
    lines.append(f"- 有效样本：{summary['sample_count']}")
    lines.append(f"- 期间引擎推进总帧数：{summary['total_ticks']}")
    lines.append(f"- **全段平均 FPS：{summary['overall_fps']:.2f}**\n")
    f = summary["fps"]
    lines.append("## 汇总统计（200ms 瞬时 FPS）\n")
    lines.append("| 指标 | FPS |")
    lines.append("|---|---:|")
    for key, label in [
        ("mean", "平均"),
        ("min", "最小"),
        ("p1", "p1"),
        ("p5", "p5"),
        ("p25", "p25"),
        ("p50", "中位"),
        ("p75", "p75"),
        ("p95", "p95"),
        ("p99", "p99"),
        ("max", "最大"),
    ]:
        lines.append(f"| {label} | {f[key]:.2f} |")
    f1 = summary["fps_1s"]
    lines.append(
        f"\n1 秒滑动平均：min {f1['min']:.2f} / p50 {f1['p50']:.2f} / mean {f1['mean']:.2f} / max {f1['max']:.2f}\n"
    )
    lines.append("## 分布区间\n")
    lines.append("| FPS 区间 | 样本数 | 占比 |")
    lines.append("|---|---:|---:|")
    for b in summary["bins"]:
        lines.append(f"| {b['label']} | {b['count']} | {b['pct']:.1f}% |")
    lines.append("")
    if summary["markers"]:
        lines.append("## 事件标记（F8）\n")
        t0 = next((s["t"] for s in samples if s.get("fps_inst") is not None), 0.0)
        for i, m in enumerate(summary["markers"], 1):
            lines.append(f"- M{i}: {m['t'] - t0:.2f}s（tick={m.get('tick')}），标签：{m.get('label', 'marker')}")
        lines.append("")
    for key, title in [
        ("low_below_50", "低于 50 FPS 的持续段（≥0.4s，按时长排序）"),
        ("low_below_30", "低于 30 FPS 的持续段（≥0.4s）"),
        ("low_below_10", "低于 10 FPS 的卡顿/停顿段（≥0.4s）"),
    ]:
        arr = summary[key]
        lines.append(f"## {title}\n")
        if not arr:
            lines.append("无。\n")
            continue
        lines.append("| 开始(s) | 结束(s) | 时长(s) | 平均FPS | 最低FPS |")
        lines.append("|---:|---:|---:|---:|---:|")
        for p in arr:
            lines.append(
                f"| {p['start']:.2f} | {p['end']:.2f} | {p['dur']:.2f} | {p['avg']:.2f} | {p['min']:.2f} |"
            )
        lines.append("")
    lines.append("## 每 5 秒分段\n")
    lines.append("| 时间窗(s) | 平均FPS | 最低FPS | 最高FPS |")
    lines.append("|---|---:|---:|---:|")
    for b in summary["buckets_5s"]:
        lines.append(
            f"| {b['start']:.0f}–{b['start']+5:.0f} | {b['avg']:.2f} | {b['min']:.2f} | {b['max']:.2f} |"
        )
    lines.append("")
    lines.append("## 文件\n")
    lines.append("- `curve.csv`：逐样本曲线（elapsed_s, wall_time, tick, fps_inst, fps_1s）")
    lines.append("- `curve.svg`：FPS 曲线图（浏览器打开）")
    lines.append("- `summary.json`：本报告的机器可读版本")
    lines.append("- `markers.jsonl`：F8 标记（如有）")
    lines.append("")
    lines.append(
        "说明：本工具不注入、不 hook、不修改目标进程；内核模式下每帧仅由宿主写一次"
        "共享内存 u64，工具每 200ms 只读采样一次；外部进程模式下每 200ms 只读 8 字节。"
        "浮窗刷新约 5Hz；FPS 由 Δ帧计数 / Δt 计算，反映目标引擎实际推进帧率。\n"
    )
    report_path = out_dir / "report.md"
    report_path.write_text("\n".join(lines), encoding="utf-8")
    svg_path = out_dir / "curve.svg"
    make_svg(samples, summary, svg_path)
    (out_dir / "summary.json").write_text(
        json.dumps(summary, ensure_ascii=False, indent=2), encoding="utf-8"
    )
    return report_path, svg_path


# ---------------------------------------------------------------------------
# 主程序
# ---------------------------------------------------------------------------
class FpsApp:
    def __init__(self, args):
        self.args = args
        self.script_dir = Path(__file__).resolve().parent
        repo_root = self.script_dir.parent.parent
        if not (repo_root / "Cargo.toml").exists():
            repo_root = Path.cwd()
        ts = datetime.datetime.now().strftime("%Y%m%d-%H%M%S")
        self.out_dir = (
            Path(args.out_dir)
            if args.out_dir
            else repo_root / "target" / "tmp" / "fps-monitor" / "runs" / ts
        )
        self.out_dir.mkdir(parents=True, exist_ok=True)
        self.csv_path = self.out_dir / "curve.csv"
        self.markers_path = self.out_dir / "markers.jsonl"
        self.samples: list[dict] = []
        self.markers: list[dict] = []
        self.csv_file = self.csv_path.open("w", encoding="utf-8", newline="")
        self.csv_file.write("elapsed_s,wall_time,tick,fps_inst,fps_1s\n")
        self.csv_file.flush()
        self.markers_file = self.markers_path.open("w", encoding="utf-8")

        self.source = ShmSource(args) if args.source == "shm" else MemSource(args)
        self.pid: int | None = None
        self.exe: str | None = None

        self.start_t: float | None = None
        self.first_tick: int | None = None
        self.last_tick: int | None = None
        self.last_s: float | None = None
        self.last_wall: str | None = None
        self.window_ticks: list[tuple[float, int]] = []  # (t, tick) 最近 ~1.2s

        self.done = False
        self.overlay_visible = True
        self.last_keys = {VK_F8: False, VK_F9: False, VK_F10: False}
        self.key_flash_until = 0.0
        self.key_flash_text = ""
        self.last_console_print = 0.0
        self.last_status = ""
        self.last_fps_text = "--"

        self.root = tk.Tk()
        self.root.title("YU-RIS FPS Monitor")
        self.root.overrideredirect(True)
        self.root.attributes("-topmost", True)
        try:
            self.root.attributes("-alpha", 0.86)
        except Exception:
            pass
        self.root.configure(bg="#101010")
        self.w, self.h = 186, 62
        self.x = args.x
        self.y = args.y
        self.root.geometry(f"{self.w}x{self.h}+{self.x}+{self.y}")
        self.lbl_fps = tk.Label(
            self.root,
            text="FPS --",
            font=("Consolas", 20, "bold"),
            fg="#7CFC00",
            bg="#101010",
        )
        self.lbl_fps.pack(fill="x", padx=6, pady=(2, 0))
        self.lbl_sub = tk.Label(
            self.root,
            text="等待目标启动…",
            font=("Microsoft YaHei UI", 8),
            fg="#DDDDDD",
            bg="#101010",
        )
        self.lbl_sub.pack(fill="x", padx=6, pady=(0, 2))
        self.root.update_idletasks()
        self._make_click_through()
        self.root.protocol("WM_DELETE_WINDOW", self.stop)
        self.root.after(args.interval_ms, self.tick)
        signal.signal(signal.SIGINT, lambda *_: self.root.after(0, self.stop))

    def _make_click_through(self):
        try:
            hwnd = u32.GetParent(self.root.winfo_id())
            if not hwnd:
                hwnd = self.root.winfo_id()
            ex = u32.GetWindowLongW(hwnd, -20)
            # WS_EX_TRANSPARENT | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE
            u32.SetWindowLongW(hwnd, -20, ex | 0x20 | 0x80 | 0x08000000)
        except Exception as exc:
            print(f"[warn] 设置点击穿透失败（不影响采样）: {exc}")

    def _detach(self, reason: str = ""):
        self.source.close()
        self.pid = None
        self.exe = None
        if reason:
            print(reason)

    def _attach_if_needed(self, now: float):
        if self.source.attached:
            return
        if self.source.try_attach():
            self.pid = self.source.pid
            self.exe = self.source.exe
            print(f"[attach] pid={self.pid} exe={self.exe} source={self.source.desc} out={self.out_dir}")
            self._set_sub(f"{self.exe}  pid={self.pid}")
        else:
            if self.args.source == "shm":
                self._set_sub("等待内核 --fps-monitor…")
            else:
                self._set_sub("等待目标进程…")

    def _set_sub(self, text: str):
        if text != self.last_status:
            self.last_status = text
            try:
                self.lbl_sub.configure(text=text)
            except Exception:
                pass

    def _handle_keys(self, now: float):
        edges = {}
        for vk in (VK_F8, VK_F9, VK_F10):
            down = is_down(vk)
            edges[vk] = down and not self.last_keys[vk]
            self.last_keys[vk] = down
        if edges[VK_F8]:
            t_rel = (now - self.start_t) if self.start_t is not None else 0.0
            m = {
                "t": now,
                "elapsed_s": round(t_rel, 3),
                "tick": self.last_tick,
                "label": "marker",
            }
            self.markers.append(m)
            self.markers_file.write(json.dumps(m, ensure_ascii=False) + "\n")
            self.markers_file.flush()
            self.key_flash_text = "标记 M%d" % len(self.markers)
            self.key_flash_until = now + 1.2
            print(f"[mark] #{len(self.markers)} at {t_rel:.2f}s tick={self.last_tick}")
        if edges[VK_F9]:
            self.overlay_visible = not self.overlay_visible
            try:
                if self.overlay_visible:
                    self.root.deiconify()
                    self.root.attributes("-topmost", True)
                else:
                    self.root.withdraw()
            except Exception:
                pass
        if edges[VK_F10]:
            self.stop()

    def tick(self):
        if self.done:
            return
        now = time.perf_counter()
        self._handle_keys(now)
        if self.done:
            return
        self._attach_if_needed(now)
        if not self.source.attached:
            self._update_overlay(None, None)
            self.root.after(self.args.interval_ms, self.tick)
            return

        tick = self.source.read()
        if tick is None or not self.source.alive():
            # 目标退出或句柄/映射失效
            print("[detach] 目标进程已退出或无法读取帧计数")
            self._detach()
            self.finish_and_stop("目标进程已退出")
            return

        if self.last_s is None:
            self.start_t = now
            self.first_tick = tick
            self.last_tick = tick
            self.last_s = now
            self.last_wall = iso_now()
            self.window_ticks = [(now, tick)]
            self._set_sub(f"{self.exe}  pid={self.pid}")
            self._update_overlay(None, None)
            self.root.after(self.args.interval_ms, self.tick)
            return

        dt = now - self.last_s
        dtick = (tick - self.last_tick) & ((1 << 64) - 1)
        if dt <= 0:
            self.root.after(self.args.interval_ms, self.tick)
            return
        fps_inst = dtick / dt
        self.window_ticks.append((now, tick))
        while len(self.window_ticks) > 2 and now - self.window_ticks[0][0] > 1.25:
            self.window_ticks.pop(0)
        # 1s 平均：用窗口内最早样本（若存在 ≥0.8s 前的样本最佳）
        ref = self.window_ticks[0]
        for (tw, tk) in self.window_ticks:
            if now - tw <= 1.05:
                ref = (tw, tk)
            else:
                break
        span = now - ref[0]
        fps_1s = ((tick - ref[1]) & ((1 << 64) - 1)) / span if span > 0.05 else fps_inst

        wall = iso_now()
        elapsed = now - self.start_t
        row = {
            "t": now,
            "elapsed": elapsed,
            "wall": wall,
            "tick": tick,
            "fps_inst": fps_inst,
            "fps_1s": fps_1s,
        }
        self.samples.append(row)
        self.csv_file.write(
            f"{elapsed:.3f},{wall},{tick},{fps_inst:.3f},{fps_1s:.3f}\n"
        )
        self.csv_file.flush()

        self.last_s = now
        self.last_tick = tick
        self.last_wall = wall
        self._update_overlay(fps_1s, fps_inst)
        if now - self.last_console_print >= 1.5:
            self.last_console_print = now
            print(
                f"[{elapsed:6.1f}s] FPS 1s={fps_1s:5.1f}  inst={fps_inst:5.1f}  tick={tick}"
            )
        self.root.after(self.args.interval_ms, self.tick)

    def _update_overlay(self, fps_1s: float | None, fps_inst: float | None):
        if not self.overlay_visible:
            return
        now = time.perf_counter()
        if fps_1s is None:
            fps_text = "FPS --"
            sub = self.last_status or "等待目标启动…"
        elif now < self.key_flash_until:
            fps_text = f"FPS {fps_1s:.1f}"
            sub = self.key_flash_text
        else:
            fps_text = f"FPS {fps_1s:.1f}"
            sub = f"inst {fps_inst:.0f}  |  F8标记 F9隐藏 F10结束"
        if fps_text != self.last_fps_text:
            self.last_fps_text = fps_text
            self.lbl_fps.configure(text=fps_text)
        self.lbl_sub.configure(text=sub)

    def finish_and_stop(self, reason: str):
        if self.done:
            return
        self.done = True
        try:
            self.csv_file.close()
        except Exception:
            pass
        try:
            self.markers_file.close()
        except Exception:
            pass
        meta = {
            "pid": self.pid,
            "exe": self.exe,
            "addr": getattr(self.source, "addr", None),
            "source": self.source.kind,
            "source_desc": self.source.desc,
            "reason": reason,
            "interval_ms": self.args.interval_ms,
        }
        summary = build_summary(self.samples, self.markers, meta)
        report_path, svg_path = write_report(self.out_dir, summary, self.samples, self.markers)
        print("")
        print("=" * 60)
        print(f"完成：{reason}")
        print(f"时长 {summary['duration_s']:.2f}s，平均 {summary['overall_fps']:.2f} FPS，"
              f"min {summary['fps']['min']:.1f} / p50 {summary['fps']['p50']:.1f} / p95 {summary['fps']['p95']:.1f}")
        print(f"CSV   : {self.csv_path}")
        print(f"曲线  : {svg_path}")
        print(f"报告  : {report_path}")
        print(f"JSON  : {self.out_dir / 'summary.json'}")
        print("=" * 60)
        try:
            self.root.destroy()
        except Exception:
            pass

    def stop(self):
        if self.done:
            return
        self.finish_and_stop("用户结束")


# ---------------------------------------------------------------------------
# 自检：无游戏时生成一份假数据报告，确认曲线/报告代码可用
# ---------------------------------------------------------------------------
def selftest(out_dir: Path) -> int:
    out_dir.mkdir(parents=True, exist_ok=True)
    samples = []
    t = 0.0
    tick = 1000
    for i in range(100):
        v = 60.0 + (math.sin(i / 7.0) * 3.0)
        if i in (55, 56, 57):
            v = 15.0
        dt = 0.2
        tick += int(round(v * dt))
        t += dt
        samples.append(
            {
                "t": t,
                "elapsed": t,
                "wall": iso_now(),
                "tick": tick,
                "fps_inst": v,
                "fps_1s": v + 0.5,
            }
        )
    summary = build_summary(
        samples,
        [{"t": samples[50]["t"], "elapsed_s": samples[50]["t"], "tick": samples[50]["tick"], "label": "marker"}],
        {
            "pid": 0,
            "exe": "selftest",
            "addr": None,
            "source": "selftest",
            "source_desc": "synthetic samples",
            "reason": "selftest",
            "interval_ms": 200,
        },
    )
    report, svg = write_report(out_dir, summary, samples, [])
    print(f"[selftest] ok: {report}  {svg}")
    return 0


def main() -> int:
    ap = argparse.ArgumentParser(description="YU-RIS 内核 / 外部进程只读 FPS 监控与曲线报告")
    ap.add_argument("--source", choices=["shm", "mem"], default="shm",
                    help="数据源：shm=内核 --fps-monitor 共享内存（默认）；mem=外部进程固定地址")
    ap.add_argument("--mapping-name", default=SHM_DEFAULT_NAME,
                    help=f"shm 模式共享内存名（默认 {SHM_DEFAULT_NAME}）")
    ap.add_argument("--pid", type=int, default=0, help="目标进程 PID（可选；shm 模式用于匹配/过滤）")
    ap.add_argument("--exe", action="append", default=None,
                    help="mem 模式目标 exe 名（可重复；不传且无 --pid 时无法自动匹配）")
    ap.add_argument("--addr", default=None,
                    help="mem 模式帧计数地址（必填，如 0x1234）")
    ap.add_argument("--interval-ms", type=int, default=200, help="采样间隔毫秒（默认 200）")
    ap.add_argument("--x", type=int, default=18, help="浮窗左上角 X 坐标")
    ap.add_argument("--y", type=int, default=18, help="浮窗左上角 Y 坐标")
    ap.add_argument("--out-dir", default=None,
                    help="输出目录（默认 <repo>/target/tmp/fps-monitor/runs/<时间>）")
    ap.add_argument("--selftest", action="store_true", help="用假数据生成报告自检")
    args = ap.parse_args()
    if args.selftest:
        root = Path(__file__).resolve().parent.parent.parent
        default_out = root / "target" / "tmp" / "fps-monitor" / "selftest-out"
        return selftest(Path(args.out_dir) if args.out_dir else default_out)
    if args.source == "mem":
        if not args.addr:
            ap.error("--source mem 必须提供 --addr <帧计数地址>")
        if not args.pid and not args.exe:
            ap.error("--source mem 必须提供 --pid 或 --exe")
        if args.addr:
            try:
                int(args.addr, 0)
            except ValueError:
                ap.error(f"--addr 不是合法整数: {args.addr}")
    app = FpsApp(args)
    print("FPS 监控已启动（只读采样，不注入、不 hook、不修改目标进程）")
    print(f"  数据源：{args.source}  输出目录：{app.out_dir}")
    print("  热键：F8 打标记   F9 显示/隐藏浮窗   F10 结束并生成报告")
    print("  也可以关闭目标进程或 Ctrl+C 结束")
    try:
        app.root.mainloop()
    except KeyboardInterrupt:
        if not app.done:
            app.finish_and_stop("Ctrl+C 结束")
    except Exception as exc:
        if not app.done:
            print(f"[error] {exc}")
            app.finish_and_stop("异常结束")
            raise
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
