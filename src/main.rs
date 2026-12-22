//! Karaoke line in the free space of the taskbar or over the whole primary screen.
//! Stdin rows: `font size \t max width, 0 for all free space \t 1 for full screen \t ms since line start \t ms,char ms,char ... \t text \t translation`.
//! An empty row hides it, EOF exits.
//! Stdout: `toggle` when the user clicks the text, clicks the cross or presses Esc on the full screen.
#![windows_subsystem = "windows"]

use std::cell::RefCell;
use std::io::{BufRead, Write};
use std::mem::{size_of, zeroed};
use std::ptr::{null, null_mut};
use std::sync::Mutex;
use std::time::Instant;
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Gdi::*;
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
/// Opacity of the part that is not sung yet.
const UNSUNG: f32 = 0.45;
/// Opacity of the full screen background, 0-255.
const BACKDROP: u32 = 215;

static ROW: Mutex<String> = Mutex::new(String::new());
thread_local! { static STATE: RefCell<State> = const { RefCell::new(State { line: None, canvas: None, cross: None, cross_hwnd: null_mut() }) }; }

struct State {
    line: Option<Line>,
    canvas: Option<Canvas>,
    /// The close button of the full screen, a window of its own because the text lets clicks through.
    cross: Option<Canvas>,
    cross_hwnd: HWND,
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
}

impl Line {
    fn parse(row: &str) -> Option<Line> {
        let mut parts = row.splitn(7, '\t');
        let size = parts.next()?.parse().ok()?;
        let max_width = parts.next()?.parse().ok()?;
        let screen = parts.next()? == "1";
        let offset_ms = parts.next()?.parse().ok()?;
        let points = parts.next()?.split(' ').filter_map(|p| {
            let (ms, index) = p.split_once(',')?;
            Some((ms.parse().ok()?, index.parse().ok()?))
        });
        Some(Line {
            size,
            max_width,
            screen,
            offset_ms,
            points: points.collect(),
            started: Instant::now(),
            text: parts.next()?.encode_utf16().collect(),
            translation: parts.next()?.encode_utf16().collect(),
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

/// One wrapped row: the first character, its place and the right edge of each character.
struct TextRow {
    translation: bool,
    first: usize,
    left: i32,
    top: i32,
    edges: Vec<i32>,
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
                s.canvas = Canvas::new(line, place, scale);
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
                s.cross = line.and_then(|l| Canvas::new(&l, (screen.right - side, 0, side, side, false), scale));
                if let Some(cross) = &mut s.cross {
                    // A visible background makes the whole square clickable.
                    cross.backdrop = 128;
                    cross.paint(cross_hwnd, f32::MAX);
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
            let (sung, done) = line.sung(line.offset_ms + line.started.elapsed().as_secs_f32() * 1000.0);
            canvas.paint(hwnd, sung);
            done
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

struct Canvas {
    /// Left, top, width, height, light theme.
    place: (i32, i32, i32, i32, bool),
    dc: HDC,
    bitmap: HBITMAP,
    old_bitmap: HGDIOBJ,
    bits: *mut u32,
    /// Text coverage of each pixel.
    mask: Vec<u8>,
    rows: Vec<TextRow>,
    row_height: i32,
    /// Opacity behind the text, 0-255.
    backdrop: u32,
    /// Translation characters per original character.
    translation_ratio: f32,
    painted: Option<f32>,
}

impl Canvas {
    unsafe fn new(line: &Line, place: (i32, i32, i32, i32, bool), scale: f32) -> Option<Canvas> {
        unsafe {
            let (_, _, w, h, _) = place;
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

            let (pad, max_height) = if line.screen { (w / 12, h * 3 / 4) } else { ((8.0 * scale) as i32, h) };
            let width = w - 2 * pad;
            let (mut rows, mut row_height) = (vec![], 0);
            // Largest font whose wrapped text fits.
            // shortcut: text that does not fit at MIN_FONT is clipped, scroll the rows if such lines appear.
            for size in (MIN_FONT.min(line.size)..=line.size).rev() {
                let font = CreateFontW(
                    -(size as f32 * scale) as i32, 0, 0, 0, FW_NORMAL as i32, 0, 0, 0,
                    DEFAULT_CHARSET as u32, OUT_DEFAULT_PRECIS as u32, CLIP_DEFAULT_PRECIS as u32,
                    ANTIALIASED_QUALITY as u32, 0, w!("Fira Sans Condensed Medium"),
                );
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
                        rows.push(TextRow { translation, first: a, left, top: row_height * rows.len() as i32, edges });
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
            Some(Canvas { place, dc, bitmap, old_bitmap, bits, mask, rows, row_height, backdrop: if line.screen { BACKDROP } else { 0 }, translation_ratio, painted: None })
        }
    }

    unsafe fn paint(&mut self, hwnd: HWND, sung: f32) {
        let old = self.painted.replace(sung);
        let (x, y, w, h, light) = self.place;
        let pixels = unsafe { std::slice::from_raw_parts_mut(self.bits, (w * h) as usize) };
        let edge = self.row_height as f32 / 2.0;
        let mut dirty = RECT { left: w, top: h, right: 0, bottom: 0 };
        if old.is_none() {
            pixels.fill(self.backdrop << 24);
            dirty = RECT { left: 0, top: 0, right: w, bottom: h };
        }
        for row in &self.rows {
            // The translation fills in step with the original.
            let fill_at = |sung: f32| row.fill_x(if row.translation { sung * self.translation_ratio } else { sung });
            let fill = fill_at(sung);
            // Repaint only the columns the edge has passed: a full screen is too big for every frame.
            let (from, to) = match old.map(fill_at) {
                None => (0, w),
                Some(old) if old == fill => continue,
                Some(old) => ((old.min(fill) - edge).max(0.0) as i32, (old.max(fill) + edge + 1.0).min(w as f32) as i32),
            };
            let bottom = (row.top + self.row_height).min(h);
            let text = row.left..row.left + row.edges.last().unwrap_or(&0);
            for py in row.top..bottom {
                for px in from..to {
                    let i = (py * w + px) as usize;
                    let lit = ((fill - px as f32) / edge + 0.5).clamp(0.0, 1.0);
                    let a = (self.mask[i] as f32 * (UNSUNG + (1.0 - UNSUNG) * lit)) as u32;
                    // Premultiplied black or white text over the black backdrop.
                    // Alpha 0 lets clicks through, so gaps between letters get at least 1.
                    let alpha = (a + self.backdrop * (255 - a) / 255).max(text.contains(&px) as u32);
                    pixels[i] = alpha << 24 | if light { 0 } else { a * 0x01_0101 };
                }
            }
            dirty.left = dirty.left.min(from);
            dirty.right = dirty.right.max(to);
            dirty.top = dirty.top.min(row.top);
            dirty.bottom = dirty.bottom.max(bottom);
        }
        if dirty.left >= dirty.right {
            return;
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
        assert!(Line::parse("").is_none());

        let edges = [10, 20, 30, 40, 50];
        assert_eq!(wrap(&line.text, &edges, 50), [(0, 5)]);
        assert_eq!(wrap(&line.text, &edges, 25), [(0, 2), (3, 5)]);
        let row = TextRow { translation: false, first: 3, left: 100, top: 0, edges: vec![10, 20] };
        assert_eq!((row.fill_x(3.0), row.fill_x(4.5), row.fill_x(5.0)), (f32::MIN, 115.0, f32::MAX));
    }
}
