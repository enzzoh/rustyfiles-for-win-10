//! The thin Win32 layer of the snip overlay: turns a toolkit window into a borderless topmost cover of one monitor and keeps it there.
//! Modelled on the desktop cover (`desktop/cover.rs`), whose lessons are kept: the toolkit's pop-up keeps an invisible resize frame that
//! makes its outer rectangle larger than its client area, and the toolkit sets a window's size again at moments of its own (after a
//! menu closed, on a change of scale), so the window's procedure holds the rectangle it was placed at.
//!
//! What it changes: only windows of this process (every function asks `is_ours` first). What it does not do: it never activates a
//! window (but for [`take_pointer`], over a game), and it never touches a window of Explorer or of any other program.
//!
//! NOTHING OF THE SNIP TAKES THE FOREGROUND (`WS_EX_NOACTIVATE` on the overlays, the toolbar and the notice). Two reasons: a window that
//! is clicked is raised above the other topmost windows, which would put an overlay over its own toolbar; and the program the user
//! was in keeps the keyboard, so cancelling and finishing give it back with nothing to restore. Escape is therefore not read from a
//! focused window: `escape.rs` takes that one key with a hook while the overlay is up (so that it does not also reach the program
//! underneath), and [`escape_down`] is the fallback that only looks at the keyboard's state when the hook could not be installed.
//!
//! THE WINDOW'S OWN ANSWER TO A CLICK. The toolkit (the pinned gpui-pre-windows fork) answers `WM_MOUSEACTIVATE` with `MA_ACTIVATE` for
//! every window, on purpose. An explicit answer like that is not something `WS_EX_NOACTIVATE` is known to override, so the style alone
//! is not trusted: the procedure put in front of every window of the snip (the overlays, the toolbar and the notice) answers
//! `MA_NOACTIVATE` itself ([`no_activate_reply`]). The click is still delivered; it just does not change the foreground window or raise
//! the window inside the topmost band over its own toolbar. The dock's islands and the desktop cover do the same for the same reason.
//!
//! COMPILED, UNIT-TESTED FOR WHAT IS PURE, NEVER RUN against a real window in this increment: the live test is the lead's.

use std::sync::{Arc, Mutex};

use super::geom::Pt;

use rf_core::desktop::geom::Rect;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Graphics::Dwm::{
    DWMNCRP_DISABLED, DWMWA_BORDER_COLOR, DWMWA_COLOR_NONE, DWMWA_EXCLUDED_FROM_PEEK, DWMWA_NCRENDERING_POLICY, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_DONOTROUND,
    DwmSetWindowAttribute,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CallWindowProcW, CreateCursor, DefWindowProcW, GCL_STYLE, HCURSOR, HTCLIENT, SetCursor, WM_SETCURSOR, GWL_EXSTYLE, GWL_STYLE, GWLP_WNDPROC, GetClassLongPtrW, GetWindowLongPtrW, HWND_TOPMOST, SET_WINDOW_POS_FLAGS, SWP_FRAMECHANGED,
    SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOOWNERZORDER, SWP_NOSIZE, SWP_NOZORDER, SWP_SHOWWINDOW, SetClassLongPtrW, SetWindowLongPtrW, SetWindowPos, WINDOWPOS, WM_MOUSEACTIVATE,
    WM_NCDESTROY, WM_WINDOWPOSCHANGING, WNDPROC, WS_CLIPCHILDREN, WS_CLIPSIBLINGS, WS_EX_APPWINDOW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_POPUP,
};

/// `CS_DROPSHADOW`: the window class asks for a shadow around its windows (the toolkit's class may).
const CS_DROPSHADOW: usize = 0x0002_0000;

fn hwnd_of(h: isize) -> HWND {
    HWND(h as *mut _)
}

/// One overlay window the procedure knows.
struct Held {
    hwnd: isize,
    /// The procedure the toolkit had.
    prev: isize,
    /// The outer rectangle the window is to have, once placed.
    want: Option<Rect>,
    /// An overlay: the pointer shown over it ([`cross_cursor`]); 0 for the toolbar and the notice, which keep the toolkit's.
    cross: isize,
    /// Shared by the full-screen overlays of just this snip. Small windows keep normal hover events.
    moves: Option<Arc<DragMoves>>,
}

