"""Bounded Scout-only action verification; run deliberately during an idle window.

Uses verify-popup.py's focus guards and physical-DPI capture. The clipboard is
restored from in-memory HGLOBAL bytes, and its original contents are never logged.
No preview card is opened. Result: target/scout-benchmarks/popup-actions.json.
"""
import ctypes as c
from ctypes import wintypes as w
import importlib.util
import json
import ntpath
import os
from pathlib import Path
import re
import struct
import subprocess
import time

ROOT = Path(__file__).resolve().parents[1]
OUT = ROOT.parents[1] / "target/scout-benchmarks"  # untracked: raw output holds machine-specific measurements
OUT.mkdir(parents=True, exist_ok=True)
OUTPUT = OUT / "popup-actions.json"
HISTORY = ROOT.parents[1] / "target/popup-action-picks.jsonl"
MAX_CLIPBOARD = 16 * 1024 * 1024

spec = importlib.util.spec_from_file_location("scout_popup_verifier", ROOT / "scripts/verify-popup.py")
h = importlib.util.module_from_spec(spec)
spec.loader.exec_module(h)
u = h.u
k = c.WinDLL("kernel32", use_last_error=True)

class LASTINPUTINFO(c.Structure):
    _fields_ = [("cbSize", w.UINT), ("dwTime", w.DWORD)]

class GUITHREADINFO(c.Structure):
    _fields_ = [("cbSize", w.DWORD), ("flags", w.DWORD),
                ("hwndActive", w.HWND), ("hwndFocus", w.HWND),
                ("hwndCapture", w.HWND), ("hwndMenuOwner", w.HWND),
                ("hwndMoveSize", w.HWND), ("hwndCaret", w.HWND), ("rcCaret", w.RECT)]

u.GetLastInputInfo.argtypes = [c.POINTER(LASTINPUTINFO)]
u.GetWindowThreadProcessId.argtypes = [w.HWND, c.POINTER(w.DWORD)]
u.GetWindowThreadProcessId.restype = w.DWORD
u.GetGUIThreadInfo.argtypes = [w.DWORD, c.POINTER(GUITHREADINFO)]
u.GetClassNameW.argtypes = [w.HWND, w.LPWSTR, c.c_int]
u.GetWindowTextW.argtypes = [w.HWND, w.LPWSTR, c.c_int]
u.CreateWindowExW.argtypes = [w.DWORD, w.LPCWSTR, w.LPCWSTR, w.DWORD, c.c_int, c.c_int, c.c_int, c.c_int, w.HWND, w.HANDLE, w.HINSTANCE, c.c_void_p]
u.CreateWindowExW.restype = w.HWND
u.DestroyWindow.argtypes = [w.HWND]
u.OpenClipboard.argtypes = [w.HWND]
u.EnumClipboardFormats.argtypes = [w.UINT]
u.EnumClipboardFormats.restype = w.UINT
u.GetClipboardData.argtypes = [w.UINT]
u.GetClipboardData.restype = w.HANDLE
u.SetClipboardData.argtypes = [w.UINT, w.HANDLE]
u.SetClipboardData.restype = w.HANDLE
k.GetTickCount.restype = w.DWORD
k.GlobalSize.argtypes = [w.HGLOBAL]
k.GlobalSize.restype = c.c_size_t
k.GlobalLock.argtypes = [w.HGLOBAL]
k.GlobalLock.restype = c.c_void_p
k.GlobalUnlock.argtypes = [w.HGLOBAL]
k.GlobalAlloc.argtypes = [w.UINT, c.c_size_t]
k.GlobalAlloc.restype = w.HGLOBAL
k.GlobalFree.argtypes = [w.HGLOBAL]
k.GlobalFree.restype = w.HGLOBAL
WNDENUMPROC = c.WINFUNCTYPE(w.BOOL, w.HWND, w.LPARAM)
u.EnumWindows.argtypes = [WNDENUMPROC, w.LPARAM]


