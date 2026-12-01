#!/usr/bin/env python3
"""
Opaque-Box Windows UI E2E & Independent Judge Rubric Runner for Inkue.

Uses WebView2 remote debugging + Playwright `connect_over_cdp` across all 4
Tauri windows (main, preferences, mixer, float-timer) inside isolated APPDATA
and WEBVIEW2_USER_DATA_FOLDER directories.
"""

from __future__ import annotations

import argparse
import os
import re
import shutil
import socket
import subprocess
import sys
import tempfile
import time
import traceback
from pathlib import Path
from typing import Callable, Optional

from playwright.sync_api import Page, sync_playwright

INKUE_DIR = Path(__file__).resolve().parents[2]
SRC_TAURI = INKUE_DIR / "src-tauri"
MPV_VENDOR = SRC_TAURI / "vendor" / "mpv"
DEBUG_EXE = SRC_TAURI / "target" / "debug" / "inkue.exe"
RELEASE_EXE = SRC_TAURI / "target" / "release" / "inkue.exe"

SFX_DIR = Path(r"C:\Users\andre\OneDrive\Desktop\Audio Files\Renatus Sound Effects")
AUDIO_DIR = Path(r"C:\Users\andre\OneDrive\Desktop\Audio Files\Renatus Audio")

MP3_HORN = SFX_DIR / "Turbo Street Funk - The Price Is Right Losing Horn.mp3"
MP3_YAKETY = SFX_DIR / "Boots Randolph - Yakety Sax (Benny Hill Theme).mp3"
MP3_NFL = SFX_DIR / "Scott Schreer - NFL on FOX Theme.mp3"
MP3_JEOPARDY = SFX_DIR / "Merv Griffin - Jeopardy! Main Theme (Think!).mp3"
MP3_WHEEL = SFX_DIR / "Merv Griffin - Wheel of Fortune Theme (Changing Keys).mp3"
MP3_THUNDER = AUDIO_DIR / "AC-DC - Thunderstruck [Start 00-25].mp3"
MP3_CANTHOLD = AUDIO_DIR / "Macklemore & Ryan Lewis feat. Ray Dalton - Can't Hold Us [Start 01-25].mp3"
MP3_SEVEN_NATION = AUDIO_DIR / "The White Stripes - Seven Nation Army [Start 00-00].mp3"
MP3_MOTLEY = AUDIO_DIR / "Mötley Crüe - Kickstart My Heart [Start 00-15].mp3"

ABSENT_DANTE_ID = "{0.0.0.00000000}.{baffbd47-4c74-4d59-a9e4-2dd302e3ff88}"


def find_free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return int(s.getsockname()[1])


def resolve_exe(explicit_exe: Optional[str], require_packaged: bool) -> Path:
    if explicit_exe:
        p = Path(explicit_exe)
        if not p.exists():
            raise FileNotFoundError(f"Specified --exe does not exist: {p}")
        return p
    if RELEASE_EXE.exists():
        return RELEASE_EXE
    if require_packaged:
        raise FileNotFoundError(
            f"--require-packaged set, but packaged release exe not found at {RELEASE_EXE}"
        )
    if DEBUG_EXE.exists():
        return DEBUG_EXE
    raise FileNotFoundError(f"No inkue.exe found at {RELEASE_EXE} or {DEBUG_EXE}")