/// One pending position for the next frame. The first move goes through GPUI to request a
/// frame. Faster mice can then replace that point without doing layout or dispatching more events.
/// Taking it reopens normal delivery, so a stationary pointer never starts a polling loop.
#[derive(Default)]
pub struct DragMoves(Mutex<Option<Pt>>);

impl DragMoves {
    /// True when the caller needs to schedule a frame.
    pub fn queue(&self, point: Pt) -> bool {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).replace(point).is_none()
    }

    pub fn take(&self) -> Option<Pt> {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).take()
    }

    fn replace_pending(&self, origin: Rect, msg: u32, wp: WPARAM, lp: LPARAM) -> bool {
        use windows::Win32::System::SystemServices::MK_LBUTTON;
        use windows::Win32::UI::WindowsAndMessaging::WM_MOUSEMOVE;
        if msg != WM_MOUSEMOVE || wp.0 & MK_LBUTTON.0 as usize == 0 {
            return false;
        }
        let mut pending = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if pending.is_none() {
            return false;
        }
        // WM_MOUSEMOVE packs signed physical client coordinates, including moves outside capture.
        let x = lp.0 as i16 as i32;
        let y = (lp.0 >> 16) as i16 as i32;
        *pending = Some((origin.left + x, origin.top + y));
        true
    }
}

static HELD: Mutex<Vec<Held>> = Mutex::new(Vec::new());

fn held() -> std::sync::MutexGuard<'static, Vec<Held>> {
    HELD.lock().unwrap_or_else(|p| p.into_inner())
}

/// Whether the window belongs to this process.
pub fn is_ours(hwnd: isize) -> bool {
    use windows::Win32::System::Threading::GetCurrentProcessId;
    use windows::Win32::UI::WindowsAndMessaging::GetWindowThreadProcessId;
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(hwnd_of(hwnd), Some(&mut pid)) };
    pid != 0 && pid == unsafe { GetCurrentProcessId() }
}

/// What a size or position about to be applied becomes: nothing changes when the window has no place yet or the change does not touch
/// the rectangle; otherwise the rectangle is the window's own place, whatever was asked.
pub fn guarded_rect(want: Option<Rect>, moves: bool, sizes: bool, asked: Rect) -> Option<Rect> {
    let want = want?;
    ((moves || sizes) && asked != want).then_some(want)
}

/// `MA_NOACTIVATE`: the reply to `WM_MOUSEACTIVATE` that keeps a click from activating the window but still delivers it.
const MA_NOACTIVATE: isize = 3;

/// The reply a window of the snip gives to a message itself, before the toolkit's procedure sees it. The toolkit answers
/// `WM_MOUSEACTIVATE` with `MA_ACTIVATE`; this is the one message whose answer is taken out of its hands.
pub fn no_activate_reply(msg: u32) -> Option<isize> {
    (msg == WM_MOUSEACTIVATE).then_some(MA_NOACTIVATE)
}

