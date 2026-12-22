#!/usr/bin/env python3
"""Release-build memory measurement for egui-mockup (native eframe window, Hyprland/Wayland).

For each run this launches target/release/egui-mockup with --theme dsh, waits for the
window to appear in hyprctl and for memory to settle, then reads:
  - /proc/<pid>/status       VmRSS, VmHWM, VmSize
  - /proc/<pid>/smaps_rollup Pss, Rss, Pss_Anon, Pss_File
The "switched" runs launch with --theme dsh and pass
--switch-after 2.0 --switch-to wagecage-dark so the app really cycles to the WAGE
theme in-process before we sample again (~1.3 s after the switch).

GPU/driver memory (VRAM, GEM, Vulkan allocations) is NOT part of RSS/PSS.
Run:  python3 scripts/measure_memory.py [--runs 3] [--settle 2.5]
"""
import argparse
import datetime as dt
import json
import os
import platform
import statistics
import subprocess
import sys
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
BIN = ROOT / "target" / "release" / "egui-mockup"
ART = ROOT.parent / "artifacts" / "egui"
RAW_DIR = ART / "measurements"
LOG_DIR = ART / "logs"
WINDOW_CLASS = "harutal-egui-mockup"


def sh(cmd):
    try:
        return subprocess.check_output(cmd, text=True, stderr=subprocess.DEVNULL, timeout=10).strip()
    except Exception as e:  # noqa: BLE001
        return f"unavailable ({e})"


def window_present():
    try:
        out = subprocess.check_output(["hyprctl", "clients", "-j"], text=True, timeout=5)
        clients = json.loads(out)
    except Exception:
        return False
    return any(c.get("class") == WINDOW_CLASS for c in clients)


def read_status(pid):
    info = {}
    with open(f"/proc/{pid}/status") as f:
        for line in f:
            if line.startswith(("VmRSS:", "VmHWM:", "VmSize:", "RssAnon:", "RssFile:")):
                k, v = line.split(":", 1)
                info[k] = int(v.strip().split()[0])  # kB
    return info


def read_smaps_rollup(pid):
    info = {}
    with open(f"/proc/{pid}/smaps_rollup") as f:
        for line in f:
            if ":" in line:
                k, v = line.split(":", 1)
                parts = v.strip().split()
                if parts and parts[0].isdigit():
                    info[k] = int(parts[0])  # kB
    return info


def run_one(theme, settle, switch_to=None, switch_after=None, run_index=0, log_dir=None):
    LOG_DIR.mkdir(parents=True, exist_ok=True)
    log_path = LOG_DIR / f"memory-{theme}{'-' + switch_to if switch_to else ''}-run{run_index}.stderr.log"
    cmd = [str(BIN), "--theme", theme]
    if switch_to:
        cmd += ["--switch-after", str(switch_after), "--switch-to", switch_to]
    t0 = time.perf_counter()
    with open(log_path, "wb") as log:
        proc = subprocess.Popen(cmd, stdout=subprocess.DEVNULL, stderr=log, start_new_session=True)
    try:
        # Wait for the window to map (also a cold-start-to-window proxy).
        deadline = time.perf_counter() + 15.0
        visible = False
        while time.perf_counter() < deadline:
            if proc.poll() is not None:
                raise RuntimeError(f"app exited early with {proc.returncode}; see {log_path}")
            if window_present():
                visible = True
                break
            time.sleep(0.02)
        window_visible_s = time.perf_counter() - t0
        if not visible:
            raise RuntimeError("window did not appear within 15 s")
        if switch_to:
            # Let the in-process theme switch fire (it is relative to app start), then settle.
            remaining = (switch_after or 0.0) - window_visible_s
            if remaining > 0:
                time.sleep(remaining)
            time.sleep(1.3)
        else:
            time.sleep(settle)
        pid = proc.pid
        status = read_status(pid)
        rollup = read_smaps_rollup(pid)
        state = {}
        try:
            with open(f"/proc/{pid}/cmdline", "rb") as f:
                state["cmdline"] = f.read().replace(b"\x00", b" ").decode().strip()
        except Exception:
            pass
        rec = {
            "run": run_index,
            "launch_theme": theme,
            "theme_at_sample": (switch_to or theme),
            "switched_in_process": bool(switch_to),
            "switch_after_s": switch_after if switch_to else None,
            "settle_after_switch_s": 1.3 if switch_to else None,
            "settle_s": settle if not switch_to else None,
            "window_visible_after_s": round(window_visible_s, 3),
            "pid": pid,
            "vm_rss_kb": status.get("VmRSS"),
            "vm_hwm_kb": status.get("VmHWM"),
            "vm_size_kb": status.get("VmSize"),
            "rss_anon_kb": status.get("RssAnon"),
            "rss_file_kb": status.get("RssFile"),
            "smaps_pss_kb": rollup.get("Pss"),
            "smaps_rss_kb": rollup.get("Rss"),
            "smaps_pss_anon_kb": rollup.get("Pss_Anon"),
            "smaps_pss_file_kb": rollup.get("Pss_File"),
            "stderr_log": str(log_path),
        }
    finally:
        try:
            proc.terminate()
            proc.wait(timeout=5)
        except Exception:
            try:
                proc.kill()
            except Exception:
                pass
    time.sleep(0.4)
    return rec