class InkueSession:
    def __init__(self, exe_path: Path):
        self.exe_path = exe_path
        self.tmp_root = Path(tempfile.mkdtemp(prefix="inkue_ui_e2e_"))
        self.appdata = self.tmp_root / "appdata"
        self.wv2_data = self.tmp_root / "wv2"
        self.shows_dir = self.tmp_root / "shows"
        self.temp_fixtures = self.tmp_root / "fixtures"
        for d in (self.appdata, self.wv2_data, self.shows_dir, self.temp_fixtures):
            d.mkdir(parents=True, exist_ok=True)
        self.port = find_free_port()
        self.proc: Optional[subprocess.Popen] = None
        self.pw = None
        self.browser = None
        self.pages: dict[str, Page] = {}
        self.page_errors: list[str] = []
        self.console_errors: list[str] = []

    def start(self) -> None:
        env = os.environ.copy()
        env["APPDATA"] = str(self.appdata)
        env["WEBVIEW2_USER_DATA_FOLDER"] = str(self.wv2_data)
        env["WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS"] = f"--remote-debugging-port={self.port}"
        if MPV_VENDOR.exists():
            env["PATH"] = f"{MPV_VENDOR};{self.exe_path.parent};{env.get('PATH', '')}"

        self.proc = subprocess.Popen(
            [str(self.exe_path)],
            cwd=str(self.exe_path.parent),
            env=env,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )

        self.pw = sync_playwright().start()
        deadline = time.time() + 30.0
        last_err: Optional[Exception] = None
        while time.time() < deadline:
            if self.proc.poll() is not None:
                raise RuntimeError(
                    f"inkue.exe exited prematurely with code {self.proc.returncode}"
                )
            try:
                self.browser = self.pw.chromium.connect_over_cdp(
                    f"http://127.0.0.1:{self.port}"
                )
                break
            except Exception as exc:  # noqa: BLE001
                last_err = exc
                time.sleep(0.35)

        if self.browser is None:
            raise RuntimeError(f"Failed to connect Playwright CDP on port {self.port}: {last_err}")

        # Map all 4 Tauri WebView2 windows (main, preferences, mixer, float-timer)
        deadline = time.time() + 20.0
        while time.time() < deadline:
            self.pages.clear()
            for ctx in self.browser.contexts:
                for page in ctx.pages:
                    try:
                        label = page.evaluate(
                            "window.__TAURI_INTERNALS__?.metadata?.currentWindow?.label"
                        )
                        if label:
                            self.pages[label] = page
                    except Exception:  # noqa: BLE001
                        pass
            if {"main", "preferences", "mixer", "float-timer"}.issubset(self.pages.keys()):
                break
            time.sleep(0.25)

        if "main" not in self.pages:
            raise RuntimeError(f"Timed out waiting for main window; got {list(self.pages.keys())}")

        for label, page in self.pages.items():
            page.on(
                "pageerror",
                lambda err, lbl=label: self.page_errors.append(f"[{lbl}] {err}"),
            )
            page.on(
                "console",
                lambda msg, lbl=label: (
                    self.console_errors.append(f"[{lbl}] {msg.text}")
                    if msg.type == "error"
                    else None
                ),
            )

        # Wait for main React tree and keep test audio quiet on host speakers
        self.main.set_default_timeout(6000)
        if "preferences" in self.pages:
            self.prefs.set_default_timeout(6000)
        self.main.wait_for_selector("button:has-text('File')", timeout=15000)
        self.main.wait_for_timeout(500)
        self.dismiss_update_dialog()
        self.invoke(self.main, "set_master_volume", {"db": -48.0})

    @property
    def main(self) -> Page:
        return self.pages["main"]

    @property
    def prefs(self) -> Page:
        return self.pages["preferences"]

    def invoke(self, page: Page, cmd: str, args: Optional[dict] = None):
        return page.evaluate(
            "async ({ cmd, args }) => await window.__TAURI__.core.invoke(cmd, args || {})",
            {"cmd": cmd, "args": args or {}},
        )

    def emit_drop(
        self,
        page: Page,
        paths: list[str],
        x: Optional[float] = None,
        y: Optional[float] = None,
    ) -> None:
        if x is None or y is None:
            coords = page.evaluate(
                """() => {
                    const dpr = window.devicePixelRatio || 1;
                    // Find CueListView rows container or CartView grid container
                    const emptyList = Array.from(document.querySelectorAll('div'))
                        .find(el => el.textContent?.trim() === 'No cues. Press Ctrl+N or drag an audio file here.');
                    const emptyCart = Array.from(document.querySelectorAll('div'))
                        .find(el => el.textContent?.trim() === 'Drag cues from the toolbar to add them here.');
                    const firstRow = document.querySelector('[data-cue-index="0"]');
                    const firstCue = document.querySelector('[data-cue-id]');
                    const zone =
                        (emptyList && emptyList.parentElement) ||
                        (firstRow && firstRow.parentElement) ||
                        (emptyCart && emptyCart.parentElement) ||
                        (firstCue && firstCue.parentElement);
                    if (zone) {
                        const r = zone.getBoundingClientRect();
                        return {
                            x: (r.left + Math.min(200, r.width * 0.5)) * dpr,
                            y: (r.bottom - Math.min(40, r.height * 0.25)) * dpr,
                        };
                    }
                    return { x: 250 * dpr, y: 350 * dpr };
                }"""
            )
            if x is None:
                x = float(coords["x"])
            if y is None:
                y = float(coords["y"])
        page.evaluate(
            """async ({ paths, x, y }) => {
                await window.__TAURI_INTERNALS__.invoke('plugin:event|emit', {
                    event: 'tauri://drag-drop',
                    payload: { paths, position: { x, y } }
                });
            }""",
            {"paths": paths, "x": x, "y": y},
        )

    def dismiss_update_dialog(self) -> None:
        try:
            self.main.evaluate(
                """() => {
                    for (const btn of document.querySelectorAll('button')) {
                        if (btn.textContent && btn.textContent.trim() === 'Later' && !btn.disabled) {
                            btn.click();
                        }
                    }
                }"""
            )
        except Exception:  # noqa: BLE001
            pass

    def safe_click(self, locator) -> None:
        self.dismiss_update_dialog()
        try:
            locator.click(timeout=5000)
        except Exception:  # noqa: BLE001
            self.dismiss_update_dialog()
            self.main.wait_for_timeout(150)
            locator.click(timeout=5000)

    def click_cue_row(self, index: int = 0) -> None:
        self.safe_click(self.main.locator("[data-cue-id]").nth(index))

    def reset_workspace(self) -> None:
        self.dismiss_update_dialog()
        self.invoke(self.main, "hard_stop_all")
        self.invoke(self.main, "new_workspace")
        self.main.wait_for_function(
            "() => document.querySelectorAll('[data-cue-id]').length === 0",
            timeout=10000,
        )
        # Ensure sequential mode
        lists = self.invoke(self.main, "get_cue_lists")
        for cl in lists:
            if cl.get("mode") != "sequential":
                self.invoke(
                    self.main,
                    "set_cue_list_mode",
                    {"id": cl["id"], "mode": "sequential"},
                )
        time.sleep(0.15)
        self.dismiss_update_dialog()

    def wait_cues_loaded(
        self, expected_min: int, timeout_s: float = 25.0, require_decoded: bool = True
    ) -> list[dict]:
        deadline = time.time() + timeout_s
        last_cues: list[dict] = []
        while time.time() < deadline:
            self.dismiss_update_dialog()
            last_cues = self.invoke(self.main, "get_all_cues")
            if len(last_cues) >= expected_min and all(
                not c.get("is_loading", False)
                and (
                    not require_decoded
                    or (c.get("file_path") is not None and (c.get("duration_ms") or c.get("is_broken")))
                )
                for c in last_cues
            ):
                return last_cues
            time.sleep(0.2)
        raise AssertionError(
            f"Timed out waiting for >= {expected_min} loaded cues; state={last_cues}"
        )

    def clear_error_counters(self) -> None:
        self.page_errors.clear()
        self.console_errors.clear()

    def assert_no_runtime_errors(self) -> None:
        assert not self.page_errors, f"Uncaught pageerror(s): {self.page_errors}"
        assert not self.console_errors, f"Console error(s): {self.console_errors}"

    def close(self) -> None:
        try:
            if self.browser:
                self.browser.close()
        except Exception:  # noqa: BLE001
            pass
        try:
            if self.pw:
                self.pw.stop()
        except Exception:  # noqa: BLE001
            pass
        if self.proc is not None:
            subprocess.run(
                ["taskkill", "/F", "/T", "/PID", str(self.proc.pid)],
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
                check=False,
            )
            try:
                self.proc.wait(timeout=5)
            except Exception:  # noqa: BLE001
                pass
        for _ in range(5):
            try:
                shutil.rmtree(self.tmp_root, ignore_errors=False)
                break
            except Exception:  # noqa: BLE001
                time.sleep(0.3)
        else:
            shutil.rmtree(self.tmp_root, ignore_errors=True)


def click_custom_select_option(page: Page, trigger_button, option_substring: str) -> None:
    trigger_button.click()
    page.wait_for_timeout(120)
    # Scope strictly to the opened <Select> dropdown popup (z-index: 101)
    popup = trigger_button.locator("..").locator("div[style*='z-index: 101']")
    option = popup.locator("button[type='button']").filter(has_text=option_substring).first
    option.wait_for(state="visible", timeout=5000)
    option.click()


DEVICE_LABEL_RE = re.compile(
    r"^\s*(output\s+device|audio\s+device|audio\s+output|device)\s*:?\s*$",
    re.I,
)
CHANNEL_LABEL_RE = re.compile(
    r"^\s*(output\s+channels?|channel\s+pair|channels?)\s*:?\s*$",
    re.I,
)


def inspector_levels_panel(page: Page):
    return (
        page.locator("div")
        .filter(has=page.locator("button", has_text="Basics"))
        .filter(has=page.locator("button", has_text="Levels"))
        .filter(has=page.locator("label", has_text="Volume (dB)"))
        .last
    )