unsafe extern "system" fn overlay_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let key = hwnd.0 as isize;
    // (the lock is held for a lookup only: a call out of here can come back in, for the same window)
    let prev = {
        let windows = held();
        let entry = windows.iter().find(|h| h.hwnd == key);
        if let Some(Held { want: Some(rect), moves: Some(moves), .. }) = entry {
            if moves.replace_pending(*rect, msg, wp, lp) {
                return LRESULT(0);
            }
        }
        entry.map(|h| h.prev)
    };
    let Some(prev) = prev else { return unsafe { DefWindowProcW(hwnd, msg, wp, lp) } };
    if let Some(reply) = no_activate_reply(msg) {
        return LRESULT(reply);
    }
    // The toolkit's cross cursor was not put up on these windows (they never become active, 2026-12-14), so it is done here.
    if msg == WM_SETCURSOR && (lp.0 & 0xFFFF) as u32 == HTCLIENT {
        let cross = held().iter().find(|h| h.hwnd == key).map_or(0, |h| h.cross);
        if cross != 0 {
            unsafe {
                SetCursor(Some(HCURSOR(cross as *mut _)));
            }
            return LRESULT(1);
        }
    }
    match msg {
        WM_WINDOWPOSCHANGING => {
            let pos = lp.0 as *mut WINDOWPOS;
            if !pos.is_null() {
                // SAFETY: for this message `lParam` points at the WINDOWPOS the system is about to apply
                let pos = unsafe { &mut *pos };
                let want = held().iter().find(|h| h.hwnd == key).and_then(|h| h.want);
                let (moves, sizes) = (pos.flags.0 & SWP_NOMOVE.0 == 0, pos.flags.0 & SWP_NOSIZE.0 == 0);
                let (x, y) = if moves { (pos.x, pos.y) } else { want.map_or((pos.x, pos.y), |w| (w.left, w.top)) };
                let (cx, cy) = if sizes { (pos.cx, pos.cy) } else { want.map_or((pos.cx, pos.cy), |w| (w.width(), w.height())) };
                if let Some(w) = guarded_rect(want, moves, sizes, Rect::new(x, y, x + cx, y + cy)) {
                    pos.x = w.left;
                    pos.y = w.top;
                    pos.cx = w.width();
                    pos.cy = w.height();
                    pos.flags = SET_WINDOW_POS_FLAGS(pos.flags.0 & !(SWP_NOMOVE.0 | SWP_NOSIZE.0));
                }
            }
        }
        WM_NCDESTROY => {
            held().retain(|h| h.hwnd != key);
        }
        _ => {}
    }
    // SAFETY: `prev` is what `SetWindowLongPtrW(GWLP_WNDPROC)` returned for this very window
    unsafe { CallWindowProcW(std::mem::transmute::<isize, WNDPROC>(prev), hwnd, msg, wp, lp) }
}

/// The style of an overlay: a plain pop-up, no caption and no sizing frame.
pub const OVERLAY_STYLE: u32 = WS_POPUP.0 | WS_CLIPSIBLINGS.0 | WS_CLIPCHILDREN.0;

/// The extended style after the change: a tool window (no taskbar button, not in Alt+Tab), without the app-window bit, and "never
/// activate" (see the top of the file).
pub fn overlay_ex_style(ex: u32) -> u32 {
    (ex | WS_EX_TOOLWINDOW.0 | WS_EX_NOACTIVATE.0) & !WS_EX_APPWINDOW.0
}

/// Turns a window that has been created and not yet shown into an overlay window: its style, its look, its procedure. Must run on the
/// thread that owns the window. Does not move, show or activate it; [`place`] does. Can be called again.
pub fn prepare(hwnd: isize) -> anyhow::Result<()> {
    prepare_overlay(hwnd, None)
}

/// Prepare a screen overlay with one shared slot for all monitors' pending drag moves.
pub fn prepare_with_moves(hwnd: isize, moves: Arc<DragMoves>) -> anyhow::Result<()> {
    prepare_overlay(hwnd, Some(moves))
}

fn prepare_overlay(hwnd: isize, moves: Option<Arc<DragMoves>>) -> anyhow::Result<()> {
    let h = hwnd_of(hwnd);
    if !crate::window::exists(hwnd) {
        anyhow::bail!("{hwnd:#x} is not a window");
    }
    if !is_ours(hwnd) {
        anyhow::bail!("{hwnd:#x} is not a window of this process");
    }
    unsafe {
        SetWindowLongPtrW(h, GWL_STYLE, OVERLAY_STYLE as isize);
        let ex = GetWindowLongPtrW(h, GWL_EXSTYLE) as u32;
        SetWindowLongPtrW(h, GWL_EXSTYLE, overlay_ex_style(ex) as isize);
        let _ = SetWindowPos(h, None, 0, 0, 0, 0, SWP_FRAMECHANGED | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE);
        let class_style = GetClassLongPtrW(h, GCL_STYLE);
        if class_style & CS_DROPSHADOW != 0 {
            SetClassLongPtrW(h, GCL_STYLE, (class_style & !CS_DROPSHADOW) as isize);
        }
        let set = |attr, value: u32| {
            if let Err(e) = DwmSetWindowAttribute(h, attr, &value as *const u32 as *const _, size_of::<u32>() as u32) {
                log::debug!("snip: DWM attribute {attr:?} not set on {hwnd:#x}: {e}");
            }
        };
        set(DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_DONOTROUND.0 as u32);
        set(DWMWA_BORDER_COLOR, DWMWA_COLOR_NONE);
        set(DWMWA_NCRENDERING_POLICY, DWMNCRP_DISABLED.0 as u32);
        // Aero Peek hides the other windows to show the desktop: the overlay must not be one of the things it looks through
        set(DWMWA_EXCLUDED_FROM_PEEK, 1);
        install_proc(hwnd)?;
    }
    let dpi = unsafe { windows::Win32::UI::HiDpi::GetDpiForWindow(h) }.max(96) as i32;
    let cross = cross_cursor((CROSS_ARM * dpi + 48) / 96);
    if let Some(h) = held().iter_mut().find(|h| h.hwnd == hwnd) {
        h.cross = cross;
        h.moves = moves;
    }
    Ok(())
}

