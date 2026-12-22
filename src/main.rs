//! Karaoke line in the free space of the taskbar or over the whole primary screen.
//! Stdin rows: `font size \t max width, 0 for all free space \t 1 for full screen \t ms since line start \t ms,char ms,char ... \t text \t translation [\t archive payload]`.
//! An empty row hides it, EOF exits.
//! Stdout: `toggle` when the user clicks the text, clicks the cross or presses Esc on the full screen.
#![windows_subsystem = "windows"]

use std::cell::RefCell;
use std::io::{BufRead, Write};
use std::mem::{size_of, zeroed};
use std::path::Path;
use std::ptr::{null, null_mut};
use std::sync::Mutex;
use std::time::Instant;
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::Graphics::GdiPlus::{
    GdipBitmapGetPixel, GdipCreateBitmapFromFile, GdipDisposeImage, GdipGetImageHeight,
    GdipGetImageWidth, GdiplusStartup, GdiplusStartupInput, GpBitmap,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Registry::*;
use windows_sys::Win32::UI::HiDpi::*;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::*;
use windows_sys::Win32::UI::WindowsAndMessaging::*;
use windows_sys::core::w;

const WM_TEXT: u32 = WM_APP;
const PLACE_TIMER: usize = 1;
const FRAME_TIMER: usize = 2;
static FONT: &[u8] = include_bytes!("../assets/FiraSansCondensed-Medium.ttf");
const STYLE: u32 = WS_EX_LAYERED | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE;
const ESC_HOTKEY: i32 = 1;
const CROSS_SIZE: i32 = 72;
const MIN_FONT: i32 = 10;
const NATIVE_WIDTH: i32 = 360;
/// Opacity of the part that is not sung yet (Simple mode).
const UNSUNG: f32 = 0.45;
/// Opacity of the full screen background, 0-255 (Simple mode).
const BACKDROP: u32 = 215;

// ArchiveTune (LyricsV2 / LyricsEnhanced / LyricsScreen) visual constants.
const AT_UNSUNG: f32 = 0.35;
const AT_TRANS_SCALE: f32 = 0.56;
const AT_TRANS_ALPHA: f32 = 0.60;
const AT_TRANS_GAP: f32 = 0.20;
const AT_INACTIVE_SCALE: f32 = 0.95;
const AT_GLOW_ALPHA: f32 = 0.45;
const AT_BACKDROP: u32 = 232;
const AT_SCROLL_MS: f32 = 560.0;
const AT_STAGGER_MS: f32 = 32.0;
const AT_ALPHA_IN_MS: f32 = 330.0;
const AT_ALPHA_OUT_MS: f32 = 500.0;
const AT_BLUR_TRANS_MS: f32 = 300.0;
const AT_LIFT_SETTLE_MS: f32 = 340.0;
const AT_FALLBACK_BG: [[u8; 3]; 3] = [[0x20, 0x20, 0x20], [0x14, 0x14, 0x14], [0x05, 0x05, 0x05]];

fn dist_alpha(dist: i32) -> f32 {
    match dist {
        0 => 1.0,
        1 => 0.52,
        2 => 0.30,
        3 => 0.18,
        4 => 0.10,
        _ => 0.0,
    }
}

static ROW: Mutex<String> = Mutex::new(String::new());
thread_local! {
    static STATE: RefCell<State> = const {
        RefCell::new(State {
            line: None,
            canvas: None,
            cross: None,
            cross_hwnd: null_mut(),
            cover_cache: None,
            last_slot: None,
        })
    };
}

struct State {
    line: Option<Line>,
    canvas: Option<Canvas>,
    /// The close button of the full screen, a window of its own because the text lets clicks through.
    cross: Option<Canvas>,
    cross_hwnd: HWND,
    cover_cache: Option<(String, [[u8; 3]; 3])>,
    /// Last ArchiveTune fullscreen slot: (song_seq, slot, active_entry_step_height).
    last_slot: Option<(u32, i32, i32)>,
}

struct ArchiveEntry {
    rel: i32,
    text: Vec<u16>,
    translation: Vec<u16>,
}

struct ArchiveData {
    cover: String,
    solo_ms: u32,
    song_seq: u32,
    slot: i32,
    entries: Vec<ArchiveEntry>,
}

struct Line {
    size: i32,
    max_width: i32,
    screen: bool,
    started: Instant,
    offset_ms: f32,
    points: Vec<(f32, f32)>,
    text: Vec<u16>,
    translation: Vec<u16>,
    archive: Option<ArchiveData>,
}

impl Line {
    fn parse(row: &str) -> Option<Line> {
        let mut parts = row.splitn(8, '\t');
        let size = parts.next()?.parse().ok()?;
        let max_width = parts.next()?.parse().ok()?;
        let screen = parts.next()? == "1";
        let offset_ms = parts.next()?.parse().ok()?;
        let points = parts.next()?.split(' ').filter_map(|p| {
            let (ms, index) = p.split_once(',')?;
            Some((ms.parse().ok()?, index.parse().ok()?))
        });
        let text = parts.next()?.encode_utf16().collect();
        let translation = parts.next()?.encode_utf16().collect();
        let archive = parts.next().and_then(parse_archive);
        Some(Line {
            size,
            max_width,
            screen,
            offset_ms,
            points: points.collect(),
            started: Instant::now(),
            text,
            translation,
            archive,
        })
    }

    fn is_archive_solo(&self) -> bool {
        self.archive.as_ref().is_some_and(|a| {
            a.entries.iter().find(|e| e.rel == 0).is_some_and(|e| e.text.is_empty())
        })
    }

    /// How many characters are sung, with a fraction. True when the line is complete.
    fn sung(&self, ms: f32) -> (f32, bool) {
        let next = self.points.partition_point(|p| p.0 <= ms);
        let Some(&(t1, i1)) = self.points.get(next) else { return (f32::MAX, true) };
        let Some(&(t0, i0)) = next.checked_sub(1).and_then(|i| self.points.get(i)) else { return (0.0, false) };
        (i0 + (i1 - i0) * (ms - t0) / (t1 - t0), false)
    }
}

fn parse_archive(raw: &str) -> Option<ArchiveData> {
    let mut recs = raw.split('\x1e');
    let mut meta = recs.next()?.split('\x1f');
    if meta.next()? != "at" {
        return None;
    }
    let cover = meta.next().unwrap_or("").to_string();
    let solo_ms = meta.next().unwrap_or("0").parse().unwrap_or(0);
    let (song_seq, slot) = meta
        .next()
        .and_then(|s| s.split_once(':'))
        .map(|(a, b)| (a.parse().unwrap_or(0), b.parse().unwrap_or(0)))
        .unwrap_or((0, 0));
    let mut entries = Vec::new();
    for rec in recs {
        let mut f = rec.splitn(3, '\x1f');
        let Ok(rel) = f.next().unwrap_or("").parse::<i32>() else { continue };
        let text = f.next().unwrap_or("").encode_utf16().collect();
        let translation = f.next().unwrap_or("").encode_utf16().collect();
        entries.push(ArchiveEntry { rel, text, translation });
    }
    Some(ArchiveData { cover, solo_ms, song_seq, slot, entries })
}

/// One wrapped row: the first character, its place and the right edge of each character.
struct TextRow {
    translation: bool,
    first: usize,
    left: i32,
    top: i32,
    edges: Vec<i32>,
    spans: Vec<LiftSpan>,
}

/// Horizontal span and timing of a single syllable inside a `TextRow` (for ArchiveTune wave-lift).
struct LiftSpan {
    x0: i32,
    x1: i32,
    start_ms: f32,
    end_ms: f32,
}

fn time_for_char(points: &[(f32, f32)], ch: f32) -> f32 {
    if points.is_empty() {
        return 0.0;
    }
    let next = points.partition_point(|p| p.1 < ch);
    let Some(&(t1, c1)) = points.get(next) else { return points.last().unwrap().0 };
    let Some(&(t0, c0)) = next.checked_sub(1).and_then(|i| points.get(i)) else { return t1 };
    if (c1 - c0).abs() < 1e-4 { t0 } else { t0 + (t1 - t0) * (ch - c0) / (c1 - c0) }
}

fn is_vowel_u16(u: u16) -> bool {
    char::from_u32(u as u32).is_some_and(|c| {
        matches!(
            c.to_lowercase().next().unwrap_or(c),
            'a' | 'e' | 'i' | 'o' | 'u' | 'y' | 'а' | 'е' | 'є' | 'и' | 'і' | 'ї' | 'о' | 'у' | 'ю' | 'я' | 'ы' | 'э' | 'ё'
        )
    })
}

/// Splits words into syllables (matching `plugin/index.js`) for ArchiveTune wave-lift.
fn build_syllable_spans(text: &[u16], first: usize, left: i32, edges: &[i32], points: &[(f32, f32)]) -> Vec<LiftSpan> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < edges.len() {
        while i < edges.len() && text.get(first + i) == Some(&(b' ' as u16)) {
            i += 1;
        }
        if i >= edges.len() {
            break;
        }
        let w_start = i;
        while i < edges.len() && text.get(first + i) != Some(&(b' ' as u16)) {
            i += 1;
        }
        let w_end = i;
        let mut k = w_start;
        while k < w_end {
            let s_start = k;
            while k < w_end && !is_vowel_u16(text[first + k]) {
                k += 1;
            }
            while k < w_end && is_vowel_u16(text[first + k]) {
                k += 1;
            }
            // Absorb trailing consonants when no vowel remains in this word.
            if !(k..w_end).any(|j| is_vowel_u16(text[first + j])) {
                k = w_end;
            }
            let x0 = left + if s_start == 0 { 0 } else { edges[s_start - 1] };
            let x1 = left + edges[k - 1];
            if x1 > x0 {
                let start_ms = time_for_char(points, (first + s_start) as f32);
                let end_ms = time_for_char(points, (first + k) as f32).max(start_ms + 130.0);
                out.push(LiftSpan { x0, x1, start_ms, end_ms });
            }
        }
    }
    out
}

/// Smooth C1 syllable wave [0..1]: rises as the syllable is sung, glides smoothly back over `AT_LIFT_SETTLE_MS`.
fn span_lift(pos_ms: f32, start_ms: f32, end_ms: f32) -> f32 {
    if pos_ms <= start_ms || end_ms <= start_ms || pos_ms >= end_ms + AT_LIFT_SETTLE_MS {
        return 0.0;
    }
    if pos_ms < end_ms {
        let p = ((pos_ms - start_ms) / (end_ms - start_ms)).clamp(0.0, 1.0);
        let s = (p * std::f32::consts::FRAC_PI_2).sin();
        s * s
    } else {
        let d = ((pos_ms - end_ms) / AT_LIFT_SETTLE_MS).clamp(0.0, 1.0);
        let c = (d * std::f32::consts::FRAC_PI_2).cos();
        c * c
    }
}