def find_inspector_interactive_field(page: Page, label_regex: re.Pattern[str]):
    """Locate an interactive control (<button>/<select>/<input>/[role=combobox])
    inside Inspector -> Levels whose <Field> label matches `label_regex`."""
    panel = inspector_levels_panel(page)
    if panel.count() == 0:
        return None
    rows = (
        panel.locator("div")
        .filter(has=page.locator("label").filter(has_text=label_regex))
        .filter(has=page.locator("button, select, input, [role='combobox']"))
    )
    if rows.count() > 0:
        ctrl = rows.last.locator("button, select, input, [role='combobox']").first
        if ctrl.is_visible():
            return ctrl
    return None


def select_distinct_option(page: Page, ctrl, choice_index: int) -> str:
    """Exercise an interactive <select>, custom <Select> <button>, or segmented
    button group on `ctrl` and return the selected label/value."""
    tag = ctrl.evaluate("el => el.tagName.toLowerCase()")
    if tag == "select":
        opts = ctrl.evaluate(
            "el => Array.from(el.options).filter(o => !o.disabled).map(o => ({v: o.value, t: o.textContent || ''}))"
        )
        assert opts, "Expected >= 1 enabled option in <select>"
        pick = opts[choice_index % len(opts)]
        ctrl.select_option(pick["v"])
        return pick["t"].strip()

    if tag == "button":
        # Custom <Select> trigger opens a sibling z-index:101 popup list
        ctrl.click()
        page.wait_for_timeout(120)
        popup = ctrl.locator("..").locator("div[style*='z-index: 101']")
        if popup.count() > 0 and popup.first.is_visible():
            btns = popup.first.locator("button[type='button']:not([disabled])")
            cnt = btns.count()
            assert cnt > 0, "Expected >= 1 enabled option in custom <Select> popup"
            target = btns.nth(choice_index % cnt)
            label = target.inner_text().strip()
            target.click()
            page.wait_for_timeout(100)
            return label
        # Otherwise click button directly (e.g. Segmented button)
        return ctrl.inner_text().strip()

    raise AssertionError(f"Unsupported interactive control tag '{tag}' for M3 routing selector")


def all_mp3_paths_20() -> list[str]:
    files = sorted(SFX_DIR.glob("*.mp3")) + sorted(AUDIO_DIR.glob("*.mp3"))
    assert len(files) >= 20, f"Expected >= 20 real MP3s, found {len(files)}"
    return [str(p) for p in files[:20]]


# ===========================================================================
# Tier 1 UI Tests (F2, F4, F5, F6)
# ===========================================================================


def t1_f2_drop_single_mp3_creates_audio_cue(s: InkueSession) -> None:
    s.reset_workspace()
    s.emit_drop(s.main, [str(MP3_HORN)])
    cues = s.wait_cues_loaded(1)
    assert len(cues) == 1, f"Expected 1 cue, got {len(cues)}"
    assert cues[0]["cue_type"] == "audio"
    assert not cues[0].get("is_broken", False), f"Cue broken: {cues[0]}"
    assert s.main.locator("[data-cue-id]").count() == 1


def t1_f2_drop_multiple_mp3s_batch_creates_cues(s: InkueSession) -> None:
    s.reset_workspace()
    batch = [str(MP3_YAKETY), str(MP3_THUNDER), str(MP3_CANTHOLD)]
    s.emit_drop(s.main, batch)
    cues = s.wait_cues_loaded(3)
    assert len(cues) == 3, f"Expected 3 batch cues, got {len(cues)}"
    for c in cues:
        assert c["cue_type"] == "audio"
        assert not c.get("is_broken", False), f"Batch cue broken: {c}"
    assert s.main.locator("[data-cue-id]").count() == 3


def t1_f2_drop_populates_duration_clears_loading(s: InkueSession) -> None:
    s.reset_workspace()
    s.emit_drop(s.main, [str(MP3_HORN), str(MP3_THUNDER)])
    cues = s.wait_cues_loaded(2)
    for c in cues:
        dur = c.get("duration_ms") or 0
        assert dur > 4000, f"Expected >4000ms duration, got {dur} in {c}"
    s.main.wait_for_timeout(200)
    rows_text = s.main.locator("[data-cue-id]").all_inner_texts()
    joined = "\n".join(rows_text)
    assert "Loading…" not in joined, f"Loading… did not clear in DOM: {joined}"
    assert "5.3s" in joined or "5.4s" in joined, f"Expected ~5.3s duration in DOM: {joined}"


def t1_f2_drop_sets_cue_name_from_filename(s: InkueSession) -> None:
    s.reset_workspace()
    s.emit_drop(s.main, [str(MP3_JEOPARDY)])
    cues = s.wait_cues_loaded(1)
    assert not cues[0].get("is_broken", False), f"Dropped cue broken: {cues[0]}"
    assert (cues[0].get("duration_ms") or 0) > 0, f"Dropped cue missing duration: {cues[0]}"
    assert "Jeopardy!" in cues[0]["name"], f"Unexpected cue name: {cues[0]['name']}"
    row_text = s.main.locator("[data-cue-id]").first.inner_text()
    assert "Jeopardy!" in row_text, f"Cue name missing in DOM row: {row_text}"


def t1_f2_drop_onto_cart_view_creates_tile(s: InkueSession) -> None:
    s.reset_workspace()
    lists = s.invoke(s.main, "get_cue_lists")
    try:
        s.invoke(s.main, "set_cue_list_mode", {"id": lists[0]["id"], "mode": "cart"})
        s.main.wait_for_selector("text=Drag cues from the toolbar to add them here.", timeout=8000)
        s.emit_drop(s.main, [str(MP3_HORN)])
        cues = s.wait_cues_loaded(1)
        assert len(cues) == 1
        assert not cues[0].get("is_broken", False), f"Cart cue broken: {cues[0]}"
        assert (cues[0].get("duration_ms") or 0) > 0, f"Cart cue missing duration: {cues[0]}"
        assert s.main.locator("[data-cue-id]").count() == 1
    finally:
        # Restore sequential mode cleanly for subsequent tests
        s.invoke(s.main, "set_cue_list_mode", {"id": lists[0]["id"], "mode": "sequential"})
        s.main.wait_for_timeout(200)