/// Length of the cross's arms at 100 %, px.
const CROSS_ARM: i32 = 11;

/// The two masks of the cross (AND, XOR; one bit a pixel) and the side of its square: a white line with a dark edge on both sides, which
/// shows on any colour. Windows' own cross inverts what is under it and could not be seen on white (a user, 2026-12-14).
fn cross_masks(arm: i32) -> (i32, Vec<u8>, Vec<u8>) {
    let c = arm + 1;
    // (whole 32-pixel steps: a row of a mask is a whole number of words)
    let side = (2 * c + 1 + 31) / 32 * 32;
    let (mut and, mut xor) = (vec![0xFFu8; (side * side / 8) as usize], vec![0u8; (side * side / 8) as usize]);
    for y in 0..=2 * c {
        for x in 0..=2 * c {
            let (dx, dy) = ((x - c).abs(), (y - c).abs());
            let (at, bit) = ((y * side / 8 + x / 8) as usize, 0x80u8 >> (x % 8));
            if dx.min(dy) <= 1 {
                and[at] &= !bit;
            }
            if dx.min(dy) == 0 && dx.max(dy) <= arm {
                xor[at] |= bit;
            }
        }
    }
    (side, and, xor)
}

/// The cross as a real cursor. It was drawn in the overlay before, and so came a frame or more behind the pointer whenever a game kept
/// the graphics card busy; Windows moves a cursor by itself. Made once for each size and kept. 0 when Windows refused (the toolkit's
/// pointer stays).
fn cross_cursor(arm: i32) -> isize {
    static MADE: Mutex<Vec<(i32, isize)>> = Mutex::new(Vec::new());
    let mut made = MADE.lock().unwrap_or_else(|p| p.into_inner());
    if let Some(&(_, cursor)) = made.iter().find(|m| m.0 == arm) {
        return cursor;
    }
    let (side, and, xor) = cross_masks(arm);
    // SAFETY: both masks are `side` x `side` pixels of one bit, rows of whole words
    match unsafe { CreateCursor(None, arm + 1, arm + 1, side, side, and.as_ptr().cast(), xor.as_ptr().cast()) } {
        Ok(c) => {
            made.push((arm, c.0 as isize));
            c.0 as isize
        }
        Err(e) => {
            log::warn!("snip: the cross pointer could not be made: {e}");
            0
        }
    }
}

/// Puts the snip's procedure in front of the toolkit's on this window, once (it answers a click's activation itself, and the overlays'
/// guard holds their rectangle). A second call finds it there and does nothing.
fn install_proc(hwnd: isize) -> anyhow::Result<()> {
    if held().iter().any(|c| c.hwnd == hwnd) {
        return Ok(());
    }
    let old = unsafe { SetWindowLongPtrW(hwnd_of(hwnd), GWLP_WNDPROC, overlay_proc as *const () as usize as isize) };
    if old == 0 {
        anyhow::bail!("the window procedure of {hwnd:#x} could not be replaced");
    }
    held().push(Held { hwnd, prev: old, want: None, cross: 0, moves: None });
    Ok(())
}