fn sample_y(mask: &[u8], w: usize, min_y: i32, max_y: i32, x: usize, y: f32) -> f32 {
    let y0 = y.floor() as i32;
    let y1 = y0 + 1;
    let f = y - y0 as f32;
    let v0 = if y0 >= min_y && y0 < max_y { mask[y0 as usize * w + x] as f32 } else { 0.0 };
    let v1 = if y1 >= min_y && y1 < max_y { mask[y1 as usize * w + x] as f32 } else { 0.0 };
    v0 + (v1 - v0) * f
}

impl TextRow {
    fn fill_x(&self, sung: f32) -> f32 {
        let i = sung - self.first as f32;
        if i <= 0.0 {
            return f32::MIN;
        }
        let Some(&right) = self.edges.get(i as usize) else { return f32::MAX };
        let left = if i < 1.0 { 0 } else { self.edges[i as usize - 1] };
        self.left as f32 + left as f32 + (right - left) as f32 * i.fract()
    }
}

/// Splits text into `start..end` rows at spaces. `edges` are right edges of all characters on one line.
fn wrap(text: &[u16], edges: &[i32], width: i32) -> Vec<(usize, usize)> {
    let (mut rows, mut start, mut space) = (vec![], 0, None);
    for i in 0..text.len() {
        if text[i] == b' ' as u16 {
            space = Some(i);
        }
        let left = if start == 0 { 0 } else { edges[start - 1] };
        if let (true, Some(end)) = (edges[i] - left > width && text[i] != b' ' as u16, space) {
            rows.push((start, end));
            (start, space) = (end + 1, None);
        }
    }
    rows.push((start, text.len()));
    rows
}

fn main() {
    unsafe {
        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let mut gdi_token: usize = 0;
        let gdi_in = GdiplusStartupInput {
            GdiplusVersion: 1,
            DebugEventCallback: 0,
            SuppressBackgroundThread: 0,
            SuppressExternalCodecs: 0,
        };
        GdiplusStartup(&mut gdi_token, &gdi_in, null_mut());

        let mut fonts = 0;
        AddFontMemResourceEx(FONT.as_ptr().cast(), FONT.len() as u32, null(), &mut fonts);
        let class = w!("MusicText");
        let instance = GetModuleHandleW(null());
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: instance,
            lpszClassName: class,
            hCursor: LoadCursorW(null_mut(), IDC_HAND),
            ..zeroed()
        };
        RegisterClassW(&wc);
        let create = || CreateWindowExW(STYLE, class, null(), WS_POPUP, 0, 0, 0, 0, null_mut(), null_mut(), instance, null());
        let (hwnd, cross_hwnd) = (create(), create());
        assert!(!hwnd.is_null() && !cross_hwnd.is_null(), "CreateWindowExW failed");
        STATE.with_borrow_mut(|s| s.cross_hwnd = cross_hwnd);
        // The dock moves and other topmost windows climb above it, so re-check placement.
        SetTimer(hwnd, PLACE_TIMER, 250, None);

        let target = hwnd as isize;
        std::thread::spawn(move || {
            for line in std::io::stdin().lock().lines() {
                let Ok(line) = line else { break };
                *ROW.lock().unwrap() = line;
                PostMessageW(target as HWND, WM_TEXT, 0, 0);
            }
            PostMessageW(target as HWND, WM_CLOSE, 0, 0);
        });

        let mut msg = zeroed();
        while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
            DispatchMessageW(&msg);
        }
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        match msg {
            WM_TEXT => {
                STATE.with_borrow_mut(|s| {
                    s.line = Line::parse(&ROW.lock().unwrap());
                    s.canvas = None;
                });
                place(hwnd);
                SetTimer(hwnd, FRAME_TIMER, 16, None);
            }
            WM_TIMER if wp == FRAME_TIMER => frame(hwnd),
            WM_TIMER => place(hwnd),
            WM_LBUTTONUP | WM_HOTKEY => {
                // The plugin decides what to show next. It may be gone already.
                _ = writeln!(std::io::stdout(), "toggle");
            }
            WM_DESTROY => PostQuitMessage(0),
            _ => return DefWindowProcW(hwnd, msg, wp, lp),
        }
    }
    0
}

/// Finds the free space, rebuilds the picture if something changed and keeps it above the taskbar.
unsafe fn place(hwnd: HWND) {
    unsafe {
        let visible = STATE.with_borrow_mut(|s| {
            let slot = match &s.line {
                Some(line) if line.screen => Some(primary_screen()),
                Some(_) if !fullscreen_app() => free_slot(),
                _ => None,
            };
            let (Some(line), Some((r, scale))) = (&s.line, slot) else {
                s.canvas = None;
                return false;
            };
            let free = r.right - r.left;
            let width = match (line.max_width as f32 * scale) as i32 {
                0 => free,
                max => max.min(free),
            };
            let place = (r.left + (free - width) / 2, r.top, width, r.bottom - r.top, !line.screen && light_theme());
            if s.canvas.as_ref().is_none_or(|c| c.place != place) {
                let gradient = if line.screen {
                    if let Some(at) = &line.archive {
                        resolve_gradient(&mut s.cover_cache, &at.cover)
                    } else {
                        AT_FALLBACK_BG
                    }
                } else {
                    AT_FALLBACK_BG
                };
                let (scroll_from, scroll_dir) = match (&line.archive, line.screen, s.last_slot) {
                    (Some(at), true, Some((seq, prev_slot, step_h))) if seq == at.song_seq => {
                        let delta = at.slot - prev_slot;
                        if (1..=2).contains(&delta) {
                            (step_h as f32, 1)
                        } else if (-2..=-1).contains(&delta) {
                            (-(step_h as f32), -1)
                        } else {
                            (0.0, 0)
                        }
                    }
                    _ => (0.0, 0),
                };
                s.canvas = Canvas::new(line, place, scale, gradient, scroll_from, scroll_dir);
                if let (Some(at), true, Some(c)) = (&line.archive, line.screen, &s.canvas) {
                    s.last_slot = Some((at.song_seq, at.slot, c.active_step_h()));
                } else if line.archive.is_none() || !line.screen {
                    s.last_slot = None;
                }
                // Full screen text must not block the programs under it.
                let through = if line.screen { WS_EX_TRANSPARENT } else { 0 };
                SetWindowLongW(hwnd, GWL_EXSTYLE, (STYLE | through) as i32);
            }
            s.canvas.is_some()
        });
        let above = place_cross(hwnd, visible);
        if !visible {
            ShowWindow(hwnd, SW_HIDE);
            return;
        }
        frame(hwnd);
        SetWindowPos(hwnd, above, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW);
    }
}

/// Shows the cross and takes Esc only while the full screen is visible. Returns the window to stay under.
unsafe fn place_cross(hwnd: HWND, visible: bool) -> HWND {
    unsafe {
        STATE.with_borrow_mut(|s| {
            let cross_hwnd = s.cross_hwnd;
            if !visible || !s.line.as_ref().is_some_and(|l| l.screen) {
                if s.cross.take().is_some() {
                    ShowWindow(cross_hwnd, SW_HIDE);
                    UnregisterHotKey(hwnd, ESC_HOTKEY);
                }
                return HWND_TOPMOST;
            }
            if s.cross.is_none() {
                let (screen, scale) = primary_screen();
                let side = (CROSS_SIZE as f32 * scale) as i32;
                let line = Line::parse("56\t0\t0\t0\t\t×\t");
                s.cross = line.and_then(|l| Canvas::new(&l, (screen.right - side, 0, side, side, false), scale, AT_FALLBACK_BG, 0.0, 0));
                if let Some(cross) = &mut s.cross {
                    // A visible background makes the whole square clickable.
                    cross.backdrop = 128;
                    cross.paint(cross_hwnd, f32::MAX, 0.0, 0.0);
                }
                RegisterHotKey(hwnd, ESC_HOTKEY, MOD_NOREPEAT, VK_ESCAPE as u32);
            }
            SetWindowPos(cross_hwnd, HWND_TOPMOST, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW);
            cross_hwnd
        })
    }
}

unsafe fn frame(hwnd: HWND) {
    unsafe {
        let done = STATE.with_borrow_mut(|s| {
            let (Some(line), Some(canvas)) = (&s.line, &mut s.canvas) else { return true };
            let elapsed_ms = line.started.elapsed().as_secs_f32() * 1000.0;
            let pos_ms = line.offset_ms + elapsed_ms;
            let (sung, karaoke_done) = line.sung(pos_ms);
            let animating = canvas.paint(hwnd, sung, pos_ms, elapsed_ms);
            karaoke_done && !animating && !line.is_archive_solo()
        });
        if done {
            KillTimer(hwnd, FRAME_TIMER);
        }
    }
}

unsafe fn rect(hwnd: HWND) -> RECT {
    unsafe {
        let mut r = zeroed();
        GetWindowRect(hwnd, &mut r);
        r
    }
}

unsafe fn primary_screen() -> (RECT, f32) {
    unsafe {
        let r = RECT { left: 0, top: 0, right: GetSystemMetrics(SM_CXSCREEN), bottom: GetSystemMetrics(SM_CYSCREEN) };
        (r, GetDpiForSystem() as f32 / 96.0)
    }
}

/// Free space on the taskbar and its DPI scale.
unsafe fn free_slot() -> Option<(RECT, f32)> {
    unsafe {
        // The rustyfiles dock marks its own free areas: take the rightmost real one.
        let mut best: Option<(RECT, f32)> = None;
        let mut gap = null_mut();
        loop {
            gap = FindWindowExW(null_mut(), gap, w!("rustyfiles.DockGap"), null());
            if gap.is_null() {
                break;
            }
            let (r, dpi) = (rect(gap), GetDpiForWindow(gap));
            if dpi == 0 {
                continue;
            }
            let scale = dpi as f32 / 96.0;
            let px = |v: i32| (v as f32 * scale) as i32;
            // Thin strips along the screen edge are also DockGap windows.
            let usable = IsWindowVisible(gap) != 0 && r.bottom - r.top >= px(24) && r.right - r.left >= px(100);
            if usable && best.is_none_or(|(b, _)| r.left > b.left) {
                best = Some((r, scale));
            }
        }
        if best.is_some() {
            return best;
        }

        let bar = FindWindowW(w!("Shell_TrayWnd"), null());
        if bar.is_null() || IsWindowVisible(bar) == 0 {
            return None;
        }
        let tray = FindWindowExW(bar, null_mut(), w!("TrayNotifyWnd"), null());
        if tray.is_null() {
            return None;
        }
        let dpi = GetDpiForWindow(bar);
        let scale = if dpi > 0 { dpi } else { GetDpiForSystem() } as f32 / 96.0;
        let mut r = rect(bar);
        // shortcut: fixed width beside the tray, measure the app buttons if they reach that far.
        r.right = rect(tray).left;
        r.left = r.left.max(r.right - (NATIVE_WIDTH as f32 * scale) as i32);
        Some((r, scale))
    }
}

