"""Drive only Scout's foreground window; save a cropped capture and measurements.
Run after a release build, using Python with psutil and Pillow installed.
"""
import ctypes as c
from ctypes import wintypes as w
import json
import os
from pathlib import Path
import subprocess
import time
import psutil

ROOT = Path(__file__).resolve().parents[1]
OUT = ROOT.parents[1] / "target/scout-benchmarks"  # untracked: raw output holds machine-specific measurements
OUT.mkdir(parents=True, exist_ok=True)
WORKSPACE = ROOT.parents[1]  # windowsill root, where target/ lives
EXE = WORKSPACE / "target/release/scout.exe"
DATA = Path(os.environ["LOCALAPPDATA"]) / "Scout"
u = c.WinDLL("user32", use_last_error=True)
u.SetProcessDpiAwarenessContext.argtypes = [c.c_void_p]
u.SetProcessDpiAwarenessContext(c.c_void_p(-4))
u.FindWindowW.argtypes = [w.LPCWSTR, w.LPCWSTR]
u.FindWindowW.restype = w.HWND
u.GetForegroundWindow.restype = w.HWND
u.IsWindowVisible.argtypes = [w.HWND]
u.GetWindowRect.argtypes = [w.HWND, c.POINTER(w.RECT)]
u.SetForegroundWindow.argtypes = [w.HWND]
u.PostMessageW.argtypes = [w.HWND, w.UINT, w.WPARAM, w.LPARAM]
u.keybd_event.argtypes = [w.BYTE, w.BYTE, w.DWORD, c.c_size_t]


class LASTINPUTINFO(c.Structure):
    _fields_ = [("cbSize", w.UINT), ("dwTime", w.DWORD)]


u.GetLastInputInfo.argtypes = [c.POINTER(LASTINPUTINFO)]


def last_input_tick():
    """The tick count of the system's last keyboard or mouse input, injected input included."""
    info = LASTINPUTINFO(c.sizeof(LASTINPUTINFO), 0)
    assert u.GetLastInputInfo(c.byref(info)), "GetLastInputInfo failed"
    return info.dwTime


# The last input tick that was ours (or the script's start). Every key checks that nothing newer arrived: a newer
# tick is the user back at the keyboard or mouse, and a key injected then would land in their work.
own_last_input = last_input_tick()


def refuse_if_user_resumed(current=None, own=None):
    """Raises when the last input is not the script's own. Ticks wrap at 49 days, so this tests equality, not order."""
    current = last_input_tick() if current is None else current
    own = own_last_input if own is None else own
    if current != own:
        raise AssertionError("User input arrived since the script's last key; stopping before injecting another")


def run(*args):
    return subprocess.run([str(EXE), *args], capture_output=True, text=True, check=True, timeout=30)


def wait_for(check, seconds=5):
    deadline = time.perf_counter() + seconds
    while time.perf_counter() < deadline:
        value = check()
        if value:
            return value
        time.sleep(0.01)
    raise AssertionError("Scout did not reach the expected state")


def hwnd():
    return u.FindWindowW("ScoutPopup", None)


def guard():
    window = hwnd()
    assert window and u.GetForegroundWindow() == window, "Scout lost focus; refusing keyboard input"
    return window


def key(vk, modifiers=()):
    global own_last_input
    guard()
    refuse_if_user_resumed()
    for mod in modifiers:
        u.keybd_event(mod, 0, 0, 0)
    u.keybd_event(vk, 0, 0, 0)
    u.keybd_event(vk, 0, 2, 0)
    for mod in reversed(modifiers):
        u.keybd_event(mod, 0, 2, 0)
    own_last_input = last_input_tick()


def state():
    try:
        return json.loads((DATA / "debug.json").read_text())
    except (FileNotFoundError, json.JSONDecodeError):
        return {}


def query(text):
    guard()
    run("debug-query", text)
    def completed():
        s = state()
        return s if s.get("query") == text and not s.get("pending", True) else None
    return wait_for(completed)


def show():
    run("show")
    wait_for(lambda: hwnd() and u.IsWindowVisible(hwnd()) and u.GetForegroundWindow() == hwnd())


def ram(process):
    # Windows USS counts resident private pages, rather than private commit bytes.
    info = process.memory_full_info()
    return {"private_working_set_mib": info.uss / 1048576, "working_set_mib": info.rss / 1048576}