/// Places the window exactly over `monitor` (device px) above every other window, topmost, and shows it without activating it.
/// Returns false when Windows refused.
pub fn place(hwnd: isize, monitor: Rect) -> bool {
    if !is_ours(hwnd) {
        return false;
    }
    // (the procedure's guard is told the new place first, or it would hold the window at the old one)
    if let Some(c) = held().iter_mut().find(|c| c.hwnd == hwnd) {
        c.want = Some(monitor);
    }
    let o = crate::desktop::cover::outer_for_client(monitor, crate::dock::panel::frame_insets(hwnd));
    unsafe { SetWindowPos(hwnd_of(hwnd), Some(HWND_TOPMOST), o.left, o.top, o.width().max(1), o.height().max(1), SWP_NOACTIVATE | SWP_NOOWNERZORDER | SWP_SHOWWINDOW).is_ok() }
}

/// Makes a small window of the toolkit (the toolbar, the notice) one that is never activated, by its style and by its own answer to a
/// click, and has no taskbar button. Its look, its corners and its size stay the toolkit's. Must run on the window's thread, before it
/// is shown. Can be called again. False when the window is not ours or its procedure could not be put in front.
pub fn prepare_small(hwnd: isize) -> bool {
    if !is_ours(hwnd) {
        return false;
    }
    let h = hwnd_of(hwnd);
    unsafe {
        let ex = GetWindowLongPtrW(h, GWL_EXSTYLE) as u32;
        SetWindowLongPtrW(h, GWL_EXSTYLE, overlay_ex_style(ex) as isize);
        let _ = SetWindowPos(h, None, 0, 0, 0, 0, SWP_FRAMECHANGED | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE);
    }
    // (the guard of the procedure has no place for this window, so it leaves its size and position to the toolkit)
    match install_proc(hwnd) {
        Ok(()) => true,
        Err(e) => {
            log::warn!("snip: {e:#}");
            false
        }
    }
}

/// The foreground window now (0 when there is none, which also happens for a moment while the foreground changes hands).
pub fn foreground() -> isize {
    unsafe { windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow() }.0 as isize
}

/// The virtual screen's rectangle and the number of monitors, as one value: it differs after a monitor was plugged, unplugged or moved
/// and is cheap enough to ask every few milliseconds (two metrics, no enumeration).
pub fn screen_signature() -> [i32; 5] {
    use windows::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_CMONITORS, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN};
    unsafe {
        [GetSystemMetrics(SM_XVIRTUALSCREEN), GetSystemMetrics(SM_YVIRTUALSCREEN), GetSystemMetrics(SM_CXVIRTUALSCREEN), GetSystemMetrics(SM_CYVIRTUALSCREEN), GetSystemMetrics(SM_CMONITORS)]
    }
}

/// The pointer's place in the virtual screen (device pixels).
pub fn cursor() -> Option<(i32, i32)> {
    let mut p = windows::Win32::Foundation::POINT::default();
    unsafe { windows::Win32::UI::WindowsAndMessaging::GetCursorPos(&mut p) }.ok().map(|()| (p.x, p.y))
}

/// Whether the pointer is over the window `hwnd` at this moment (both in device pixels of the virtual screen).
pub fn cursor_over(hwnd: isize) -> bool {
    let mut r = windows::Win32::Foundation::RECT::default();
    let h = windows::Win32::Foundation::HWND(hwnd as *mut core::ffi::c_void);
    if unsafe { windows::Win32::UI::WindowsAndMessaging::GetWindowRect(h, &mut r) }.is_err() {
        return false;
    }
    cursor().is_some_and(|(x, y)| x >= r.left && x < r.right && y >= r.top && y < r.bottom)
}

/// Whether Escape is down at this moment, whichever window has the keyboard. It looks at the one key, and only while an overlay is up;
/// it records nothing.
pub fn escape_down() -> bool {
    use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_ESCAPE};
    let state = unsafe { GetAsyncKeyState(VK_ESCAPE.0 as i32) };
    state as u16 & 0x8000 != 0
}

/// GetAsyncKeyState reads physical buttons, including when Windows has swapped them.
pub fn primary_down() -> bool {
    use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_LBUTTON, VK_RBUTTON};
    use windows::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_SWAPBUTTON};
    let key = if unsafe { GetSystemMetrics(SM_SWAPBUTTON) } != 0 { VK_RBUTTON } else { VK_LBUTTON };
    unsafe { GetAsyncKeyState(key.0 as i32) < 0 }
}