def normalized(path):
    return ntpath.normcase(ntpath.normpath(str(path)))


def idle_seconds():
    info = LASTINPUTINFO(c.sizeof(LASTINPUTINFO), 0)
    if not u.GetLastInputInfo(c.byref(info)):
        raise c.WinError(c.get_last_error())
    return ((k.GetTickCount() - info.dwTime) & 0xFFFFFFFF) / 1000.0


def clipboard_open(owner=None):
    end = time.perf_counter() + 0.2
    while not u.OpenClipboard(owner):
        if time.perf_counter() >= end:
            raise RuntimeError("Clipboard is busy; preserving its contents")
        time.sleep(0.005)


def clipboard_bytes(fmt):
    handle = u.GetClipboardData(fmt)
    size = k.GlobalSize(handle) if handle else 0
    if not handle or not size or size > MAX_CLIPBOARD:
        raise RuntimeError("Clipboard contains an unsupported handle or oversized format")
    pointer = k.GlobalLock(handle)
    if not pointer:
        raise RuntimeError("Clipboard format could not be read as HGLOBAL bytes")
    try:
        return c.string_at(pointer, size)
    finally:
        k.GlobalUnlock(handle)


def snapshot_clipboard():
    clipboard_open()
    try:
        formats = []
        fmt = 0
        total = 0
        unsupported = {2, 3, 9, 14, 0x80, 0x82, 0x83, 0x8E}
        while True:
            c.set_last_error(0)
            fmt = u.EnumClipboardFormats(fmt)
            if not fmt:
                if c.get_last_error():
                    raise c.WinError(c.get_last_error())
                return formats
            if fmt in unsupported:
                raise RuntimeError("Clipboard contains a non-HGLOBAL format; clipboard tests skipped")
            data = clipboard_bytes(fmt)
            total += len(data)
            if total > MAX_CLIPBOARD:
                raise RuntimeError("Clipboard exceeds 16 MiB; clipboard tests skipped")
            formats.append((fmt, data))
    finally:
        u.CloseClipboard()


def restore_clipboard(formats, owner):
    # Allocate and copy everything before EmptyClipboard, preserving the current
    # clipboard if allocation fails. Successful SetClipboardData transfers ownership.
    allocations = []
    try:
        for fmt, data in formats:
            handle = k.GlobalAlloc(2, len(data))  # GMEM_MOVEABLE
            if not handle:
                raise MemoryError("Could not allocate clipboard restoration memory")
            allocations.append([fmt, handle])
            pointer = k.GlobalLock(handle)
            if not pointer:
                raise RuntimeError("Could not lock clipboard restoration memory")
            try:
                c.memmove(pointer, data, len(data))
            finally:
                k.GlobalUnlock(handle)
        clipboard_open(owner)
        try:
            if not u.EmptyClipboard():
                raise c.WinError(c.get_last_error())
            for allocation in allocations:
                fmt, handle = allocation
                if not u.SetClipboardData(fmt, handle):
                    raise c.WinError(c.get_last_error())
                allocation[1] = None
        finally:
            u.CloseClipboard()
    finally:
        for _, handle in allocations:
            if handle:
                k.GlobalFree(handle)


def read_clipboard(fmt):
    clipboard_open()
    try:
        return clipboard_bytes(fmt)
    finally:
        u.CloseClipboard()


def explorer_windows():
    result = set()
    @WNDENUMPROC
    def visit(window, _):
        name = c.create_unicode_buffer(128)
        u.GetClassNameW(window, name, len(name))
        if name.value == "CabinetWClass":
            result.add(int(window))
        return True
    if not u.EnumWindows(visit, 0):
        raise c.WinError(c.get_last_error())
    return result


def menu_active(window):
    thread = u.GetWindowThreadProcessId(window, None)
    info = GUITHREADINFO()
    info.cbSize = c.sizeof(info)
    if not u.GetGUIThreadInfo(thread, c.byref(info)):
        raise c.WinError(c.get_last_error())
    return bool(info.flags & (0x4 | 0x10))