def t1_f4_ui_per_cue_device_selection_exposed(s: InkueSession) -> None:
    s.reset_workspace()
    s.emit_drop(s.main, [str(MP3_HORN)])
    s.wait_cues_loaded(1)
    s.click_cue_row(0)
    s.main.locator("button:has-text('Levels')").first.click()
    s.main.wait_for_timeout(150)

    # Requirement R3 / Acceptance §UI #2: per-cue controls MUST expose direct interactive output device selection
    # inside Inspector -> Levels (not solely a 2-hop 'Output Patch' indirection).
    device_ctrl = find_inspector_interactive_field(s.main, DEVICE_LABEL_RE)
    if device_ctrl is None:
        raise AssertionError(
            "Per-cue Output Device interactive selector is NOT directly exposed in Inspector -> Levels "
            "(only 2-hop 'Output Patch' indirection exists; M3 direct per-cue device UI required)."
        )


def t1_f5_ui_per_cue_channel_selection_exposed(s: InkueSession) -> None:
    s.reset_workspace()
    s.emit_drop(s.main, [str(MP3_HORN)])
    s.wait_cues_loaded(1)
    s.click_cue_row(0)
    s.main.locator("button:has-text('Levels')").first.click()
    s.main.wait_for_timeout(150)

    # Verify LevelMatrixGrid works AND check for direct interactive per-cue output channel selector
    use_matrix_btn = s.main.locator("button:has-text('Use a matrix')")
    assert use_matrix_btn.count() > 0, "Expected 'Use a matrix' toggle in LevelsTab"
    use_matrix_btn.click()
    s.main.wait_for_selector("table input", timeout=5000)
    assert s.main.locator("table input").count() >= 4

    ch_ctrl = find_inspector_interactive_field(s.main, CHANNEL_LABEL_RE)
    if ch_ctrl is None:
        raise AssertionError(
            "Direct interactive per-cue Output Channel selector is NOT exposed in Inspector -> Levels "
            "(only 2-hop Output Patch channels in Preferences; M3 direct per-cue channel UI required)."
        )


def t1_f6_ui_concurrent_go_multiple_running_cues(s: InkueSession) -> None:
    s.reset_workspace()
    s.emit_drop(s.main, [str(MP3_YAKETY), str(MP3_NFL), str(MP3_JEOPARDY)])
    s.wait_cues_loaded(3)

    # Focus cue list container and trigger 3 cues respecting 500ms double_go_protection_ms
    s.safe_click(s.main.locator("[tabindex='0']").first)
    for i in range(3):
        s.main.keyboard.press("Space")
        if i < 2:
            time.sleep(0.65)

    s.main.wait_for_function(
        "() => document.body.innerText.split('RUNNING').length - 1 >= 3",
        timeout=8000,
    )
    running_badges = s.main.locator("text=RUNNING").count()
    assert running_badges >= 3, f"Expected >= 3 concurrent RUNNING rows, got {running_badges}"

    s.main.keyboard.press("Escape")
    s.main.wait_for_function(
        "() => document.body.innerText.split('RUNNING').length - 1 === 0",
        timeout=8000,
    )


def t1_f6_ui_responsive_during_concurrent_playback(s: InkueSession) -> None:
    s.reset_workspace()
    s.emit_drop(s.main, [str(MP3_YAKETY), str(MP3_THUNDER), str(MP3_CANTHOLD)])
    cues = s.wait_cues_loaded(3)
    for c in cues:
        s.invoke(s.main, "go_cue", {"cueId": c["id"]})

    s.main.wait_for_function(
        "() => document.body.innerText.split('RUNNING').length - 1 >= 3",
        timeout=8000,
    )

    t0 = time.perf_counter()
    s.click_cue_row(0)
    s.main.locator("button:has-text('Levels')").first.click()
    s.main.locator("button:has-text('Basics')").first.click()
    _ = s.invoke(s.main, "get_all_cues")
    elapsed_ms = (time.perf_counter() - t0) * 1000.0

    s.invoke(s.main, "hard_stop_all")
    assert elapsed_ms < 500.0, f"UI/IPC latency too slow during concurrent playback: {elapsed_ms:.1f}ms"


# ===========================================================================
# Tier 2 UI Tests (F2, F4, F5, F6)
# ===========================================================================


def t2_f2_non_media_txt_png_drop_surfaces_feedback(s: InkueSession) -> None:
    s.reset_workspace()
    txt = s.temp_fixtures / "readme.txt"
    pdf = s.temp_fixtures / "cue_sheet.pdf"
    txt.write_text("not an audio file", encoding="utf-8")
    pdf.write_bytes(b"%PDF-1.4\n%non-media")

    s.emit_drop(s.main, [str(txt), str(pdf)])

    feedback_js = """() => {
        const text = document.body.innerText;
        const cleaned = text.replace('No cues. Press Ctrl+N or drag an audio file here.', '');
        return /(ignored|unrecognized|no media|cannot import|not an audio|rejected|unsupported|not supported|invalid|skipped|no supported|failed to|non-media|cannot drop)/i.test(cleaned);
    }"""
    notice_seen = False
    try:
        s.main.wait_for_function(feedback_js, timeout=2000)
        notice_seen = True
    except Exception:  # noqa: BLE001
        notice_seen = bool(s.main.evaluate(feedback_js))

    cues = s.invoke(s.main, "get_all_cues")
    assert len(cues) == 0, f"Non-media drop should create 0 cues, created {len(cues)}"
    assert notice_seen, (
        "Dropping non-media files (.txt/.pdf) produced ZERO visible UI feedback (silent drop; M2 feature #8 required)."
    )