/// Where the window is now (outer rectangle), for the check that it came out where it was placed.
pub fn rect_of(hwnd: isize) -> Option<Rect> {
    let mut r = windows::Win32::Foundation::RECT::default();
    unsafe { windows::Win32::UI::WindowsAndMessaging::GetWindowRect(hwnd_of(hwnd), &mut r) }.ok()?;
    Some(Rect::new(r.left, r.top, r.right, r.bottom))
}

/// Places a small window (the toolbar, the notice) at `r` above everything without activating it. It has its own style from the
/// toolkit; only its place and its z-order are set.
pub fn place_small(hwnd: isize, r: Rect) -> bool {
    if !is_ours(hwnd) {
        return false;
    }
    unsafe { SetWindowPos(hwnd_of(hwnd), Some(HWND_TOPMOST), r.left, r.top, r.width().max(1), r.height().max(1), SWP_NOACTIVATE | SWP_NOOWNERZORDER | SWP_SHOWWINDOW).is_ok() }
}

/// Takes the mouse from the game in front: `hwnd`, a window of the snip, comes to the front, and the part of the screen the game kept
/// the pointer in is lifted, without waiting for the game to notice.
pub fn take_pointer(hwnd: isize) {
    crate::window::bring_to_front(hwnd);
    if !is_ours(foreground()) {
        log::warn!("snip: Windows did not give the foreground; the game keeps reading the mouse");
    }
    free_pointer();
}