def capture(window, destination):
    # BitBlt reads only Scout's rectangle; no full-screen image is captured.
    from PIL import Image
    rect = w.RECT()
    assert u.GetWindowRect(window, c.byref(rect))
    width, height = rect.right - rect.left, rect.bottom - rect.top
    g = c.WinDLL("gdi32", use_last_error=True)
    u.GetDC.argtypes = [w.HWND]
    u.GetDC.restype = w.HDC
    u.ReleaseDC.argtypes = [w.HWND, w.HDC]
    g.CreateCompatibleDC.argtypes = [w.HDC]
    g.CreateCompatibleDC.restype = w.HDC
    g.CreateCompatibleBitmap.argtypes = [w.HDC, c.c_int, c.c_int]
    g.CreateCompatibleBitmap.restype = w.HBITMAP
    g.SelectObject.argtypes = [w.HDC, w.HANDLE]
    g.SelectObject.restype = w.HANDLE
    g.BitBlt.argtypes = [w.HDC, c.c_int, c.c_int, c.c_int, c.c_int, w.HDC, c.c_int, c.c_int, w.DWORD]
    g.GetDIBits.argtypes = [w.HDC, w.HBITMAP, w.UINT, w.UINT, c.c_void_p, c.c_void_p, w.UINT]
    g.DeleteObject.argtypes = [w.HANDLE]
    g.DeleteDC.argtypes = [w.HDC]
    screen = u.GetDC(None)
    dc = g.CreateCompatibleDC(screen)
    bitmap = g.CreateCompatibleBitmap(screen, width, height)
    old = g.SelectObject(dc, bitmap)
    try:
        assert g.BitBlt(dc, 0, 0, width, height, screen, rect.left, rect.top, 0x00CC0020)
        header = c.create_string_buffer(40)
        import struct
        struct.pack_into("<IiiHHIIiiII", header, 0, 40, width, -height, 1, 32, 0, width * height * 4, 0, 0, 0, 0)
        pixels = c.create_string_buffer(width * height * 4)
        g.SelectObject(dc, old)
        assert g.GetDIBits(dc, bitmap, 0, height, pixels, header, 0)
        Image.frombytes("RGB", (width, height), pixels.raw, "raw", "BGRX").save(destination)
    finally:
        g.SelectObject(dc, old)
        g.DeleteObject(bitmap)
        g.DeleteDC(dc)
        u.ReleaseDC(None, screen)


def main():
    previous = u.GetForegroundWindow()
    run("quit")
    wait_for(lambda: not hwnd())
    env = dict(os.environ, SCOUT_DIAGNOSTICS="1")
    resident = subprocess.Popen([str(EXE), "--history", str(WORKSPACE / "target/popup-smoke-picks.jsonl"), "daemon"], env=env)
    process = psutil.Process(resident.pid)
    wait_for(hwnd)
    time.sleep(1)
    measurements = {"startup": ram(process)}
    try:
        show()
        time.sleep(1)  # Verify input works after entry animation and all timers stop.
        s = query("scout Cargo.toml")
        assert str(ROOT / "Cargo.toml").lower() in [p.lower() for p in s["rows"]], s
        query("scout")
        key(0x28)
        wait_for(lambda: state().get("selected") == 1)
        key(0x26)
        wait_for(lambda: state().get("selected") == 0)
        s = query("scout-ui-no-such-file-938221")
        assert not s["rows"] and s["notice"] == "No matches", s
        # A real injected character exercises WM_KEYDOWN -> WM_CHAR -> worker -> paint.
        key(0x41, (0x11,))
        key(0x53)
        wait_for(lambda: state().get("query", "").lower() == "s")
        for i in range(50):
            query(["readme", "notes", "invoice", "report", "photo", "setup"][i % 6])
        query("scout Cargo.toml")
        capture(guard(), OUT / "popup.png")
        key(0x1B)
        wait_for(lambda: not u.IsWindowVisible(hwnd()))
        time.sleep(1)
        measurements["after_50_searches"] = ram(process)
        show()
        assert state().get("query", "") == ""
        time.sleep(1)
        # Restoring the previous foreground app tests real synchronous deactivation.
        if previous and u.SetForegroundWindow(previous):
            wait_for(lambda: not u.IsWindowVisible(hwnd()))
            measurements["click_away"] = "passed"
        else:
            measurements["click_away"] = "foreground switch refused"
        measurements["checks"] = "typing, live results, selection, no matches, Escape, reopen, and 50 searches passed"
    finally:
        run("quit")
        resident.wait(timeout=10)
    (OUT / "popup-smoke.json").write_text(json.dumps(measurements, indent=2))
    print(json.dumps(measurements, indent=2))


if __name__ == "__main__":
    main()