def t2_f2_hidpi_drop_coordinates_hit_target_row(s: InkueSession) -> None:
    s.reset_workspace()
    s.emit_drop(s.main, [str(MP3_YAKETY), str(MP3_NFL), str(MP3_JEOPARDY)])
    s.wait_cues_loaded(3)

    # Measure row 1 (second row) bounding rect & host devicePixelRatio
    metrics = s.main.evaluate(
        """() => {
            const row1 = document.querySelector('[data-cue-index="1"]');
            const r = row1.getBoundingClientRect();
            return {
                dpr: window.devicePixelRatio || 1,
                x: r.left + 80,
                y_insert_top: r.top + 3
            };
        }"""
    )
    dpr = float(metrics["dpr"])
    assert dpr > 1.0, (
        f"t2_f2_hidpi_drop_coordinates_hit_target_row requires HiDPI scaling (dpr > 1.0), got dpr={dpr}"
    )
    phys_x = metrics["x"] * dpr
    phys_y = metrics["y_insert_top"] * dpr

    s.emit_drop(s.main, [str(MP3_HORN)], x=phys_x, y=phys_y)
    cues = s.wait_cues_loaded(4)
    names = [c["name"] for c in cues]
    assert "Losing Horn" in names[1], (
        f"CueListView HiDPI drop (dpr={dpr}) targeting row 1 top edge (phys_y={phys_y:.1f}) "
        f"inserted at wrong position! Actual order: {names} (M2 HiDPI coordinate fix required)."
    )

    # Also verify CartView HiDPI drop coordinate handling
    s.reset_workspace()
    lists = s.invoke(s.main, "get_cue_lists")
    try:
        s.invoke(s.main, "set_cue_list_mode", {"id": lists[0]["id"], "mode": "cart"})
        s.main.wait_for_selector("text=Drag cues from the toolbar to add them here.", timeout=8000)
        s.emit_drop(s.main, [str(MP3_YAKETY), str(MP3_NFL), str(MP3_JEOPARDY)])
        s.wait_cues_loaded(3)
        cart_metrics = s.main.evaluate(
            """() => {
                const tiles = document.querySelectorAll('[data-cue-id]');
                const r = tiles[1].getBoundingClientRect();
                const dpr = window.devicePixelRatio || 1;
                return { x: (r.left + 10) * dpr, y: (r.top + r.height / 2) * dpr };
            }"""
        )
        s.emit_drop(s.main, [str(MP3_HORN)], x=cart_metrics["x"], y=cart_metrics["y"])
        cart_cues = s.wait_cues_loaded(4)
        cart_names = [c["name"] for c in cart_cues]
        assert "Losing Horn" in cart_names[1], (
            f"CartView HiDPI drop (dpr={dpr}) targeting tile 1 left half inserted at wrong position! "
            f"Actual order: {cart_names} (M2 CartView HiDPI coordinate fix required)."
        )
    finally:
        s.invoke(s.main, "set_cue_list_mode", {"id": lists[0]["id"], "mode": "sequential"})
        s.main.wait_for_timeout(200)


def t2_f2_bulk_drop_20_real_mp3s_bounded_decode(s: InkueSession) -> None:
    s.reset_workspace()
    paths = all_mp3_paths_20()
    t0 = time.perf_counter()
    s.emit_drop(s.main, paths)
    cues = s.wait_cues_loaded(20, timeout_s=45.0)
    elapsed = time.perf_counter() - t0
    assert len(cues) == 20, f"Expected 20 cues, got {len(cues)}"
    broken = [c["name"] for c in cues if c.get("is_broken") or not c.get("duration_ms")]
    assert not broken, f"Bulk drop had broken/undecoded cues: {broken}"
    assert elapsed < 45.0


def t2_f2_duplicate_filename_and_re_drop_to_existing_cue(s: InkueSession) -> None:
    s.reset_workspace()
    s.emit_drop(s.main, [str(MP3_HORN)])
    s.wait_cues_loaded(1)
    # Drop same file below existing rows -> creates second cue
    s.emit_drop(s.main, [str(MP3_HORN)])
    cues = s.wait_cues_loaded(2)
    assert len(cues) == 2

    # Add an empty Audio cue and drop MP3 into its middle
    s.safe_click(s.main.locator("button[title*='Add Audio Cue']"))
    s.wait_cues_loaded(3, require_decoded=False)
    coords = s.main.evaluate(
        """() => {
            const rows = document.querySelectorAll('[data-cue-id]');
            const r = rows[2].getBoundingClientRect();
            const dpr = window.devicePixelRatio || 1;
            return { x: (r.left + 80) * dpr, y: (r.top + r.height / 2) * dpr };
        }"""
    )
    s.emit_drop(s.main, [str(MP3_YAKETY)], x=coords["x"], y=coords["y"])
    s.main.wait_for_timeout(1200)
    cues_after = s.wait_cues_loaded(3, timeout_s=10.0, require_decoded=False)
    assert cues_after[2].get("file_path"), (
        f"Re-drop onto middle of existing empty Audio cue (index 2) missed target row "
        f"(total cues={len(cues_after)}, cue[2]={cues_after[2]}; M2 HiDPI drop coordinates required)."
    )


def t2_f2_unicode_path_drag_drop_ui_renders_duration(s: InkueSession) -> None:
    s.reset_workspace()
    s.emit_drop(s.main, [str(MP3_MOTLEY)])
    cues = s.wait_cues_loaded(1)
    assert "Mötley Crüe" in cues[0]["name"]
    row_text = s.main.locator("[data-cue-id]").first.inner_text()
    assert "Mötley Crüe" in row_text
    assert "282." in row_text, f"Expected ~282.5s duration in DOM, got: {row_text}"


def t2_f4_stale_patch_refresh_in_open_inspector_ui(s: InkueSession) -> None:
    s.reset_workspace()
    s.emit_drop(s.main, [str(MP3_HORN)])
    s.wait_cues_loaded(1)
    s.click_cue_row(0)
    s.main.locator("button:has-text('Levels')").first.click()
    s.main.wait_for_timeout(150)

    # While Inspector -> Levels remains open & mounted, add a new OutputPatch
    devs = s.invoke(s.main, "list_output_devices")
    dev_id = devs[0]["id"] if devs else ""
    s.invoke(
        s.main,
        "set_output_patch",
        {"patchId": None, "name": "LiveNewPatch", "deviceId": dev_id, "channels": [0, 1]},
    )
    s.main.wait_for_timeout(400)

    # Open Output Patch Select inside the ALREADY-OPEN LevelsTab without reselecting cue
    patch_btn = s.main.locator("button:has-text('Default patch')").first
    patch_btn.click()
    s.main.wait_for_timeout(150)
    popup = patch_btn.locator("..").locator("div[style*='z-index: 101']")
    has_new_patch = popup.locator("button:has-text('LiveNewPatch')").count() > 0
    # Close <Select> cleanly by clicking its fixed inset-0 backdrop (NOT Escape, which triggers stopAll)
    s.main.mouse.click(10, 10)
    s.main.wait_for_timeout(100)
    assert has_new_patch, (
        "Open Inspector -> Levels Output Patch dropdown is stale and did not refresh "
        "when a new OutputPatch was created (M3 stale patch refresh fix required)."
    )