/// Lifts the part of the screen a program has shut the pointer into.
pub fn free_pointer() {
    unsafe {
        let _ = windows::Win32::UI::WindowsAndMessaging::ClipCursor(None);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn packed(x: i16, y: i16) -> LPARAM {
        LPARAM(((y as u16 as u32) << 16 | x as u16 as u32) as isize)
    }

    #[test]
    fn a_burst_of_drag_moves_only_requests_one_frame_and_keeps_the_last_point() {
        let moves = DragMoves::default();
        use windows::Win32::UI::WindowsAndMessaging::{WM_LBUTTONUP, WM_MOUSEMOVE, WM_RBUTTONDOWN};
        let monitor = Rect::new(-1920, -200, 0, 880);
        let drag = |x, y| moves.replace_pending(monitor, WM_MOUSEMOVE, WPARAM(1), packed(x, y));
        assert!(!drag(1, 2), "pass the first move to GPUI");
        assert!(moves.queue((-1919, -198)));
        for x in 2..=2000 {
            assert!(drag(x, 45));
        }
        // Reverse direction across both client edges just before the frame.
        assert!(drag(-12, -5));
        assert!(!moves.replace_pending(monitor, WM_MOUSEMOVE, WPARAM(0), packed(70, 40)));
        assert!(!moves.replace_pending(monitor, WM_RBUTTONDOWN, WPARAM(3), packed(70, 40)));
        assert!(!moves.replace_pending(monitor, WM_LBUTTONUP, WPARAM(0), packed(70, 40)));
        assert_eq!(moves.take(), Some((-1932, -205)));
        assert!(!drag(50, 50));
        assert_eq!(moves.take(), None);
    }

    #[test]
    fn one_drag_can_cross_the_toolbar_and_finish_before_a_frame() {
        use crate::snip::geom::Monitor;
        use crate::snip::model::{Model, Outcome};
        let moves = DragMoves::default();
        let rect = Rect::new(0, 0, 1920, 1080);
        let mut model = Model::new(vec![Monitor { rect, scale: 1.5 }], vec![]);
        model.press((100, 300));
        assert!(moves.queue((400, 230)));
        assert!(!moves.queue((930, 50)), "toolbar shares the outstanding request");
        assert_eq!(moves.take(), Some((930, 50)));
        assert_eq!(model.release((1100, 35)), Outcome::Take(Rect::new(100, 35, 1100, 300)));
        assert_eq!(moves.take(), None, "a late callback cannot move the finished selection");
        assert!(moves.queue((300, 100)), "a new drag can schedule its first frame");
    }

    #[test]
    fn the_overlay_is_a_plain_pop_up_and_a_tool_window_that_is_never_activated() {
        let ex = overlay_ex_style(WS_EX_APPWINDOW.0);
        assert_eq!(ex & WS_EX_TOOLWINDOW.0, WS_EX_TOOLWINDOW.0, "no taskbar button, not in Alt+Tab");
        assert_eq!(ex & WS_EX_APPWINDOW.0, 0);
        assert_eq!(ex & WS_EX_NOACTIVATE.0, WS_EX_NOACTIVATE.0, "a click must not raise it over its own toolbar");
        // and the style of a window that has other bits keeps them
        assert_eq!(overlay_ex_style(0x20) & 0x20, 0x20);
        assert_eq!(OVERLAY_STYLE & WS_POPUP.0, WS_POPUP.0);
    }

    #[test]
    fn a_click_never_activates_a_window_of_the_snip_whatever_the_toolkit_answers() {
        // WM_MOUSEACTIVATE (0x0021) is answered MA_NOACTIVATE (3): the click is delivered, the window is not activated
        assert_eq!(no_activate_reply(WM_MOUSEACTIVATE), Some(3));
        assert_eq!(no_activate_reply(0x0021), Some(3));
        // every other message is the toolkit's
        for msg in [0x0000, 0x0006 /* WM_ACTIVATE */, 0x0007, 0x0201 /* WM_LBUTTONDOWN */, 0x0046 /* WM_WINDOWPOSCHANGING */] {
            assert_eq!(no_activate_reply(msg), None, "{msg:#x}");
        }
    }

    #[test]
    fn the_screen_signature_and_the_foreground_can_be_read() {
        let sig = screen_signature();
        assert!(sig[2] > 0 && sig[3] > 0 && sig[4] >= 1, "{sig:?}");
        assert_eq!(sig, screen_signature(), "steady while nothing is plugged");
        let _ = foreground();
    }

    #[test]
    fn the_cross_is_a_white_line_with_a_dark_edge_and_nothing_around_it() {
        for arm in [11, 14, 17, 22, 33] {
            let (side, and, xor) = cross_masks(arm);
            assert_eq!((and.len(), xor.len()), ((side * side / 8) as usize, (side * side / 8) as usize));
            let bit = |m: &[u8], x: i32, y: i32| m[(y * side / 8 + x / 8) as usize] & (0x80 >> (x % 8)) != 0;
            let c = arm + 1;
            let at = |x, y| (bit(&and, x, y), bit(&xor, x, y));
            let (white, black, clear) = ((false, true), (false, false), (true, false));
            assert_eq!([at(c, c), at(c - arm, c), at(c, c + arm)], [white; 3]);
            assert_eq!([at(c - 1, 0), at(c + 1, 2 * c), at(0, c)], [black; 3], "the edge, at the ends too");
            assert_eq!([at(0, 0), at(c + 2, c + 2), at(side - 1, side - 1)], [clear; 3]);
        }
    }

    #[test]
    fn the_guard_holds_the_rectangle_it_was_placed_at() {
        let want = Some(Rect::new(-1440, -560, 0, 2000));
        // the toolkit resizes it to a different rectangle: held
        assert_eq!(guarded_rect(want, true, true, Rect::new(-1448, -564, 8, 2007)), want);
        // a change that keeps the rectangle (a z-order change alone, or the same rectangle): left alone
        assert_eq!(guarded_rect(want, false, false, Rect::new(0, 0, 10, 10)), None);
        assert_eq!(guarded_rect(want, true, true, Rect::new(-1440, -560, 0, 2000)), None);
        // before the first placement the guard does nothing
        assert_eq!(guarded_rect(None, true, true, Rect::new(0, 0, 10, 10)), None);
    }

    #[test]
    fn nothing_is_changed_on_a_window_that_is_not_ours() {
        // the desktop window of the machine: not a window of this process
        let shell = unsafe { windows::Win32::UI::WindowsAndMessaging::GetShellWindow() };
        if !shell.0.is_null() {
            let h = shell.0 as isize;
            assert!(!is_ours(h));
            assert!(prepare(h).is_err());
            assert!(!place(h, Rect::new(0, 0, 10, 10)));
            assert!(!place_small(h, Rect::new(0, 0, 10, 10)));
            assert!(!prepare_small(h));
        }
        assert!(!is_ours(0));
    }
}