def median_field(runs, key):
    vals = [r[key] for r in runs if r.get(key) is not None]
    return statistics.median(vals) if vals else None


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--runs", type=int, default=3)
    ap.add_argument("--settle", type=float, default=2.5)
    args = ap.parse_args()
    if not BIN.exists():
        print(f"missing release binary: {BIN}", file=sys.stderr)
        sys.exit(1)

    RAW_DIR.mkdir(parents=True, exist_ok=True)
    LOG_DIR.mkdir(parents=True, exist_ok=True)

    idle_runs = []
    for i in range(1, args.runs + 1):
        rec = run_one("dsh", args.settle, run_index=i)
        idle_runs.append(rec)
        print(f"idle dsh #{i}: VmRSS {rec['vm_rss_kb']} kB, Pss {rec['smaps_pss_kb']} kB, VmHWM {rec['vm_hwm_kb']} kB, window_visible {rec['window_visible_after_s']} s")

    switch_runs = []
    for i in range(1, args.runs + 1):
        rec = run_one("dsh", args.settle, switch_to="wagecage-dark", switch_after=2.0, run_index=i)
        switch_runs.append(rec)
        print(f"switch dsh->wagecage-dark #{i}: VmRSS {rec['vm_rss_kb']} kB, Pss {rec['smaps_pss_kb']} kB, VmHWM {rec['vm_hwm_kb']} kB")

    binary_size = os.path.getsize(BIN)
    meta = {
        "timestamp_utc": dt.datetime.now(dt.timezone.utc).isoformat(),
        "binary": str(BIN),
        "binary_bytes": binary_size,
        "binary_human": f"{binary_size / (1024 * 1024):.2f} MiB",
        "rustc": sh(["rustc", "--version"]),
        "cargo": sh(["cargo", "--version"]),
        "kernel": platform.release(),
        "os": sh(["bash", "-lc", "grep PRETTY_NAME /etc/os-release | cut -d= -f2-"]),
        "cpu": sh(["bash", "-lc", "grep -m1 'model name' /proc/cpuinfo | cut -d: -f2-"]),
        "wayland_display": os.environ.get("WAYLAND_DISPLAY"),
        "display": os.environ.get("DISPLAY"),
        "compositor": sh(["bash", "-lc", "hyprctl version 2>/dev/null | head -1"]),
        "monitor": sh(["bash", "-lc", "hyprctl monitors -j 2>/dev/null | python3 -c 'import sys,json; m=json.load(sys.stdin)[0]; print(m[\"name\"], m[\"width\"], \"x\", m[\"height\"], \"@\", m[\"scale\"])'"]),
        "gpu": sh(["bash", "-lc", "lspci -nn 2>/dev/null | grep -iE 'vga|3d' | head -1"]),
    }

    out = {
        "protocol": "SPEC.md measurement protocol 1: native windowed app idle memory. Launch --theme dsh, wait for first frame + settle, read /proc/<pid>/status and /proc/<pid>/smaps_rollup. 3 launches, report median. Then switch to wagecage-dark in-process and sample ~1.3 s after the switch.",
        "excluded_memory": "GPU/driver memory (VRAM, GEM, Vulkan device allocations, shared GPU buffers) is not included in VmRSS/PSS. PSS is the better cross-process estimate of proportional resident memory.",
        "idle_dsh": {"runs": idle_runs, "median": {k: median_field(idle_runs, k) for k in ["vm_rss_kb", "vm_hwm_kb", "vm_size_kb", "rss_anon_kb", "rss_file_kb", "smaps_pss_kb", "smaps_rss_kb", "window_visible_after_s"]}},
        "after_switch_to_wagecage_dark": {"runs": switch_runs, "median": {k: median_field(switch_runs, k) for k in ["vm_rss_kb", "vm_hwm_kb", "smaps_pss_kb", "smaps_rss_kb", "vm_size_kb"]}},
        "meta": meta,
    }
    out_path = RAW_DIR / "memory-raw.json"
    out_path.write_text(json.dumps(out, indent=2) + "\n")
    print(f"\nwrote {out_path}")
    print("medians (kB):", json.dumps({"idle_dsh": out["idle_dsh"]["median"], "after_switch": out["after_switch_to_wagecage_dark"]["median"]}))


if __name__ == "__main__":
    main()