def t2_f5_15_cues_distinct_channel_mappings_simultaneous_ui(s: InkueSession) -> None:
    s.reset_workspace()
    devs = s.invoke(s.main, "list_output_devices")
    assert devs, "Expected at least 1 output device"
    patch_ids = []
    for i in range(4):
        dev = devs[i % len(devs)]
        chs = [0, 1] if dev["channels"] < 8 else [(i % 4) * 2, (i % 4) * 2 + 1]
        pid = s.invoke(
            s.main,
            "set_output_patch",
            {"patchId": None, "name": f"Route-{i}", "deviceId": dev["id"], "channels": chs},
        )
        patch_ids.append(pid)

    paths = all_mp3_paths_20()[:15]
    s.emit_drop(s.main, paths)
    cues = s.wait_cues_loaded(15, timeout_s=45.0)
    edits = []
    for idx, c in enumerate(cues):
        edits.append(
            {
                "cue_id": c["id"],
                "properties": {
                    "output_patch_id": patch_ids[idx % len(patch_ids)],
                    "level_matrix": [[0.0 if idx % 2 == 0 else -6.0, -60.0], [-60.0, 0.0]],
                },
            }
        )
    s.invoke(s.main, "update_cues", {"edits": edits})

    save_path = str(s.shows_dir / "fifteen_routes.inkue")
    s.invoke(s.main, "save_workspace", {"path": save_path})
    s.invoke(s.main, "new_workspace")
    s.invoke(s.main, "load_workspace", {"path": save_path})
    reloaded = s.wait_cues_loaded(15, timeout_s=45.0)
    for idx, c in enumerate(reloaded):
        full = s.invoke(s.main, "get_cue", {"cueId": c["id"]})
        assert full["output_patch_id"] == patch_ids[idx % len(patch_ids)]
        assert full["level_matrix"] is not None


def t2_f6_ui_12_cues_rapid_concurrent_trigger_no_freeze(s: InkueSession) -> None:
    s.reset_workspace()
    paths = all_mp3_paths_20()[:12]
    s.emit_drop(s.main, paths)
    cues = s.wait_cues_loaded(12, timeout_s=40.0)

    t0 = time.perf_counter()
    for c in cues:
        s.invoke(s.main, "go_cue", {"cueId": c["id"]})
    trigger_ms = (time.perf_counter() - t0) * 1000.0

    s.main.wait_for_function(
        "() => document.body.innerText.split('RUNNING').length - 1 >= 10",
        timeout=10000,
    )
    active_count = s.main.locator("text=RUNNING").count()
    s.invoke(s.main, "hard_stop_all")
    s.main.wait_for_function(
        "() => document.body.innerText.split('RUNNING').length - 1 === 0",
        timeout=8000,
    )
    assert active_count >= 10, f"Expected >= 10 concurrent RUNNING cues, got {active_count}"
    assert trigger_ms < 3000.0, f"Triggering 12 cues took too long: {trigger_ms:.1f}ms"


# ===========================================================================
# Tier 3 Full Chain & Tier 4 Independent Judge Rubric (S5)
# ===========================================================================


def t3_p10_live_ui_full_chain_drop_route_play_save_reload_stop(s: InkueSession) -> None:
    s.reset_workspace()
    devs = s.invoke(s.main, "list_output_devices")
    p1 = s.invoke(
        s.main,
        "set_output_patch",
        {"patchId": None, "name": "Chain-A", "deviceId": devs[0]["id"], "channels": [0, 1]},
    )
    dev2 = devs[1] if len(devs) > 1 else devs[0]
    p2 = s.invoke(
        s.main,
        "set_output_patch",
        {
            "patchId": None,
            "name": "Chain-B",
            "deviceId": dev2["id"],
            "channels": [2, 3] if dev2["channels"] >= 4 else [0, 1],
        },
    )

    s.emit_drop(s.main, [str(MP3_YAKETY), str(MP3_NFL), str(MP3_JEOPARDY)])
    cues = s.wait_cues_loaded(3)
    s.invoke(
        s.main,
        "update_cues",
        {
            "edits": [
                {"cue_id": cues[0]["id"], "properties": {"output_patch_id": p1}},
                {"cue_id": cues[1]["id"], "properties": {"output_patch_id": p2}},
                {"cue_id": cues[2]["id"], "properties": {"output_patch_id": p1}},
            ]
        },
    )

    save_path = str(s.shows_dir / "full_chain.inkue")
    s.invoke(s.main, "save_workspace", {"path": save_path})
    s.invoke(s.main, "new_workspace")
    s.invoke(s.main, "load_workspace", {"path": save_path})
    reloaded = s.wait_cues_loaded(3)

    for c in reloaded:
        s.invoke(s.main, "go_cue", {"cueId": c["id"]})
    s.main.wait_for_function(
        "() => document.body.innerText.split('RUNNING').length - 1 >= 3",
        timeout=8000,
    )
    s.main.keyboard.press("Escape")
    s.main.wait_for_function(
        "() => document.body.innerText.split('RUNNING').length - 1 === 0",
        timeout=8000,
    )