def picks():
    if not HISTORY.exists():
        return []
    return [json.loads(line) for line in HISTORY.read_text().splitlines() if line.strip()]


def select_path(query, path):
    state = h.query(query)
    wanted = normalized(path)
    index = next((i for i, value in enumerate(state.get("rows", [])) if normalized(value) == wanted), None)
    assert index is not None, f"Own test path absent from results for {query!r}"
    selected = state.get("selected", 0)
    for _ in range(abs(index - selected)):
        h.key(0x28 if index > selected else 0x26)
    h.wait_for(lambda: h.state().get("selected") == index, seconds=0.4)
    return h.guard()


def main():
    results = {"status": "blocked", "checks": {}, "skipped": {}, "errors": []}
    started = time.perf_counter()
    resident = None
    original_clipboard = None
    clipboard_changed = False
    clipboard_owner = None
    baseline_explorers = set()
    caused_explorers = set()
    previous_foreground = u.GetForegroundWindow()
    operation_deadline = started + 8.0
    hard_deadline = started + 9.8
    native_run = subprocess.run
    native_wait = h.wait_for

    def remaining(cleanup=False):
        left = (hard_deadline if cleanup else operation_deadline) - time.perf_counter()
        if left <= 0:
            raise TimeoutError("Bounded action-test time budget exhausted")
        return left

    def bounded_run(*args, **kwargs):
        kwargs["timeout"] = min(kwargs.get("timeout", 30), remaining())
        return native_run(*args, **kwargs)

    def bounded_wait(check, seconds=5):
        return native_wait(check, min(seconds, remaining()))

    def record(name, body):
        remaining()
        try:
            body()
            results["checks"][name] = "passed"
        except Exception as error:
            results["checks"][name] = "failed"
            results["errors"].append(f"{name}: {type(error).__name__}: {error}")
            raise

    def close_new_foreground():
        front = u.GetForegroundWindow()
        if front and int(front) in caused_explorers and int(front) not in baseline_explorers:
            u.PostMessageW(front, 0x10, 0, 0)  # WM_CLOSE, never inject keys into Explorer.
            return True
        return False

    try:
        idle = idle_seconds()
        results["idle_seconds_before_test"] = round(idle, 3)
        if idle < 15.0:
            results["blocked_reason"] = "User input is newer than 15 seconds; no window was shown or input injected"
            return results
        h.subprocess.run = bounded_run
        h.wait_for = bounded_wait
        try:
            original_clipboard = snapshot_clipboard()
            results["clipboard_snapshot"] = {"formats": len(original_clipboard), "bytes": sum(len(data) for _, data in original_clipboard)}
        except Exception as error:
            results["skipped"]["clipboard"] = str(error)
        baseline_explorers = explorer_windows()
        original_picks = len(picks())
        # An explicitly authorized test quit can stop the installed resident. This
        # script launches and finally quits only its own release daemon afterward.
        h.run("quit")
        h.wait_for(lambda: not h.hwnd(), seconds=0.8)
        env = dict(os.environ, SCOUT_DIAGNOSTICS="1")
        resident = subprocess.Popen([str(h.EXE), "--history", str(HISTORY), "daemon"], env=env)
        h.wait_for(h.hwnd, seconds=1.5)
        log_path = h.DATA / "scout.log"
        log_offset = log_path.stat().st_size if log_path.exists() else 0
        show_started = time.perf_counter()
        h.show()
        results["launch_to_visible_ms"] = round((time.perf_counter() - show_started) * 1000, 3)
        results["diagnostics"] = "Enabled for proof; file I/O can increase timing"
        cargo_query = "scout Cargo.toml"
        select_path(cargo_query, ROOT / "Cargo.toml")
        h.capture(h.guard(), OUT / "popup-actions.png")
        results["capture"] = "target/scout-benchmarks/popup-actions.png (Scout rectangle only)"

        if original_clipboard is not None:
            # Message-only, never visible: restoration survives a Scout crash.
            clipboard_owner = u.CreateWindowExW(0, "STATIC", "Scout verification clipboard", 0, 0, 0, 0, 0, c.c_void_p(-3), None, None, None)
            if not clipboard_owner:
                raise c.WinError(c.get_last_error())
            def text_copy():
                nonlocal clipboard_changed
                h.guard()
                clipboard_changed = True
                h.key(0x43, (0x11, 0x10))
                def copied():
                    try:
                        value = read_clipboard(13).decode("utf-16-le").split("\0", 1)[0]
                        return normalized(value) == normalized(ROOT / "Cargo.toml")
                    except Exception:
                        return False
                h.wait_for(copied, seconds=0.5)
            record("Ctrl+Shift+C path", text_copy)

            def file_copy():
                h.guard()
                h.key(0x43, (0x11,))
                def copied():
                    try:
                        data = read_clipboard(15)
                        offset, _, _, _, wide = struct.unpack_from("<IiiII", data)
                        assert wide and offset >= 20
                        paths = [value for value in data[offset:].decode("utf-16-le").split("\0") if value]
                        return [normalized(path) for path in paths] == [normalized(ROOT / "Cargo.toml")]
                    except Exception:
                        return False
                h.wait_for(copied, seconds=0.5)
            record("Ctrl+C CF_HDROP", file_copy)

        def context_menu():
            window = h.guard()
            original_query = h.state().get("query")
            h.key(0x5D)  # Apps key.
            h.wait_for(lambda: menu_active(window), seconds=0.5)
            try:
                h.run("debug-query", "refused-during-context-menu")
            except subprocess.CalledProcessError:
                results["checks"]["debug-query refused during menu"] = "passed"
            else:
                raise AssertionError("debug-query was accepted while native menu was open")
            h.key(0x1B)  # Guarded on Scout owner even during its native menu.
            h.wait_for(lambda: not menu_active(window), seconds=0.5)
            h.wait_for(lambda: h.state().get("query") == original_query, seconds=0.3)
            assert u.IsWindowVisible(window) and u.GetForegroundWindow() == window, "Menu dismissal hid Scout or lost owner focus"
        record("context menu and guarded dismissal", context_menu)

        def launch_action(name, query, target, modifiers):
            h.show() if not (h.hwnd() and u.IsWindowVisible(h.hwnd()) and u.GetForegroundWindow() == h.hwnd()) else None
            select_path(query, target)
            before = explorer_windows()
            h.key(0x0D, modifiers)
            h.wait_for(lambda: not u.IsWindowVisible(h.hwnd()), seconds=0.5)
            deadline = min(time.perf_counter() + 0.8, operation_deadline)
            fresh = set()
            while time.perf_counter() < deadline:
                fresh = explorer_windows() - before - baseline_explorers
                if fresh:
                    break
                time.sleep(0.01)
            # A new HWND alone is insufficient: only claim the foreground,
            # uniquely observed repo-folder window that follows this action.
            foreground = u.GetForegroundWindow()
            own_candidates = set()
            for window in fresh:
                title = c.create_unicode_buffer(512)
                u.GetWindowTextW(window, title, len(title))
                if title.value.casefold() in {ROOT.name.casefold(), (ROOT.name + " - File Explorer").casefold()}:
                    own_candidates.add(window)
            if len(own_candidates) == 1 and foreground and int(foreground) in own_candidates:
                caused_explorers.update(own_candidates)
            if not fresh:
                results["skipped"][name + " Explorer observation"] = "No new CabinetWClass window; existing Explorer may have handled the request and was left untouched"
            elif not close_new_foreground():
                results["skipped"][name + " Explorer cleanup"] = "New Explorer was not foreground; no existing or background window was closed"
            else:
                h.wait_for(lambda: not (explorer_windows() & own_candidates), seconds=0.5)
        record("Enter opens own repo folder", lambda: launch_action("open", "dev scout", ROOT, ()))
        record("Ctrl+Enter reveals Cargo.toml", lambda: launch_action("reveal", cargo_query, ROOT / "Cargo.toml", (0x11,)))

        def history_check():
            new_picks = picks()[original_picks:]
            expected = [(ROOT, "dev scout"), (ROOT / "Cargo.toml", cargo_query)]
            for path, query in expected:
                assert any(normalized(pick["path"]) == normalized(path) and pick["query"] == " ".join(query.lower().split()) for pick in new_picks), "Isolated history lacks the expected successful action/query"
            if original_clipboard is not None:
                assert sum(normalized(p["path"]) == normalized(ROOT / "Cargo.toml") and p["query"] == cargo_query.lower() for p in new_picks) >= 3, "Copy and reveal history picks were not all recorded"
            results["new_isolated_history_picks"] = len(new_picks)
        record("isolated history path/query", history_check)
        results["skipped"]["Preview card"] = "Not invoked: the bounded action test leaves the preview card to the live preview check"
        if log_path.exists():
            with log_path.open("rb") as source:
                source.seek(log_offset)
                log_tail = source.read().decode("utf-8", errors="replace")
            match = re.search(r"show_to_first_frame_ms=([0-9.]+)", log_tail)
            if match:
                results["show_visible_commit_log_proxy_ms"] = float(match.group(1))
        results["status"] = "passed"
    except Exception as error:
        results["status"] = "failed"
        if not results["errors"] or str(error) not in results["errors"][-1]:
            results["errors"].append(f"{type(error).__name__}: {error}")
    finally:
        h.subprocess.run = native_run
        h.wait_for = native_wait
        if resident is not None:
            # A failure during menu probing must not strand the menu, but Escape
            # remains strictly guarded on Scout, never on an external foreground app.
            try:
                if h.hwnd() and u.GetForegroundWindow() == h.hwnd() and menu_active(h.hwnd()):
                    h.key(0x1B)
            except Exception as error:
                results["errors"].append(f"menu cleanup: {error}")
            if clipboard_changed:
                try:
                    if not clipboard_owner:
                        raise RuntimeError("Clipboard restoration owner is unavailable")
                    restore_clipboard(original_clipboard, clipboard_owner)
                    results["clipboard_restored"] = True
                except Exception as error:
                    results["clipboard_restored"] = False
                    results["status"] = "failed"
                    results["errors"].append(f"clipboard restoration: {error}")
            close_new_foreground()
            try:
                owner = h.hwnd()
                owner_pid = w.DWORD()
                if owner:
                    u.GetWindowThreadProcessId(owner, c.byref(owner_pid))
                if resident.poll() is None and owner_pid.value == resident.pid:
                    native_run([str(h.EXE), "quit"], capture_output=True, timeout=max(0.05, min(0.5, hard_deadline - time.perf_counter())))
                elif resident.poll() is None:
                    resident.terminate()
                resident.wait(timeout=max(0.05, min(0.5, hard_deadline - time.perf_counter())))
            except Exception as error:
                # Terminate only the Popen process this test created, never an
                # installed resident, another matching name, or an existing app.
                if resident.poll() is None:
                    resident.terminate()
                results["errors"].append(f"own resident cleanup: {type(error).__name__}: {error}")
            if previous_foreground and time.perf_counter() < hard_deadline:
                # Restoring focus does not send keys, mouse input, or window-close messages.
                u.SetForegroundWindow(previous_foreground)
        if clipboard_owner:
            u.DestroyWindow(clipboard_owner)
        if results["errors"]:
            results["status"] = "failed"
        results["elapsed_seconds"] = round(time.perf_counter() - started, 3)
        OUTPUT.parent.mkdir(exist_ok=True)
        OUTPUT.write_text(json.dumps(results, indent=2))
        print(json.dumps(results, indent=2))
    return results


if __name__ == "__main__":
    result = main()
    raise SystemExit(1 if result["status"] == "failed" else 0)