/// A fullscreen window (video, game) covers the taskbar, so the text must not float above it.
unsafe fn fullscreen_app() -> bool {
    unsafe {
        let fg = GetForegroundWindow();
        if fg.is_null() || fg == GetShellWindow() {
            return false;
        }
        let mut class = [0u16; 16];
        let len = GetClassNameW(fg, class.as_mut_ptr(), class.len() as i32) as usize;
        if String::from_utf16_lossy(&class[..len]) == "WorkerW" {
            return false;
        }
        let r = rect(fg);
        // Only the primary monitor, whose origin is (0, 0), holds the text.
        r.left <= 0 && r.top <= 0 && r.right >= GetSystemMetrics(SM_CXSCREEN) && r.bottom >= GetSystemMetrics(SM_CYSCREEN)
            && GetWindowLongW(fg, GWL_STYLE) as u32 & WS_CAPTION != WS_CAPTION
    }
}

unsafe fn light_theme() -> bool {
    unsafe {
        let (mut value, mut size) = (0u32, 4u32);
        RegGetValueW(
            HKEY_CURRENT_USER,
            w!(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize"),
            w!("SystemUsesLightTheme"),
            RRF_RT_REG_DWORD,
            null_mut(),
            (&raw mut value).cast(),
            &mut size,
        );
        value != 0
    }
}

// ── Album cover tint extraction (ArchiveTune LyricsScreen / LyricsGlassStyle) ──

fn resolve_gradient(cache: &mut Option<(String, [[u8; 3]; 3])>, cover: &str) -> [[u8; 3]; 3] {
    if cover.is_empty() {
        return AT_FALLBACK_BG;
    }
    if let Some((cached_path, grad)) = cache {
        if cached_path == cover {
            return *grad;
        }
    }
    let grad = extract_cover_rgb(cover).map(gradient_from_rgb).unwrap_or(AT_FALLBACK_BG);
    *cache = Some((cover.to_string(), grad));
    grad
}

fn find_cover_file(path: &str) -> Option<std::path::PathBuf> {
    let p = Path::new(path);
    if p.is_file() {
        return Some(p.to_path_buf());
    }
    if !p.is_dir() {
        return None;
    }
    for name in ["cover.jpg", "Cover.jpg", "folder.jpg", "Folder.jpg", "front.jpg", "cover.png", "folder.png", "cover.webp"] {
        let candidate = p.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn extract_cover_rgb(path: &str) -> Option<[u8; 3]> {
    let file = find_cover_file(path)?;
    let mut wide: Vec<u16> = file.to_string_lossy().encode_utf16().collect();
    wide.push(0);
    unsafe {
        let mut bmp: *mut GpBitmap = null_mut();
        if GdipCreateBitmapFromFile(wide.as_ptr(), &mut bmp) != 0 || bmp.is_null() {
            return None;
        }
        let (mut w, mut h) = (0u32, 0u32);
        GdipGetImageWidth(bmp.cast(), &mut w);
        GdipGetImageHeight(bmp.cast(), &mut h);
        let result = if w > 0 && h > 0 {
            let (mut wr, mut wg, mut wb, mut wsum) = (0.0f32, 0.0f32, 0.0f32, 0.0f32);
            let (mut ar, mut ag, mut ab, mut cnt) = (0.0f32, 0.0f32, 0.0f32, 0.0f32);
            let grid = 14u32;
            for gy in 0..grid {
                let y = ((gy * 2 + 1) * h / (grid * 2)).min(h - 1) as i32;
                for gx in 0..grid {
                    let x = ((gx * 2 + 1) * w / (grid * 2)).min(w - 1) as i32;
                    let mut argb = 0u32;
                    if GdipBitmapGetPixel(bmp, x, y, &mut argb) != 0 {
                        continue;
                    }
                    let (r, g, b) = (((argb >> 16) & 0xFF) as f32 / 255.0, ((argb >> 8) & 0xFF) as f32 / 255.0, (argb & 0xFF) as f32 / 255.0);
                    ar += r; ag += g; ab += b; cnt += 1.0;
                    let (_, s, v) = rgb_to_hsv(r, g, b);
                    if (0.10..=0.92).contains(&v) {
                        let weight = s * s + 0.08;
                        wr += r * weight; wg += g * weight; wb += b * weight; wsum += weight;
                    }
                }
            }
            if wsum > 0.0 {
                Some([(wr / wsum * 255.0) as u8, (wg / wsum * 255.0) as u8, (wb / wsum * 255.0) as u8])
            } else if cnt > 0.0 {
                Some([(ar / cnt * 255.0) as u8, (ag / cnt * 255.0) as u8, (ab / cnt * 255.0) as u8])
            } else {
                None
            }
        } else {
            None
        };
        GdipDisposeImage(bmp.cast());
        result
    }
}

fn rgb_to_hsv(r: f32, g: f32, b: f32) -> (f32, f32, f32) {
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let d = max - min;
    let s = if max > 0.0 { d / max } else { 0.0 };
    let h = if d == 0.0 {
        0.0
    } else if max == r {
        60.0 * (((g - b) / d).rem_euclid(6.0))
    } else if max == g {
        60.0 * ((b - r) / d + 2.0)
    } else {
        60.0 * ((r - g) / d + 4.0)
    };
    (h, s, max)
}

fn hsv_to_rgb(h: f32, s: f32, v: f32) -> [u8; 3] {
    let c = v * s;
    let x = c * (1.0 - ((h / 60.0).rem_euclid(2.0) - 1.0).abs());
    let m = v - c;
    let (r, g, b) = match (h as i32 / 60) % 6 {
        0 => (c, x, 0.0),
        1 => (x, c, 0.0),
        2 => (0.0, c, x),
        3 => (0.0, x, c),
        4 => (x, 0.0, c),
        _ => (c, 0.0, x),
    };
    [((r + m) * 255.0).round() as u8, ((g + m) * 255.0).round() as u8, ((b + m) * 255.0).round() as u8]
}

fn gradient_from_rgb(rgb: [u8; 3]) -> [[u8; 3]; 3] {
    let (h, s, _) = rgb_to_hsv(rgb[0] as f32 / 255.0, rgb[1] as f32 / 255.0, rgb[2] as f32 / 255.0);
    let sat = (s * 1.15).clamp(0.0, 0.82);
    [hsv_to_rgb(h, sat, 0.23), hsv_to_rgb(h, sat, 0.14), hsv_to_rgb(h, sat, 0.06)]
}

/// 3-pass separable box blur (Gaussian approximation) on an 8-bit alpha mask.
fn box_blur(src: &[u8], w: usize, h: usize, radius: usize) -> Vec<u8> {
    if radius == 0 || w == 0 || h == 0 {
        return src.to_vec();
    }
    let mut a = src.to_vec();
    let mut b = vec![0u8; w * h];
    let diam = (2 * radius + 1) as u32;
    let r = radius as isize;
    for _ in 0..3 {
        // Horizontal pass: a -> b
        for y in 0..h {
            let row = y * w;
            let mut sum = a[row] as u32 * (radius as u32 + 1);
            for dx in 1..=radius {
                sum += a[row + dx.min(w - 1)] as u32;
            }
            for x in 0..w {
                b[row + x] = (sum / diam).min(255) as u8;
                let add_x = (x as isize + r + 1).clamp(0, w as isize - 1) as usize;
                let sub_x = (x as isize - r).clamp(0, w as isize - 1) as usize;
                sum = sum + a[row + add_x] as u32 - a[row + sub_x] as u32;
            }
        }
        // Vertical pass: b -> a
        for x in 0..w {
            let mut sum = b[x] as u32 * (radius as u32 + 1);
            for dy in 1..=radius {
                sum += b[dy.min(h - 1) * w + x] as u32;
            }
            for y in 0..h {
                a[y * w + x] = (sum / diam).min(255) as u8;
                let add_y = (y as isize + r + 1).clamp(0, h as isize - 1) as usize;
                let sub_y = (y as isize - r).clamp(0, h as isize - 1) as usize;
                sum = sum + b[add_y * w + x] as u32 - b[sub_y * w + x] as u32;
            }
        }
    }
    a
}

fn edge_fade(y: i32, h: i32) -> f32 {
    let top = (h as f32 * 0.12).max(1.0);
    let bot_start = h as f32 * 0.85;
    let yf = y as f32;
    let t = if yf < top {
        (yf / top).clamp(0.0, 1.0)
    } else if yf > bot_start {
        ((h as f32 - yf) / (h as f32 - bot_start).max(1.0)).clamp(0.0, 1.0)
    } else {
        return 1.0;
    };
    t * t * (3.0 - 2.0 * t)
}

fn lerp_u8(a: u8, b: u8, t: f32) -> u8 {
    (a as f32 + (b as f32 - a as f32) * t).round() as u8
}

fn bg_rows_for(h: i32, grad: [[u8; 3]; 3]) -> Vec<[u8; 3]> {
    let half = (h / 2).max(1) as f32;
    (0..h)
        .map(|y| {
            let (c0, c1, t) = if (y as f32) < half {
                (grad[0], grad[1], y as f32 / half)
            } else {
                (grad[1], grad[2], ((y as f32 - half) / (h as f32 - half).max(1.0)).clamp(0.0, 1.0))
            };
            [lerp_u8(c0[0], c1[0], t), lerp_u8(c0[1], c1[1], t), lerp_u8(c0[2], c1[2], t)]
        })
        .collect()
}

fn composite_px(br: u8, bg: u8, bb: u8, ba: u32, ta: u32, light: bool) -> u32 {
    let ta = ta.min(255);
    let inv = 255 - ta;
    let pr = (br as u32 * ba) / 255;
    let pg = (bg as u32 * ba) / 255;
    let pb = (bb as u32 * ba) / 255;
    let a = ta + (ba * inv) / 255;
    let (tr, tg, tb) = if light { (0, 0, 0) } else { (ta, ta, ta) };
    let r = (tr + (pr * inv) / 255).min(a);
    let g = (tg + (pg * inv) / 255).min(a);
    let b = (tb + (pb * inv) / 255).min(a);
    (a << 24) | (r << 16) | (g << 8) | b
}

/// Renders one block of wrapped text into a fresh 8-bit grayscale mask of size `w x h`.
unsafe fn render_mask_dib(w: i32, h: i32, draw: impl FnOnce(HDC)) -> Vec<u8> {
    unsafe {
        if w <= 0 || h <= 0 {
            return vec![];
        }
        let mut bmi: BITMAPINFO = zeroed();
        bmi.bmiHeader = BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w,
            biHeight: -h,
            biPlanes: 1,
            biBitCount: 32,
            ..zeroed()
        };
        let dc = CreateCompatibleDC(null_mut());
        let mut bits = null_mut();
        let bmp = CreateDIBSection(dc, &bmi, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
        if bmp.is_null() {
            DeleteDC(dc);
            return vec![0; (w * h) as usize];
        }
        let old = SelectObject(dc, bmp);
        SetTextColor(dc, 0xFFFFFF);
        SetBkMode(dc, TRANSPARENT as i32);
        draw(dc);
        GdiFlush();
        let mask = std::slice::from_raw_parts(bits.cast::<u32>(), (w * h) as usize)
            .iter()
            .map(|px| *px as u8)
            .collect();
        SelectObject(dc, old);
        DeleteObject(bmp);
        DeleteDC(dc);
        mask
    }
}

unsafe fn make_font(px_height: i32, weight: i32, face: *const u16) -> HFONT {
    unsafe {
        CreateFontW(
            -px_height.max(1), 0, 0, 0, weight, 0, 0, 0,
            DEFAULT_CHARSET as u32, OUT_DEFAULT_PRECIS as u32, CLIP_DEFAULT_PRECIS as u32,
            ANTIALIASED_QUALITY as u32, 0, face,
        )
    }
}

unsafe fn layout_wrapped(dc: HDC, text: &[u16], max_w: i32) -> (i32, Vec<(usize, Vec<i32>)>) {
    unsafe {
        let mut metrics = zeroed();
        GetTextMetricsW(dc, &mut metrics);
        let row_h = metrics.tmHeight;
        if text.is_empty() {
            return (row_h, vec![]);
        }
        let (mut edges, mut total) = (vec![0i32; text.len()], zeroed());
        GetTextExtentExPointW(dc, text.as_ptr(), text.len() as i32, 0, null_mut(), edges.as_mut_ptr(), &mut total);
        let rows = wrap(text, &edges, max_w)
            .into_iter()
            .map(|(a, b)| {
                let start = if a == 0 { 0 } else { edges[a - 1] };
                (a, edges[a..b].iter().map(|x| x - start).collect())
            })
            .collect();
        (row_h, rows)
    }
}

// ── ArchiveTune fullscreen & taskbar state ──

struct ArchiveStrip {
    rel: i32,
    /// Resting top Y on screen (for the inner content, excluding `pad`).
    y_base: i32,
    pad: i32,
    w: i32,
    h: i32,
    /// For inactive strips: blurred mask (unscaled by distance alpha). For active: crisp primary mask.
    mask: Vec<u8>,
    /// Transition mask: for leaving active (`rel == -1`) unblurred mask; for entering active (`rel == 0`) 2px blurred mask.
    trans_blur_mask: Vec<u8>,
    /// Active strip only: blurred glow mask of primary text.
    glow_mask: Vec<u8>,
    /// Active strip only: crisp translation mask rendered at 56% size.
    trans_mask: Vec<u8>,
    /// Active strip only: wrapped primary rows (coordinates relative to strip origin).
    rows: Vec<TextRow>,
    row_height: i32,
    /// Content height without blur padding (used for stacking & scroll step).
    content_h: i32,
    alpha_from: f32,
    alpha_to: f32,
}

struct ArchiveState {
    bg_rows: Vec<[u8; 3]>,
    strip_x: i32,
    strip_w: i32,
    strips: Vec<ArchiveStrip>,
    /// Active solo dots (if rel==0 has empty text).
    solo: bool,
    solo_ms: u32,
    dots_x: i32,
    dots_y: i32,
    dot_r: f32,
    dot_gap: f32,
    scroll_from: f32,
    scroll_dir: i32,
    scroll_end_ms: f32,
    scroll_settled: bool,
    entry_gap: i32,
    max_lift: f32,
    settle_end_ms: f32,
    scale: f32,
}

enum Mode {
    /// Original single-line centered karaoke (Simple mode) + ArchiveTune taskbar compact mode.
    Simple {
        mask: Vec<u8>,
        glow_mask: Vec<u8>,
        trans_mask: Vec<u8>,
        rows: Vec<TextRow>,
        row_height: i32,
        translation_ratio: f32,
        archive_taskbar: bool,
        solo: bool,
        solo_ms: u32,
        max_lift: f32,
        settle_end_ms: f32,
        scale: f32,
    },
    /// ArchiveTune fullscreen multi-line scrolling renderer.
    Archive(ArchiveState),
}

struct Canvas {
    /// Left, top, width, height, light theme.
    place: (i32, i32, i32, i32, bool),
    dc: HDC,
    bitmap: HBITMAP,
    old_bitmap: HGDIOBJ,
    bits: *mut u32,
    /// Opacity behind the text, 0-255.
    backdrop: u32,
    painted: Option<f32>,
    mode: Mode,
}

impl Canvas {
    unsafe fn new(
        line: &Line,
        place: (i32, i32, i32, i32, bool),
        scale: f32,
        gradient: [[u8; 3]; 3],
        scroll_from: f32,
        scroll_dir: i32,
    ) -> Option<Canvas> {
        unsafe {
            let (_, _, w, h, _) = place;
            if w <= 0 || h <= 0 {
                return None;
            }
            let mut bmi: BITMAPINFO = zeroed();
            bmi.bmiHeader = BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h,
                biPlanes: 1,
                biBitCount: 32,
                ..zeroed()
            };
            let dc = CreateCompatibleDC(null_mut());
            let mut bits = null_mut();
            let bitmap = CreateDIBSection(dc, &bmi, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
            if bitmap.is_null() {
                DeleteDC(dc);
                return None;
            }
            let old_bitmap = SelectObject(dc, bitmap);
            SetTextColor(dc, 0xFFFFFF);
            SetBkMode(dc, TRANSPARENT as i32);

            if let (Some(at), true) = (&line.archive, line.screen) {
                let state = build_archive_fullscreen(w, h, scale, at, &line.points, gradient, scroll_from, scroll_dir);
                return Some(Canvas {
                    place,
                    dc,
                    bitmap,
                    old_bitmap,
                    bits: bits.cast(),
                    backdrop: AT_BACKDROP,
                    painted: None,
                    mode: Mode::Archive(state),
                });
            }

            if let Some(at) = &line.archive {
                let mode = build_archive_taskbar(w, h, scale, line, at);
                return Some(Canvas {
                    place,
                    dc,
                    bitmap,
                    old_bitmap,
                    bits: bits.cast(),
                    backdrop: 0,
                    painted: None,
                    mode,
                });
            }

            // Original Simple mode — 100% preserved.
            let (pad, max_height) = if line.screen { (w / 12, h * 3 / 4) } else { ((8.0 * scale) as i32, h) };
            let width = w - 2 * pad;
            let (mut rows, mut row_height) = (vec![], 0);
            // Largest font whose wrapped text fits.
            // shortcut: text that does not fit at MIN_FONT is clipped, scroll the rows if such lines appear.
            for size in (MIN_FONT.min(line.size)..=line.size).rev() {
                let font = make_font((size as f32 * scale) as i32, FW_NORMAL as i32, w!("Fira Sans Condensed Medium"));
                let old_font = SelectObject(dc, font);
                let mut metrics = zeroed();
                GetTextMetricsW(dc, &mut metrics);
                row_height = metrics.tmHeight;
                rows.clear();
                for (text, translation) in [(&line.text, false), (&line.translation, true)] {
                    if text.is_empty() {
                        continue;
                    }
                    let (mut edges, mut total) = (vec![0; text.len()], zeroed());
                    GetTextExtentExPointW(dc, text.as_ptr(), text.len() as i32, 0, null_mut(), edges.as_mut_ptr(), &mut total);
                    for (a, b) in wrap(text, &edges, width) {
                        let start = if a == 0 { 0 } else { edges[a - 1] };
                        let edges: Vec<i32> = edges[a..b].iter().map(|x| x - start).collect();
                        let left = (w - edges.last().unwrap_or(&0)) / 2;
                        rows.push(TextRow { translation, first: a, left, top: row_height * rows.len() as i32, edges, spans: vec![] });
                    }
                }
                let height = row_height * rows.len() as i32;
                let fits = height <= max_height && rows.iter().all(|r| *r.edges.last().unwrap_or(&0) <= width);
                if fits || size <= MIN_FONT {
                    for row in &mut rows {
                        row.top += ((h - height) / 2).max(0);
                        let text = if row.translation { &line.translation } else { &line.text };
                        TextOutW(dc, row.left, row.top, text[row.first..].as_ptr(), row.edges.len() as i32);
                    }
                }
                SelectObject(dc, old_font);
                DeleteObject(font);
                if fits {
                    break;
                }
            }
            GdiFlush();
            let bits = bits.cast::<u32>();
            // White text on black: the grey level is the coverage.
            let mask = std::slice::from_raw_parts(bits, (w * h) as usize).iter().map(|px| *px as u8).collect();
            let translation_ratio = line.translation.len() as f32 / line.text.len().max(1) as f32;
            Some(Canvas {
                place,
                dc,
                bitmap,
                old_bitmap,
                bits,
                backdrop: if line.screen { BACKDROP } else { 0 },
                painted: None,
                mode: Mode::Simple {
                    mask,
                    glow_mask: vec![],
                    trans_mask: vec![],
                    rows,
                    row_height,
                    translation_ratio,
                    archive_taskbar: false,
                    solo: false,
                    solo_ms: 0,
                    max_lift: 0.0,
                    settle_end_ms: 0.0,
                    scale,
                },
            })
        }
    }

    fn active_step_h(&self) -> i32 {
        match &self.mode {
            Mode::Archive(st) => {
                let h = st.strips.iter().find(|s| s.rel == 0).map(|s| s.content_h).unwrap_or(st.entry_gap);
                h + st.entry_gap
            }
            _ => 0,
        }
    }

    /// Paints the current frame. Returns true if an ongoing animation (scroll/dots) needs more frames.
    unsafe fn paint(&mut self, hwnd: HWND, sung: f32, pos_ms: f32, elapsed_ms: f32) -> bool {
        let (x, y, w, h, light) = self.place;
        let pixels = unsafe { std::slice::from_raw_parts_mut(self.bits, (w * h) as usize) };
        let mut dirty = RECT { left: w, top: h, right: 0, bottom: 0 };
        let mut animating = false;

        match &mut self.mode {
            Mode::Simple {
                mask,
                glow_mask,
                trans_mask,
                rows,
                row_height,
                translation_ratio,
                archive_taskbar,
                solo,
                solo_ms,
                max_lift,
                settle_end_ms,
                scale,
            } => {
                let old = self.painted.replace(sung);
                let settling = *archive_taskbar && !*solo && pos_ms < *settle_end_ms;
                if settling {
                    animating = true;
                }
                if *archive_taskbar && *solo {
                    pixels.fill(0);
                    let r = (h as f32 * 0.14).clamp(2.5, 6.0 * *scale);
                    let gap = r * 3.4;
                    let cx0 = w as f32 / 2.0 - gap;
                    let cy = h as f32 / 2.0;
                    draw_dots(pixels, w, h, cx0, cy, r, gap, pos_ms, *solo_ms, None, 0, light);
                    dirty = RECT { left: 0, top: 0, right: w, bottom: h };
                    animating = true;
                } else {
                    let unsung = if *archive_taskbar { AT_UNSUNG } else { UNSUNG };
                    let edge = (*row_height as f32 / 2.0).max(4.0);
                    if old.is_none() {
                        pixels.fill(self.backdrop << 24);
                        if *archive_taskbar && !trans_mask.is_empty() {
                            for i in 0..(w * h) as usize {
                                let ta = (trans_mask[i] as f32 * AT_TRANS_ALPHA) as u32;
                                if ta > 0 {
                                    pixels[i] = composite_px(0, 0, 0, self.backdrop, ta, light);
                                }
                            }
                        }
                        dirty = RECT { left: 0, top: 0, right: w, bottom: h };
                    }
                    for row in rows.iter() {
                        if *archive_taskbar && row.translation {
                            continue;
                        }
                        let fill_at = |s: f32| row.fill_x(if row.translation { s * *translation_ratio } else { s });
                        let fill = fill_at(sung);
                        let lift_pad = max_lift.ceil() as i32;
                        let (from, to) = match old.map(fill_at) {
                            None => (0, w),
                            Some(_) if settling => (0, w),
                            Some(prev) if prev == fill => continue,
                            Some(prev) => {
                                let pad = if *archive_taskbar { edge * 2.5 } else { edge };
                                ((prev.min(fill) - pad).max(0.0) as i32, (prev.max(fill) + pad + 1.0).min(w as f32) as i32)
                            }
                        };
                        let y_start = (row.top - lift_pad).max(0);
                        let bottom = (row.top + *row_height).min(h);
                        let text = row.left..row.left + row.edges.last().unwrap_or(&0);
                        let mut col_lift = if *archive_taskbar && *max_lift > 0.0 { vec![0.0f32; w as usize] } else { vec![] };
                        let mut col_glow = if *archive_taskbar && !glow_mask.is_empty() { vec![0.0f32; w as usize] } else { vec![] };
                        if !col_lift.is_empty() || !col_glow.is_empty() {
                            let feather = ((9.0 * *scale).round() as i32).max(6);
                            for cs in &row.spans {
                                let norm = span_lift(pos_ms, cs.start_ms, cs.end_ms);
                                if norm <= 0.005 {
                                    continue;
                                }
                                if !col_lift.is_empty() {
                                    let l = norm * *max_lift;
                                    let c0 = cs.x0.max(0) as usize;
                                    let c1 = cs.x1.min(w) as usize;
                                    for c in &mut col_lift[c0..c1] {
                                        *c = c.max(l);
                                    }
                                }
                                if !col_glow.is_empty() {
                                    let g0 = (cs.x0 - feather).max(0);
                                    let g1 = (cs.x1 + feather).min(w);
                                    for gx in g0..g1 {
                                        let t = if gx < cs.x0 {
                                            (cs.x0 - gx) as f32 / feather as f32
                                        } else if gx >= cs.x1 {
                                            (gx - cs.x1 + 1) as f32 / feather as f32
                                        } else {
                                            0.0
                                        };
                                        let c = (t.clamp(0.0, 1.0) * std::f32::consts::FRAC_PI_2).cos();
                                        let g = norm * c * c;
                                        let slot = &mut col_glow[gx as usize];
                                        if g > *slot {
                                            *slot = g;
                                        }
                                    }
                                }
                            }
                        }
                        for py in y_start..bottom {
                            for px in from..to {
                                let i = (py * w + px) as usize;
                                let lit = ((fill - px as f32) / edge + 0.5).clamp(0.0, 1.0);
                                let lift = if col_lift.is_empty() { 0.0 } else { col_lift[px as usize] };
                                let m = if lift > 0.01 {
                                    sample_y(mask, w as usize, row.top.max(0), bottom, px as usize, py as f32 + lift)
                                } else {
                                    mask[i] as f32
                                };
                                let mut a = (m * (unsung + (1.0 - unsung) * lit)) as u32;
                                let gw = if col_glow.is_empty() { 0.0 } else { col_glow[px as usize] };
                                if gw > 0.005 {
                                    let glift = gw * *max_lift;
                                    let gm = if glift > 0.01 {
                                        sample_y(glow_mask, w as usize, y_start, bottom, px as usize, py as f32 + glift)
                                    } else {
                                        glow_mask[i] as f32
                                    };
                                    let ga = (gm * AT_GLOW_ALPHA * gw) as u32;
                                    a = (a + ga).min(255);
                                }
                                if *archive_taskbar && !trans_mask.is_empty() {
                                    let ta = (trans_mask[i] as f32 * AT_TRANS_ALPHA) as u32;
                                    a = a.max(ta);
                                }
                                // Alpha 0 lets clicks through, so gaps between letters get at least 1.
                                let alpha = (a + self.backdrop * (255 - a) / 255).max(text.contains(&px) as u32);
                                pixels[i] = alpha << 24 | if light { 0 } else { a * 0x01_0101 };
                            }
                        }
                        dirty.left = dirty.left.min(from);
                        dirty.right = dirty.right.max(to);
                        dirty.top = dirty.top.min(y_start);
                        dirty.bottom = dirty.bottom.max(bottom);
                    }
                }
            }

            Mode::Archive(st) => {
                let old = self.painted.replace(sung);
                let scrolling = !st.scroll_settled;
                let lifting = !st.solo && pos_ms < st.settle_end_ms;
                if scrolling && elapsed_ms >= st.scroll_end_ms {
                    st.scroll_settled = true;
                }
                if !st.scroll_settled || lifting {
                    animating = true;
                }
                let anim_ms = if st.scroll_settled { st.scroll_end_ms } else { elapsed_ms };

                if old.is_none() {
                    // Paint full screen gradient backdrop once.
                    for py in 0..h {
                        let c = st.bg_rows[py as usize];
                        let px_val = composite_px(c[0], c[1], c[2], self.backdrop, 0, false);
                        let row_start = (py * w) as usize;
                        pixels[row_start..row_start + w as usize].fill(px_val);
                    }
                    paint_archive_region(pixels, w, h, self.backdrop, st, anim_ms, sung, pos_ms, 0, h);
                    dirty = RECT { left: 0, top: 0, right: w, bottom: h };
                } else if scrolling {
                    // Smooth cascaded vertical glide + alpha/blur crossfade: repaint only the lyrics column strip.
                    let x0 = st.strip_x.max(0);
                    let x1 = (st.strip_x + st.strip_w).min(w);
                    for py in 0..h {
                        let c = st.bg_rows[py as usize];
                        let px_val = composite_px(c[0], c[1], c[2], self.backdrop, 0, false);
                        let base = (py * w) as usize;
                        pixels[base + x0 as usize..base + x1 as usize].fill(px_val);
                    }
                    paint_archive_region(pixels, w, h, self.backdrop, st, anim_ms, sung, pos_ms, 0, h);
                    dirty = RECT { left: x0, top: 0, right: x1, bottom: h };
                } else if st.solo {
                    // Repaint only the small breathing dots bounding box.
                    let x0 = (st.dots_x as f32 - st.dot_r * 2.0).max(0.0) as i32;
                    let x1 = (st.dots_x as f32 + st.dot_gap * 2.0 + st.dot_r * 2.5).min(w as f32) as i32;
                    let y0 = (st.dots_y as f32 - st.dot_r * 2.0).max(0.0) as i32;
                    let y1 = (st.dots_y as f32 + st.dot_r * 2.0).min(h as f32) as i32;
                    for py in y0..y1 {
                        let c = st.bg_rows[py as usize];
                        let px_val = composite_px(c[0], c[1], c[2], self.backdrop, 0, false);
                        let base = (py * w) as usize;
                        pixels[base + x0 as usize..base + x1 as usize].fill(px_val);
                    }
                    draw_dots(
                        pixels, w, h,
                        st.dots_x as f32, st.dots_y as f32, st.dot_r, st.dot_gap,
                        pos_ms, st.solo_ms, Some(&st.bg_rows), self.backdrop, false,
                    );
                    dirty = RECT { left: x0, top: y0, right: x1, bottom: y1 };
                    animating = true;
                } else if old != Some(sung) || lifting {
                    // Steady state: repaint only the active strip band.
                    if let Some(active) = st.strips.iter().find(|s| s.rel == 0) {
                        let y0 = (active.y_base - active.pad).max(0);
                        let y1 = (active.y_base - active.pad + active.h).min(h);
                        let x0 = st.strip_x.max(0);
                        let x1 = (st.strip_x + st.strip_w).min(w);
                        for py in y0..y1 {
                            let c = st.bg_rows[py as usize];
                            let px_val = composite_px(c[0], c[1], c[2], self.backdrop, 0, false);
                            let base = (py * w) as usize;
                            pixels[base + x0 as usize..base + x1 as usize].fill(px_val);
                        }
                        paint_archive_region(pixels, w, h, self.backdrop, st, anim_ms, sung, pos_ms, y0, y1);
                        dirty = RECT { left: x0, top: y0, right: x1, bottom: y1 };
                    }
                }
            }
        }

        if dirty.left >= dirty.right || dirty.top >= dirty.bottom {
            return animating;
        }
        let (pos, size, origin) = (POINT { x, y }, SIZE { cx: w, cy: h }, POINT { x: 0, y: 0 });
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: 255,
            AlphaFormat: AC_SRC_ALPHA as u8,
        };
        let info = UPDATELAYEREDWINDOWINFO {
            cbSize: size_of::<UPDATELAYEREDWINDOWINFO>() as u32,
            hdcDst: null_mut(),
            pptDst: &pos,
            psize: &size,
            hdcSrc: self.dc,
            pptSrc: &origin,
            crKey: 0,
            pblend: &blend,
            dwFlags: ULW_ALPHA,
            prcDirty: &dirty,
        };
        unsafe { UpdateLayeredWindowIndirect(hwnd, &info) };
        animating
    }
}

unsafe fn build_archive_taskbar(w: i32, h: i32, scale: f32, line: &Line, at: &ArchiveData) -> Mode {
    unsafe {
        if line.is_archive_solo() {
            return Mode::Simple {
                mask: vec![],
                glow_mask: vec![],
                trans_mask: vec![],
                rows: vec![],
                row_height: 0,
                translation_ratio: 1.0,
                archive_taskbar: true,
                solo: true,
                solo_ms: at.solo_ms,
                max_lift: 0.0,
                settle_end_ms: 0.0,
                scale,
            };
        }
        let pad = (8.0 * scale) as i32;
        let width = (w - 2 * pad).max(1);
        let has_trans = !line.translation.is_empty();
        let mut chosen_size = MIN_FONT.min(line.size);
        let mut primary_rows = vec![];
        let mut trans_rows = vec![];
        let mut primary_h = 0;
        let mut trans_h = 0;
        let mut gap = 0;

        let measure_dc = CreateCompatibleDC(null_mut());
        for size in (MIN_FONT.min(line.size)..=line.size).rev() {
            let p_px = (size as f32 * scale) as i32;
            let f_main = make_font(p_px, FW_BOLD as i32, w!("Segoe UI"));
            let old = SelectObject(measure_dc, f_main);
            let (rh, prows) = layout_wrapped(measure_dc, &line.text, width);
            SelectObject(measure_dc, old);
            DeleteObject(f_main);

            let (th, trows, g) = if has_trans {
                let t_px = ((p_px as f32 * AT_TRANS_SCALE).round() as i32).max((9.0 * scale) as i32);
                let f_tr = make_font(t_px, FW_SEMIBOLD as i32, w!("Segoe UI Semibold"));
                let old2 = SelectObject(measure_dc, f_tr);
                let (trh, trs) = layout_wrapped(measure_dc, &line.translation, width);
                SelectObject(measure_dc, old2);
                DeleteObject(f_tr);
                (trh, trs, (p_px as f32 * 0.08).round() as i32)
            } else {
                (0, vec![], 0)
            };

            let total_h = rh * prows.len() as i32 + if has_trans { g + th * trows.len() as i32 } else { 0 };
            let fits = total_h <= h
                && prows.iter().all(|(_, e)| *e.last().unwrap_or(&0) <= width)
                && trows.iter().all(|(_, e)| *e.last().unwrap_or(&0) <= width);
            chosen_size = size;
            primary_rows = prows;
            trans_rows = trows;
            primary_h = rh;
            trans_h = th;
            gap = g;
            if fits || size <= MIN_FONT {
                break;
            }
        }
        DeleteDC(measure_dc);

        let total_h = primary_h * primary_rows.len() as i32
            + if has_trans { gap + trans_h * trans_rows.len() as i32 } else { 0 };
        let top0 = ((h - total_h) / 2).max(0);
        let p_px = (chosen_size as f32 * scale) as i32;

        let mut rows = Vec::new();
        let mask = render_mask_dib(w, h, |dc| {
            let f = make_font(p_px, FW_BOLD as i32, w!("Segoe UI"));
            let old = SelectObject(dc, f);
            for (idx, (first, edges)) in primary_rows.into_iter().enumerate() {
                let rw = *edges.last().unwrap_or(&0);
                let left = (w - rw) / 2;
                let top = top0 + primary_h * idx as i32;
                TextOutW(dc, left, top, line.text[first..].as_ptr(), edges.len() as i32);
                let spans = build_syllable_spans(&line.text, first, left, &edges, &line.points);
                rows.push(TextRow { translation: false, first, left, top, edges, spans });
            }
            SelectObject(dc, old);
            DeleteObject(f);
        });

        let glow_r = ((3.0 * scale).round() as usize).max(1);
        let glow_mask = box_blur(&mask, w as usize, h as usize, glow_r);

        let trans_mask = if has_trans {
            let t_top0 = top0 + primary_h * rows.len() as i32 + gap;
            let t_px = ((p_px as f32 * AT_TRANS_SCALE).round() as i32).max((9.0 * scale) as i32);
            render_mask_dib(w, h, |dc| {
                let f = make_font(t_px, FW_SEMIBOLD as i32, w!("Segoe UI Semibold"));
                let old = SelectObject(dc, f);
                for (idx, (first, edges)) in trans_rows.into_iter().enumerate() {
                    let rw = *edges.last().unwrap_or(&0);
                    let left = (w - rw) / 2;
                    let top = t_top0 + trans_h * idx as i32;
                    TextOutW(dc, left, top, line.translation[first..].as_ptr(), edges.len() as i32);
                }
                SelectObject(dc, old);
                DeleteObject(f);
            })
        } else {
            vec![]
        };

        let max_lift = (primary_h as f32 * 0.12).clamp(1.5, 3.0 * scale).min(top0.max(0) as f32);
        let settle_end_ms = rows
            .iter()
            .flat_map(|r| r.spans.iter())
            .map(|c| c.end_ms + AT_LIFT_SETTLE_MS)
            .fold(0.0f32, f32::max);

        Mode::Simple {
            mask,
            glow_mask,
            trans_mask,
            rows,
            row_height: primary_h,
            translation_ratio: 1.0,
            archive_taskbar: true,
            solo: false,
            solo_ms: 0,
            max_lift,
            settle_end_ms,
            scale,
        }
    }
}

unsafe fn build_archive_fullscreen(
    w: i32,
    h: i32,
    scale: f32,
    at: &ArchiveData,
    points: &[(f32, f32)],
    gradient: [[u8; 3]; 3],
    scroll_from: f32,
    scroll_dir: i32,
) -> ArchiveState {
    unsafe {
        let base_font = (h as f32 * 0.048).clamp(30.0 * scale, 64.0 * scale);
        let max_lift = (base_font * 0.13).clamp(5.0 * scale, 10.0 * scale);
        let left_pad = (w as f32 * 0.11) as i32;
        let content_w = (w - 2 * left_pad).min((h as f32 * 1.15) as i32).max(200);
        let max_blur_r = (10.0 * scale).round() as i32;
        let glow_r = (10.0 * scale).round().max(2.0) as usize;
        let margin = max_blur_r * 2 + max_lift.ceil() as i32 + 8;
        let strip_x = (left_pad - margin).max(0);
        let text_x = left_pad - strip_x;
        let strip_w = (content_w + text_x + margin).min(w - strip_x);
        let entry_gap = (base_font * 0.72).round() as i32;
        let y_anchor = (h as f32 * 0.34).round() as i32;
        let focus_blur_r = (2.0 * scale).round().max(1.0) as usize;

        let measure_dc = CreateCompatibleDC(null_mut());
        let mut strips: Vec<ArchiveStrip> = Vec::new();
        let mut is_solo = false;
        let mut settle_end_ms = 0.0f32;

        for entry in &at.entries {
            let dist = entry.rel.abs();
            let alpha_to = dist_alpha(dist);
            let alpha_from = if scroll_dir != 0 { dist_alpha((entry.rel + scroll_dir).abs()) } else { alpha_to };
            if entry.rel == 0 && entry.text.is_empty() {
                is_solo = true;
                strips.push(ArchiveStrip {
                    rel: 0,
                    y_base: y_anchor,
                    pad: 0,
                    w: strip_w,
                    h: 0,
                    mask: vec![],
                    trans_blur_mask: vec![],
                    glow_mask: vec![],
                    trans_mask: vec![],
                    rows: vec![],
                    row_height: 0,
                    content_h: (base_font * 1.05).round() as i32,
                    alpha_from,
                    alpha_to,
                });
                continue;
            }
            let font_sz = if dist == 0 { base_font } else { base_font * AT_INACTIVE_SCALE };
            let trans_sz = (font_sz * AT_TRANS_SCALE).max(12.0 * scale);
            let trans_gap = (font_sz * AT_TRANS_GAP).round() as i32;

            let f_main = make_font(font_sz.round() as i32, FW_BOLD as i32, w!("Segoe UI"));
            let old = SelectObject(measure_dc, f_main);
            let (main_rh, main_rows) = layout_wrapped(measure_dc, &entry.text, content_w);
            SelectObject(measure_dc, old);
            DeleteObject(f_main);

            let (trans_rh, trans_rows) = if !entry.translation.is_empty() {
                let f_tr = make_font(trans_sz.round() as i32, FW_SEMIBOLD as i32, w!("Segoe UI Semibold"));
                let old2 = SelectObject(measure_dc, f_tr);
                let res = layout_wrapped(measure_dc, &entry.translation, content_w);
                SelectObject(measure_dc, old2);
                DeleteObject(f_tr);
                res
            } else {
                (0, vec![])
            };

            let main_step = (main_rh as f32 * 1.18).round() as i32;
            let trans_step = (trans_rh as f32 * 1.15).round() as i32;
            let main_total_h = if main_rows.is_empty() { 0 } else { main_step * (main_rows.len() as i32 - 1) + main_rh };
            let trans_total_h = if trans_rows.is_empty() { 0 } else { trans_gap + trans_step * (trans_rows.len() as i32 - 1) + trans_rh };
            let content_h = main_total_h + trans_total_h;

            let blur_r = match dist {
                0 => 0,
                1 => focus_blur_r,
                2 => (5.0 * scale).round() as usize,
                _ => (10.0 * scale).round() as usize,
            };
            let pad = if dist == 0 {
                glow_r as i32 + max_lift.ceil() as i32 + 4
            } else {
                (blur_r as i32 * 2 + 4).min(margin)
            };
            let sh = content_h + pad * 2;

            if dist == 0 {
                let mut rows = Vec::new();
                let mask = render_mask_dib(strip_w, sh, |dc| {
                    let f = make_font(font_sz.round() as i32, FW_BOLD as i32, w!("Segoe UI"));
                    let old = SelectObject(dc, f);
                    for (idx, (first, edges)) in main_rows.into_iter().enumerate() {
                        let top = pad + main_step * idx as i32;
                        TextOutW(dc, text_x, top, entry.text[first..].as_ptr(), edges.len() as i32);
                        let spans = build_syllable_spans(&entry.text, first, text_x, &edges, points);
                        for cs in &spans {
                            settle_end_ms = settle_end_ms.max(cs.end_ms + AT_LIFT_SETTLE_MS);
                        }
                        rows.push(TextRow { translation: false, first, left: text_x, top, edges, spans });
                    }
                    SelectObject(dc, old);
                    DeleteObject(f);
                });
                let glow_mask = box_blur(&mask, strip_w as usize, sh as usize, glow_r);
                let trans_blur_mask = if scroll_dir != 0 {
                    box_blur(&mask, strip_w as usize, sh as usize, focus_blur_r)
                } else {
                    vec![]
                };
                let trans_mask = if !trans_rows.is_empty() {
                    let ty0 = pad + main_total_h + trans_gap;
                    render_mask_dib(strip_w, sh, |dc| {
                        let f = make_font(trans_sz.round() as i32, FW_SEMIBOLD as i32, w!("Segoe UI Semibold"));
                        let old = SelectObject(dc, f);
                        for (idx, (first, edges)) in trans_rows.into_iter().enumerate() {
                            let top = ty0 + trans_step * idx as i32;
                            TextOutW(dc, text_x, top, entry.translation[first..].as_ptr(), edges.len() as i32);
                        }
                        SelectObject(dc, old);
                        DeleteObject(f);
                    })
                } else {
                    vec![]
                };
                strips.push(ArchiveStrip {
                    rel: 0,
                    y_base: y_anchor,
                    pad,
                    w: strip_w,
                    h: sh,
                    mask,
                    trans_blur_mask,
                    glow_mask,
                    trans_mask,
                    rows,
                    row_height: main_rh,
                    content_h,
                    alpha_from,
                    alpha_to,
                });
            } else {
                let main_mask = render_mask_dib(strip_w, sh, |dc| {
                    let f = make_font(font_sz.round() as i32, FW_BOLD as i32, w!("Segoe UI"));
                    let old = SelectObject(dc, f);
                    for (idx, (first, edges)) in main_rows.into_iter().enumerate() {
                        let top = pad + main_step * idx as i32;
                        TextOutW(dc, text_x, top, entry.text[first..].as_ptr(), edges.len() as i32);
                    }
                    SelectObject(dc, old);
                    DeleteObject(f);
                });
                let mut combined = main_mask;
                if !trans_rows.is_empty() {
                    let ty0 = pad + main_total_h + trans_gap;
                    let tr_mask = render_mask_dib(strip_w, sh, |dc| {
                        let f = make_font(trans_sz.round() as i32, FW_SEMIBOLD as i32, w!("Segoe UI Semibold"));
                        let old = SelectObject(dc, f);
                        for (idx, (first, edges)) in trans_rows.into_iter().enumerate() {
                            let top = ty0 + trans_step * idx as i32;
                            TextOutW(dc, text_x, top, entry.translation[first..].as_ptr(), edges.len() as i32);
                        }
                        SelectObject(dc, old);
                        DeleteObject(f);
                    });
                    for (dst, &src) in combined.iter_mut().zip(tr_mask.iter()) {
                        let scaled = (src as f32 * AT_TRANS_ALPHA) as u8;
                        if scaled > *dst {
                            *dst = scaled;
                        }
                    }
                }
                let blurred = box_blur(&combined, strip_w as usize, sh as usize, blur_r);
                let leaving_active = scroll_dir != 0 && entry.rel == -scroll_dir;
                strips.push(ArchiveStrip {
                    rel: entry.rel,
                    y_base: y_anchor,
                    pad,
                    w: strip_w,
                    h: sh,
                    mask: blurred,
                    trans_blur_mask: if leaving_active { combined } else { vec![] },
                    glow_mask: vec![],
                    trans_mask: vec![],
                    rows: vec![],
                    row_height: 0,
                    content_h,
                    alpha_from,
                    alpha_to,
                });
            }
        }
        DeleteDC(measure_dc);

        // Position strips vertically relative to rel == 0 at y_anchor.
        strips.sort_by_key(|s| s.rel);
        let active_idx = strips.iter().position(|s| s.rel == 0).unwrap_or(0);
        if !strips.is_empty() {
            strips[active_idx].y_base = y_anchor;
            // Stack upward for rel < 0.
            let mut cursor = y_anchor;
            for i in (0..active_idx).rev() {
                cursor -= entry_gap + strips[i].content_h;
                strips[i].y_base = cursor;
            }
            // Stack downward for rel > 0.
            cursor = y_anchor + strips[active_idx].content_h + entry_gap;
            for i in (active_idx + 1)..strips.len() {
                strips[i].y_base = cursor;
                cursor += strips[i].content_h + entry_gap;
            }
        }

        let max_stagger = strips.len().saturating_sub(1) as f32 * AT_STAGGER_MS;
        let scroll_end_ms = if scroll_dir != 0 && scroll_from.abs() > 0.5 {
            (AT_SCROLL_MS + max_stagger).max(AT_ALPHA_OUT_MS)
        } else {
            0.0
        };

        let dot_r = (base_font * 0.17).clamp(6.0, 12.0 * scale);
        ArchiveState {
            bg_rows: bg_rows_for(h, gradient),
            strip_x,
            strip_w,
            strips,
            solo: is_solo,
            solo_ms: at.solo_ms,
            dots_x: left_pad + dot_r.round() as i32,
            dots_y: y_anchor + (base_font * 0.52).round() as i32,
            dot_r,
            dot_gap: dot_r * 3.4,
            scroll_from,
            scroll_dir,
            scroll_end_ms,
            scroll_settled: scroll_end_ms <= 0.0,
            entry_gap,
            max_lift,
            settle_end_ms,
            scale,
        }
    }
}

fn fast_out_slow_in(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    1.0 - (1.0 - t).powi(4)
}

fn paint_archive_region(
    pixels: &mut [u32],
    w: i32,
    h: i32,
    backdrop: u32,
    st: &ArchiveState,
    anim_ms: f32,
    sung: f32,
    pos_ms: f32,
    clip_y0: i32,
    clip_y1: i32,
) {
    let edge = (16.0 * st.scale).max(10.0);
    let count = st.strips.len();
    for (idx_in_list, strip) in st.strips.iter().enumerate() {
        let scroll_y = if st.scroll_settled || st.scroll_dir == 0 {
            0
        } else {
            let order = if st.scroll_dir > 0 { idx_in_list } else { count - 1 - idx_in_list };
            let delay = order as f32 * AT_STAGGER_MS;
            let t = ((anim_ms - delay) / AT_SCROLL_MS).clamp(0.0, 1.0);
            let ease = fast_out_slow_in(t);
            (st.scroll_from * (1.0 - ease)).round() as i32
        };

        if strip.rel == 0 && st.solo {
            let cy = st.dots_y + scroll_y;
            if cy + (st.dot_r * 2.0) as i32 >= clip_y0 && cy - (st.dot_r * 2.0) as i32 <= clip_y1 {
                draw_dots(
                    pixels, w, h,
                    st.dots_x as f32, cy as f32, st.dot_r, st.dot_gap,
                    pos_ms, st.solo_ms, Some(&st.bg_rows), backdrop, false,
                );
            }
            continue;
        }
        let top = strip.y_base - strip.pad + scroll_y;
        let sy0 = (clip_y0 - top).max(0);
        let sy1 = (clip_y1 - top).min(strip.h);
        if sy0 >= sy1 {
            continue;
        }
        let sw = strip.w;
        let x_limit = (w - st.strip_x).min(sw);

        if strip.rel != 0 {
            let alpha_dur = if strip.alpha_to < strip.alpha_from { AT_ALPHA_OUT_MS } else { AT_ALPHA_IN_MS };
            let at = if st.scroll_settled { 1.0 } else { fast_out_slow_in(anim_ms / alpha_dur) };
            let cur_alpha = strip.alpha_from + (strip.alpha_to - strip.alpha_from) * at;
            if cur_alpha <= 0.004 {
                continue;
            }
            let blur_mix = if !strip.trans_blur_mask.is_empty() && !st.scroll_settled {
                fast_out_slow_in(anim_ms / AT_BLUR_TRANS_MS)
            } else {
                1.0
            };
            for sy in sy0..sy1 {
                let py = top + sy;
                let fade = edge_fade(py, h) * cur_alpha;
                let c = st.bg_rows[py as usize];
                let s_off = (sy * sw) as usize;
                let d_off = (py * w + st.strip_x) as usize;
                for sx in 0..x_limit as usize {
                    let v = if blur_mix < 0.999 {
                        let sharp = strip.trans_blur_mask[s_off + sx] as f32;
                        let blurred = strip.mask[s_off + sx] as f32;
                        sharp + (blurred - sharp) * blur_mix
                    } else {
                        strip.mask[s_off + sx] as f32
                    };
                    if v <= 0.5 {
                        continue;
                    }
                    let ta = (v * fade) as u32;
                    if ta > 0 {
                        pixels[d_off + sx] = composite_px(c[0], c[1], c[2], backdrop, ta, false);
                    }
                }
            }
        } else {
            // Active strip: smooth focus-in (blur->sharp, 0.52->1.0) + syllable wave lift & glow + steady translation.
            let focus_t = if st.scroll_settled { 1.0 } else { fast_out_slow_in(anim_ms / AT_ALPHA_IN_MS) };
            let blur_t = if !strip.trans_blur_mask.is_empty() && !st.scroll_settled {
                1.0 - fast_out_slow_in(anim_ms / AT_BLUR_TRANS_MS)
            } else {
                0.0
            };
            let active_alpha = strip.alpha_from + (strip.alpha_to - strip.alpha_from) * focus_t;
            let lift_pad = st.max_lift.ceil() as i32;
            let feather = (30.0 * st.scale).round().max(12.0) as i32;
            let row_waves: Vec<(Vec<f32>, Vec<f32>)> = strip
                .rows
                .iter()
                .map(|r| {
                    let mut lifts = vec![0.0f32; x_limit as usize];
                    let mut glows = vec![0.0f32; x_limit as usize];
                    for cs in &r.spans {
                        let norm = span_lift(pos_ms, cs.start_ms, cs.end_ms);
                        if norm <= 0.005 {
                            continue;
                        }
                        let l = norm * st.max_lift;
                        let c0 = cs.x0.max(0) as usize;
                        let c1 = cs.x1.min(x_limit) as usize;
                        if c0 < c1 {
                            for c in &mut lifts[c0..c1] {
                                *c = c.max(l);
                            }
                        }
                        let g0 = (cs.x0 - feather).max(0);
                        let g1 = (cs.x1 + feather).min(x_limit);
                        for gx in g0..g1 {
                            let t = if gx < cs.x0 {
                                (cs.x0 - gx) as f32 / feather as f32
                            } else if gx >= cs.x1 {
                                (gx - cs.x1 + 1) as f32 / feather as f32
                            } else {
                                0.0
                            };
                            let c = (t.clamp(0.0, 1.0) * std::f32::consts::FRAC_PI_2).cos();
                            let g = norm * c * c;
                            let slot = &mut glows[gx as usize];
                            if g > *slot {
                                *slot = g;
                            }
                        }
                    }
                    (lifts, glows)
                })
                .collect();

            for sy in sy0..sy1 {
                let py = top + sy;
                let fade = edge_fade(py, h) * active_alpha;
                let c = st.bg_rows[py as usize];
                let s_off = (sy * sw) as usize;
                let d_off = (py * w + st.strip_x) as usize;

                // Find owning row (including upward lift headroom above row.top).
                let row_match = strip.rows.iter().enumerate().find_map(|(ri, r)| {
                    if sy >= r.top - lift_pad && sy < r.top + strip.row_height {
                        Some((ri, r, r.fill_x(sung)))
                    } else {
                        None
                    }
                });
                // Glow can extend into the blur padding above/below the row.
                let glow_match = row_match.or_else(|| {
                    strip.rows.iter().enumerate().find_map(|(ri, r)| {
                        if sy >= r.top - strip.pad && sy < r.top + strip.row_height + strip.pad {
                            Some((ri, r, r.fill_x(sung)))
                        } else {
                            None
                        }
                    })
                });

                for sx in 0..x_limit as usize {
                    let idx = s_off + sx;
                    let tm = if strip.trans_mask.is_empty() { 0 } else { strip.trans_mask[idx] };
                    let mut a = 0.0f32;
                    if let Some((ri, r, fill)) = row_match {
                        let lift = row_waves[ri].0[sx];
                        let m_sharp = if lift > 0.01 {
                            sample_y(&strip.mask, sw as usize, r.top, (r.top + strip.row_height).min(strip.h), sx, sy as f32 + lift)
                        } else if sy >= r.top {
                            strip.mask[idx] as f32
                        } else {
                            0.0
                        };
                        let m = if blur_t > 0.005 {
                            let m_blur = strip.trans_blur_mask[idx] as f32;
                            m_sharp + (m_blur - m_sharp) * blur_t
                        } else {
                            m_sharp
                        };
                        if m > 0.0 {
                            let lit = ((fill - sx as f32) / edge + 0.5).clamp(0.0, 1.0);
                            // While arriving from inactive (blur_t > 0), start from uniform brightness and blend into karaoke unsung.
                            let base_unsung = AT_UNSUNG + (1.0 - AT_UNSUNG) * (1.0 - focus_t) * 0.65;
                            a = m * (base_unsung + (1.0 - base_unsung) * lit);
                        }
                    } else if blur_t > 0.005 {
                        let m_blur = strip.trans_blur_mask[idx] as f32;
                        if m_blur > 0.0 {
                            a = m_blur * blur_t;
                        }
                    }
                    if let Some((ri, _, _)) = glow_match {
                        let gw = row_waves[ri].1[sx];
                        if gw > 0.005 {
                            let glift = gw * st.max_lift;
                            let gm = if glift > 0.01 {
                                sample_y(&strip.glow_mask, sw as usize, 0, strip.h, sx, sy as f32 + glift)
                            } else {
                                strip.glow_mask[idx] as f32
                            };
                            if gm > 0.0 {
                                a = (a + gm * AT_GLOW_ALPHA * gw).min(255.0);
                            }
                        }
                    }
                    if tm > 0 {
                        a = a.max(tm as f32 * AT_TRANS_ALPHA);
                    }
                    let ta = (a * fade) as u32;
                    if ta > 0 {
                        pixels[d_off + sx] = composite_px(c[0], c[1], c[2], backdrop, ta, false);
                    }
                }
            }
        }
    }
}

/// Draws 3 anti-aliased breathing instrumental dots (`• • •`), matching ArchiveTune KaraokeBreathingDots.
fn draw_dots(
    pixels: &mut [u32],
    w: i32,
    h: i32,
    cx0: f32,
    cy: f32,
    r: f32,
    gap: f32,
    pos_ms: f32,
    solo_ms: u32,
    bg_rows: Option<&[[u8; 3]]>,
    backdrop: u32,
    light: bool,
) {
    let progress = if solo_ms > 0 { (pos_ms / solo_ms as f32).clamp(0.0, 1.0) } else { -1.0 };
    for k in 0..3 {
        let cx = cx0 + gap * k as f32;
        let phase = (pos_ms * 0.0042 - k as f32 * 0.85).sin();
        let (alpha, rk) = if progress >= 0.0 {
            let seg = ((progress * 3.0) - k as f32).clamp(0.0, 1.0);
            let a = (0.28 + 0.72 * seg + 0.06 * phase).clamp(0.20, 1.0);
            let rad = r * (0.94 + 0.12 * seg + 0.04 * phase);
            (a, rad)
        } else {
            let wave = 0.5 + 0.5 * phase;
            (0.28 + 0.68 * wave, r * (0.92 + 0.12 * wave))
        };
        let x0 = ((cx - rk - 1.5).floor() as i32).max(0);
        let x1 = ((cx + rk + 1.5).ceil() as i32).min(w - 1);
        let y0 = ((cy - rk - 1.5).floor() as i32).max(0);
        let y1 = ((cy + rk + 1.5).ceil() as i32).min(h - 1);
        for py in y0..=y1 {
            let dy = py as f32 - cy;
            let bg = bg_rows.map(|rows| rows[py as usize]).unwrap_or([0, 0, 0]);
            for px in x0..=x1 {
                let dx = px as f32 - cx;
                let dist = (dx * dx + dy * dy).sqrt();
                let cov = (rk + 0.5 - dist).clamp(0.0, 1.0);
                if cov > 0.0 {
                    let ta = (cov * alpha * 255.0) as u32;
                    let idx = (py * w + px) as usize;
                    pixels[idx] = composite_px(bg[0], bg[1], bg[2], backdrop, ta, light);
                }
            }
        }
    }
}

impl Drop for Canvas {
    fn drop(&mut self) {
        unsafe {
            SelectObject(self.dc, self.old_bitmap);
            DeleteObject(self.bitmap);
            DeleteDC(self.dc);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn karaoke_position() {
        let line = Line::parse("17\t0\t0\t0\t100,0 300,2 300,3 500,5\tаб вг\t").unwrap();
        assert_eq!(line.sung(50.0), (0.0, false));
        assert_eq!(line.sung(200.0), (1.0, false));
        assert_eq!(line.sung(400.0), (4.0, false));
        assert_eq!(line.sung(500.0), (f32::MAX, true));
        assert!(line.archive.is_none());
        assert!(Line::parse("").is_none());

        let edges = [10, 20, 30, 40, 50];
        assert_eq!(wrap(&line.text, &edges, 50), [(0, 5)]);
        assert_eq!(wrap(&line.text, &edges, 25), [(0, 2), (3, 5)]);
        let row = TextRow { translation: false, first: 3, left: 100, top: 0, edges: vec![10, 20], spans: vec![] };
        assert_eq!((row.fill_x(3.0), row.fill_x(4.5), row.fill_x(5.0)), (f32::MIN, 115.0, f32::MAX));
    }

    #[test]
    fn archive_payload_and_effects() {
        let payload = "at\x1fD:\\Music\\Alb\x1f4500\x1f3:2\x1e-1\x1fPrev\x1fПоп\x1e0\x1fNow\x1fЗараз\x1e1\x1fNext\x1fДалі";
        let row = format!("150\t0\t1\t50\t0,0 300,3\tNow\tЗараз\t{payload}");
        let line = Line::parse(&row).unwrap();
        let at = line.archive.as_ref().unwrap();
        assert_eq!(at.cover, "D:\\Music\\Alb");
        assert_eq!((at.solo_ms, at.song_seq, at.slot), (4500, 3, 2));
        assert_eq!(at.entries.len(), 3);
        assert_eq!(at.entries[0].rel, -1);
        assert_eq!(at.entries[1].rel, 0);
        assert_eq!(at.entries[2].rel, 1);
        assert!(!line.is_archive_solo());

        // Solo detection when rel=0 has empty text.
        let solo_row = "150\t0\t1\t100\t\t♪\t\tat\x1f\x1f5000\x1f3:-1\x1e0\x1f\x1f\x1e1\x1fNext\x1f";
        assert!(Line::parse(solo_row).unwrap().is_archive_solo());

        // Box blur softens an impulse and keeps zero-radius identity.
        let mut img = vec![0u8; 25];
        img[12] = 255;
        assert_eq!(box_blur(&img, 5, 5, 0), img);
        let blurred = box_blur(&img, 5, 5, 1);
        assert!(blurred[12] > 0 && blurred[12] < 255);
        assert!(blurred[11] > 0 && blurred[7] > 0);

        // Cover tint produces dark-to-darker gradient preserving hue.
        let grad = gradient_from_rgb([200, 30, 60]);
        assert!(grad[0][0] > grad[0][1] && grad[0][0] > grad[1][0] && grad[1][0] > grad[2][0]);

        // Syllable lift rises smoothly to peak and settles back to 0.
        assert_eq!(span_lift(0.0, 100.0, 300.0), 0.0);
        let rising = span_lift(200.0, 100.0, 300.0);
        let peak = span_lift(300.0, 100.0, 300.0);
        let falling = span_lift(470.0, 100.0, 300.0);
        assert!(rising > 0.4 && rising < 0.6 && (peak - 1.0).abs() < 1e-4 && falling > 0.0 && falling < peak);
        assert_eq!(span_lift(700.0, 100.0, 300.0), 0.0);
        // "мама спить" -> "ма" [0..2), "ма" [2..4), "спить" [5..10).
        let u16s: Vec<u16> = "мама спить".encode_utf16().collect();
        let edges: Vec<i32> = (1..=10).map(|i| i * 10).collect();
        let syls = build_syllable_spans(&u16s, 0, 10, &edges, &[(0.0, 0.0), (1000.0, 10.0)]);
        assert_eq!(syls.len(), 3);
        assert_eq!((syls[0].x0, syls[0].x1), (10, 30));
        assert_eq!((syls[1].x0, syls[1].x1), (30, 50));
        assert_eq!((syls[2].x0, syls[2].x1), (60, 110));
    }
}