def t4_s5_independent_judge_rubric(s: InkueSession) -> None:
    """
    Explicit Independent Judge Rubric verification across all 3 acceptance pillars:
    1. Dragging and dropping MP3s (including 2MB APIC, 48kHz, APEv2, Unicode) adds playable cues.
    2. Across >=3 cues, per-cue controls expose interactive output device & output channel
       selection, accept distinct assignments, and retain them across save/reload.
    3. Triggering >=3 cues concurrently shows RUNNING>=3, live timer clock progression,
       Pause->Resume, UI responsiveness (<500ms, zero console/pageerror), and Escape Stop All.
    """
    s.reset_workspace()

    # Pillar 1: Drop 6 diverse real MP3s
    pillar1_mp3s = [
        str(MP3_HORN),
        str(MP3_CANTHOLD),
        str(MP3_THUNDER),
        str(MP3_SEVEN_NATION),
        str(MP3_MOTLEY),
        str(MP3_YAKETY),
    ]
    s.emit_drop(s.main, pillar1_mp3s)
    cues = s.wait_cues_loaded(6, timeout_s=35.0)
    assert len(cues) == 6
    assert all(
        c["cue_type"] == "audio" and not c.get("is_broken") and (c.get("duration_ms") or 0) > 0
        for c in cues
    )

    # Pillar 2: Interactive per-cue device & channel selection across >= 3 cues + save/reload retention
    assigned_labels: list[tuple[str, str]] = []
    before_routing: list[tuple[Optional[str], object]] = []
    for cue_idx in range(3):
        s.click_cue_row(cue_idx)
        s.main.locator("button:has-text('Levels')").first.click()
        s.main.wait_for_timeout(150)

        device_ctrl = find_inspector_interactive_field(s.main, DEVICE_LABEL_RE)
        channel_ctrl = find_inspector_interactive_field(s.main, CHANNEL_LABEL_RE)
        if device_ctrl is None or channel_ctrl is None:
            raise AssertionError(
                f"Judge Rubric Pillar 2 FAILED on cue {cue_idx}: interactive per-cue "
                f"device={device_ctrl is not None}, channel={channel_ctrl is not None} "
                f"controls not both exposed in Inspector -> Levels (M3 pending)."
            )

        dev_choice = select_distinct_option(s.main, device_ctrl, cue_idx + 1)
        ch_choice = select_distinct_option(s.main, channel_ctrl, cue_idx + 1)
        assigned_labels.append((dev_choice, ch_choice))
        full = s.invoke(s.main, "get_cue", {"cueId": cues[cue_idx]["id"]})
        before_routing.append((full.get("output_patch_id"), full.get("level_matrix")))

    save_path = str(s.shows_dir / "judge_rubric.inkue")
    s.invoke(s.main, "save_workspace", {"path": save_path})
    s.invoke(s.main, "new_workspace")
    s.invoke(s.main, "load_workspace", {"path": save_path})
    reloaded = s.wait_cues_loaded(6, timeout_s=35.0)
    for cue_idx in range(3):
        full_after = s.invoke(s.main, "get_cue", {"cueId": reloaded[cue_idx]["id"]})
        assert (full_after.get("output_patch_id"), full_after.get("level_matrix")) == before_routing[cue_idx], (
            f"Cue {cue_idx} routing did not persist across save/reload: "
            f"before={before_routing[cue_idx]} after={(full_after.get('output_patch_id'), full_after.get('level_matrix'))}"
        )
        s.click_cue_row(cue_idx)
        s.main.locator("button:has-text('Levels')").first.click()
        s.main.wait_for_timeout(120)
        dev_ctrl = find_inspector_interactive_field(s.main, DEVICE_LABEL_RE)
        ch_ctrl = find_inspector_interactive_field(s.main, CHANNEL_LABEL_RE)
        assert dev_ctrl is not None and ch_ctrl is not None

    # Pillar 3: Concurrent playback of >=3 cues, live clock progression, Pause->Resume, <500ms UI, Escape stop
    for c in reloaded[:3]:
        s.invoke(s.main, "go_cue", {"cueId": c["id"]})
    s.main.wait_for_function(
        "() => document.body.innerText.split('RUNNING').length - 1 >= 3",
        timeout=8000,
    )

    # Verify live timer clock progression in Active Cues panel
    read_clocks_js = """() => {
        const spans = Array.from(document.querySelectorAll('span'));
        return spans
            .filter(el => el.style && el.style.fontFamily && el.style.fontFamily.includes('monospace') && /^\\+?\\d+:\\d{2}$/.test(el.textContent.trim()))
            .map(el => el.textContent.trim());
    }"""
    clocks_t0 = s.main.evaluate(read_clocks_js)
    time.sleep(1.25)
    clocks_t1 = s.main.evaluate(read_clocks_js)
    assert clocks_t0 and clocks_t1 and clocks_t0 != clocks_t1, (
        f"Expected live timer clocks to advance during concurrent playback: t0={clocks_t0} t1={clocks_t1}"
    )

    # Verify Pause -> Resume via UI shortcut on cue 0
    s.click_cue_row(0)
    s.main.keyboard.press("p")
    s.main.wait_for_function(
        "() => document.body.innerText.includes('PAUSED')",
        timeout=5000,
    )
    s.main.keyboard.press("]")
    s.main.wait_for_function(
        "() => !document.body.innerText.includes('PAUSED') && (document.body.innerText.split('RUNNING').length - 1 >= 3)",
        timeout=5000,
    )

    t0 = time.perf_counter()
    s.main.locator("button:has-text('Basics')").first.click()
    s.main.locator("button:has-text('Levels')").first.click()
    ui_ms = (time.perf_counter() - t0) * 1000.0
    s.main.keyboard.press("Escape")
    s.main.wait_for_function(
        "() => document.body.innerText.split('RUNNING').length - 1 === 0 && !document.body.innerText.includes('PAUSED')",
        timeout=8000,
    )
    assert ui_ms < 500.0, f"Judge Rubric Pillar 3 UI freeze: {ui_ms:.1f}ms"


def t4_s6_waveform_trim_loop_playhead_and_countdown_ui(s: InkueSession) -> None:
    """
    Verify functional waveform playback tools in the live packaged UI:
    - Setting Start time and Stop time updates overall play length and cue row duration.
    - Clicking along the waveform in Standby sets a custom playhead start position
      and adjusts the play length & remaining countdown.
    - Loop function loops strictly between Start and Stop (never wrapping below Start)
      while the playhead moves along the waveform and countdown decrements.
    """
    s.reset_workspace()
    s.emit_drop(s.main, [str(MP3_HORN)])
    cues = s.wait_cues_loaded(1)
    cue_id = cues[0]["id"]
    orig_dur = cues[0]["duration_ms"]
    assert orig_dur and orig_dur > 4500, f"Expected >4500ms Horn duration, got {orig_dur}"

    # Open Inspector -> Time tab
    s.click_cue_row(0)
    s.main.locator("button:has-text('Time')").first.click()
    s.main.wait_for_selector("canvas", timeout=5000)
    s.main.wait_for_timeout(250)

    # Set Trim Start = 1000ms, Trim Stop = 2600ms (trimmed clip = 1600ms)
    s.invoke(
        s.main,
        "update_cue",
        {
            "cueId": cue_id,
            "properties": {
                "start_time_ms": 1000,
                "end_time_ms": 2600,
                "loop_count": 0,
            },
        },
    )
    s.main.wait_for_timeout(200)
    after_trim = s.invoke(s.main, "get_all_cues")[0]
    assert after_trim["duration_ms"] == 1600, f"Expected trimmed duration 1600ms, got {after_trim}"
    assert after_trim["clip_duration_ms"] == 1600, f"Expected clip_duration_ms 1600ms, got {after_trim}"
    row_text = s.main.locator("[data-cue-id]").first.inner_text()
    assert "1.6s" in row_text, f"Expected trimmed '1.6s' in cue row, got: {row_text}"

    # Click in the middle of the trimmed waveform region in Standby to set a custom playhead start
    canvas = s.main.locator("canvas").first
    box = canvas.bounding_box()
    assert box is not None
    # 1800ms is roughly at 1800 / orig_dur across the waveform width
    target_ratio = 1800.0 / float(orig_dur)
    s.main.mouse.click(box["x"] + box["width"] * target_ratio, box["y"] + box["height"] * 0.5)
    s.main.wait_for_timeout(200)

    full_cue = s.invoke(s.main, "get_cue", {"cueId": cue_id})
    ph_ms = full_cue.get("playhead_time_ms")
    assert ph_ms is not None and 1400 <= ph_ms <= 2200, (
        f"Expected clicking waveform in Standby to set playhead_time_ms near 1800ms, got {ph_ms}"
    )
    after_ph_summary = s.invoke(s.main, "get_all_cues")[0]
    assert after_ph_summary["duration_ms"] == 2600 - ph_ms, (
        f"Expected duration_ms to adjust for custom playhead start ({2600 - ph_ms}ms), got {after_ph_summary['duration_ms']}"
    )

    # Reset playhead to start, enable 1 loop (2 passes of 800ms = 1600ms total between 1000ms..1800ms)
    s.invoke(
        s.main,
        "update_cue",
        {
            "cueId": cue_id,
            "properties": {
                "start_time_ms": 1000,
                "end_time_ms": 1800,
                "playhead_time_ms": None,
                "loop_count": 1,
            },
        },
    )
    s.main.wait_for_timeout(150)
    loop_summary = s.invoke(s.main, "get_all_cues")[0]
    assert loop_summary["clip_duration_ms"] == 800
    assert loop_summary["duration_ms"] == 1600

    # Trigger GO and sample the live playhead across the loop boundary (>900ms into playback)
    s.invoke(s.main, "go_cue", {"cueId": cue_id})
    time.sleep(0.25)
    # Read playhead text (⌚ X.XXs · -Y.YYs) while running
    body_t0 = s.main.evaluate("() => document.body.innerText")
    time.sleep(0.75)  # Now ~1.0s elapsed: in pass #2 (loop wrapped back to 1.00s..1.80s, NOT 0.00s!)
    body_t1 = s.main.evaluate("() => document.body.innerText")

    import re as _re
    m0 = _re.search(r"⌚\s*(\d+\.\d+)s\s*·\s*-(\d+\.\d+)s", body_t0)
    m1 = _re.search(r"⌚\s*(\d+\.\d+)s\s*·\s*-(\d+\.\d+)s", body_t1)
    assert m0 and m1, f"Expected live playhead & countdown display '⌚ X.XXs · -Y.YYs', got m0={m0}, m1={m1}"
    ph0, rem0 = float(m0.group(1)), float(m0.group(2))
    ph1, rem1 = float(m1.group(1)), float(m1.group(2))
    assert 0.95 <= ph0 <= 1.85 and 0.95 <= ph1 <= 1.85, (
        f"Playhead escaped trimmed loop region [1.00s, 1.80s]: ph0={ph0}s, ph1={ph1}s"
    )
    assert rem1 < rem0, f"Expected remaining countdown to decrement: rem0={rem0}s -> rem1={rem1}s"

    s.invoke(s.main, "hard_stop_all")
    s.main.wait_for_function(
        "() => document.body.innerText.split('RUNNING').length - 1 === 0",
        timeout=5000,
    )


ALL_UI_TESTS: list[tuple[str, Callable[[InkueSession], None]]] = [
    ("t1_f2_drop_single_mp3_creates_audio_cue", t1_f2_drop_single_mp3_creates_audio_cue),
    ("t1_f2_drop_multiple_mp3s_batch_creates_cues", t1_f2_drop_multiple_mp3s_batch_creates_cues),
    ("t1_f2_drop_populates_duration_clears_loading", t1_f2_drop_populates_duration_clears_loading),
    ("t1_f2_drop_sets_cue_name_from_filename", t1_f2_drop_sets_cue_name_from_filename),
    ("t1_f2_drop_onto_cart_view_creates_tile", t1_f2_drop_onto_cart_view_creates_tile),
    ("t1_f4_ui_per_cue_device_selection_exposed", t1_f4_ui_per_cue_device_selection_exposed),
    ("t1_f5_ui_per_cue_channel_selection_exposed", t1_f5_ui_per_cue_channel_selection_exposed),
    ("t1_f6_ui_concurrent_go_multiple_running_cues", t1_f6_ui_concurrent_go_multiple_running_cues),
    ("t1_f6_ui_responsive_during_concurrent_playback", t1_f6_ui_responsive_during_concurrent_playback),
    ("t2_f2_non_media_txt_png_drop_surfaces_feedback", t2_f2_non_media_txt_png_drop_surfaces_feedback),
    ("t2_f2_hidpi_drop_coordinates_hit_target_row", t2_f2_hidpi_drop_coordinates_hit_target_row),
    ("t2_f2_bulk_drop_20_real_mp3s_bounded_decode", t2_f2_bulk_drop_20_real_mp3s_bounded_decode),
    ("t2_f2_duplicate_filename_and_re_drop_to_existing_cue", t2_f2_duplicate_filename_and_re_drop_to_existing_cue),
    ("t2_f2_unicode_path_drag_drop_ui_renders_duration", t2_f2_unicode_path_drag_drop_ui_renders_duration),
    ("t2_f4_stale_patch_refresh_in_open_inspector_ui", t2_f4_stale_patch_refresh_in_open_inspector_ui),
    ("t2_f5_15_cues_distinct_channel_mappings_simultaneous_ui", t2_f5_15_cues_distinct_channel_mappings_simultaneous_ui),
    ("t2_f6_ui_12_cues_rapid_concurrent_trigger_no_freeze", t2_f6_ui_12_cues_rapid_concurrent_trigger_no_freeze),
    ("t3_p10_live_ui_full_chain_drop_route_play_save_reload_stop", t3_p10_live_ui_full_chain_drop_route_play_save_reload_stop),
    ("t4_s5_independent_judge_rubric", t4_s5_independent_judge_rubric),
    ("t4_s6_waveform_trim_loop_playhead_and_countdown_ui", t4_s6_waveform_trim_loop_playhead_and_countdown_ui),
]


def main() -> int:
    parser = argparse.ArgumentParser(description="Inkue Windows UI E2E Runner")
    parser.add_argument("--exe", default=None, help="Path to inkue.exe")
    parser.add_argument(
        "--require-packaged",
        action="store_true",
        help="Fail if release/packaged exe is absent",
    )
    parser.add_argument("--filter", default=None, help="Substring filter for UI tests")
    args = parser.parse_args()

    exe_path = resolve_exe(args.exe, args.require_packaged)
    tests = [
        (name, fn)
        for name, fn in ALL_UI_TESTS
        if not args.filter or args.filter in name
    ]
    print(f"[UI E2E] Using executable: {exe_path}")
    print(f"[UI E2E] Running {len(tests)} UI tests via WebView2 CDP...")

    session = InkueSession(exe_path)
    passed = 0
    failed = 0
    try:
        session.start()
        for name, fn in tests:
            session.clear_error_counters()
            try:
                fn(session)
                session.assert_no_runtime_errors()
                print(f"  [PASS] {name}")
                passed += 1
            except Exception as exc:  # noqa: BLE001
                print(f"  [FAIL] {name}: {exc}")
                traceback.print_exc(limit=2)
                failed += 1
    finally:
        session.close()

    print(f"[UI E2E] Summary: {passed} passed, {failed} failed (total {passed + failed})")
    return 0 if failed == 0 else 1


if __name__ == "__main__":
    sys.exit(main())
