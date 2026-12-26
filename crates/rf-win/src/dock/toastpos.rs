//! Windows' notification banners sit right above the dock, not a hand's width above it.
//!
//! WHY: Windows places its banner
//! (ShellExperienceHost's window of class `Windows.UI.Core.CoreWindow`, "New notification") above ITS taskbar, with a margin of its
//! own: measured on a real PC, the window's bottom edge stood 56 px above the work area's (the taskbar's place, which the dock
//! takes), so the banner floated 71 px over the dock. Windows has no setting for it.
//!
//! WHAT IS DONE. While the dock runs, a WinEvent hook hears a window of that class being shown or moved. A banner (no wider than
//! `MAX_W`, no taller than `MAX_H`: the notification centre and the calendar are bigger) whose bottom edge is a little above the
//! work area's bottom (between 1 and `MAX_LIFT` px) is moved down to it with `SetWindowPos`, without size, order or activation
//! changes. Its window carries a transparent shadow margin, so the banner then stands about 15 px above the dock, as on Windows' own
//! taskbar. Tried by hand with a test banner: moved by 56 px, it stood just above the dock. Nothing is done while
//! the work area is the whole screen (the dock reserves no space: the banner would cover it).
//!
//! A BANNER THAT HANGS BELOW (an Adobe Creative Cloud banner whose top stood 9 px above the
//! dock's band and whose rest was under the dock and off the screen). The banner's window opens as a sliver
//! and grows downward to its height. Moved while it was a sliver, its bottom was put on the work area's bottom, and what it grew
//! by afterwards hung below: the rule only ever moved a banner DOWN. Now a window lower than `MIN_H` is left alone (it is still
//! opening), and a banner whose bottom is below the work area's while its top is above it is moved UP to stand on it.
//!
//! A CLICK WITH NO EXPLORER. The banner went and nothing else happened: with rustyfiles as the shell nobody lets the clicked banner's
//! program come to the front, and Windows only flashes its window. So the click is noted here ([`take_click`]) and `attention.rs`, which
//! hears the flash, brings that window forward.

use std::sync::atomic::{AtomicIsize, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

// (this fork's own, on lines of their own: the merge with upstream then goes by itself)
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_LBUTTON, VK_RBUTTON};
use windows::Win32::UI::WindowsAndMessaging::{GetCursorPos, IsWindowVisible, KillTimer, SetTimer};

use windows::Win32::Foundation::{HWND, POINT, RECT};
use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow};
use windows::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook};
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, EVENT_OBJECT_LOCATIONCHANGE, EVENT_OBJECT_SHOW, GWL_EXSTYLE, GWL_STYLE, GetClassNameW, GetMessageW, GetWindowLongW, GetWindowRect, MSG,
    SWP_NOACTIVATE, SWP_NOSIZE, SWP_NOZORDER, SetWindowPos, TranslateMessage, WINEVENT_OUTOFCONTEXT, WS_CHILD, WS_EX_NOACTIVATE, WS_EX_TOPMOST,
};

/// A banner is narrower and lower than this (physical px); the notification centre is not.
const MAX_W: i32 = 700;
const MAX_H: i32 = 900;
/// How far above the work area's bottom a banner may stand and still be moved (Windows' own margin was 56 px at 100 %).
const MAX_LIFT: i32 = 160;
/// A banner's window is at least this high (the lowest measured was 152 px); lower, it is still opening.
const MIN_H: i32 = 48;
/// The banner's x, in its top right corner, with the window's shadow margin (px at 100 %).
const CLOSE_BOX: i32 = 64;
/// How long after a click a window that asks for the front is taken for the clicked banner's program.
const CLICK_COUNTS: Duration = Duration::from_secs(3);

/// The banner whose clicks are looked for (0: none).
static BANNER: AtomicIsize = AtomicIsize::new(0);
static CLICKED: Mutex<Option<Instant>> = Mutex::new(None);

/// Whether a click at (`x`, `y`) is on the banner at `win` and not on its x.
fn on_body(win: RECT, dpi: u32, x: i32, y: i32) -> bool {
    let close = CLOSE_BOX * dpi as i32 / 96;
    (win.left..win.right).contains(&x) && (win.top..win.bottom).contains(&y) && !(x >= win.right - close && y < win.top + close)
}

/// Whether a banner was clicked a moment ago. One click is one answer: the next call says no.
pub fn take_click() -> bool {
    CLICKED.lock().unwrap_or_else(|p| p.into_inner()).take().is_some_and(|t| t.elapsed() < CLICK_COUNTS)
}

/// Looks for a click while the banner is up, at a steady rate (a mouse hook would hold up the pointer of a game in front).
unsafe extern "system" fn look_for_click(_hwnd: HWND, _msg: u32, timer: usize, _time: u32) {
    let banner = HWND(BANNER.load(Ordering::Relaxed) as *mut _);
    let (mut win, mut p) = (RECT::default(), POINT::default());
    unsafe {
        if !IsWindowVisible(banner).as_bool() || crate::tasklist::cloaked(banner) || GetWindowRect(banner, &mut win).is_err() {
            let _ = KillTimer(None, timer);
            BANNER.store(0, Ordering::Relaxed);
            return;
        }
        // (not only "down now": a tap on a touchpad is over between two looks; both buttons, as they may be swapped)
        let pressed = GetAsyncKeyState(VK_LBUTTON.0 as i32) != 0 || GetAsyncKeyState(VK_RBUTTON.0 as i32) != 0;
        if pressed && GetCursorPos(&mut p).is_ok() && on_body(win, GetDpiForWindow(banner), p.x, p.y) {
            let before = CLICKED.lock().unwrap_or_else(|p| p.into_inner()).replace(Instant::now());
            if before.is_none_or(|t| t.elapsed() > CLICK_COUNTS) {
                // (a warning, so that the log has it: without a "brought forward" after it, the program never asked for the front)
                log::warn!("dock: a notification banner was clicked");
            }
        }
    }
}

/// Starts looking for clicks on a banner, only where nobody else brings its program forward (Explorer does).
fn watch_clicks(hwnd: HWND) {
    if BANNER.load(Ordering::Relaxed) == 0 && crate::shellhost::mode::detect() != crate::shellhost::ShellMode::Shell {
        return;
    }
    if BANNER.swap(hwnd.0 as isize, Ordering::Relaxed) == 0 {
        unsafe { SetTimer(None, 0, 30, Some(look_for_click)) };
    }
}

/// How far a banner window at `win` is moved for a work area that ends at `work_bottom` on a screen that ends at `screen_bottom`:
/// down (more than 0) when it stands a little above the work area's bottom, up (less than 0) when it hangs below it; 0: it is left
/// alone (not a banner, still opening, already in place, or no reserved band to stand on).
pub fn lift_for(win: RECT, work_bottom: i32, screen_bottom: i32) -> i32 {
    let (w, h) = (win.right - win.left, win.bottom - win.top);
    if work_bottom >= screen_bottom || w <= 0 || h < MIN_H || w > MAX_W || h > MAX_H {
        return 0;
    }
    let gap = work_bottom - win.bottom;
    if (1..=MAX_LIFT).contains(&gap) || (gap < 0 && win.top < work_bottom) { gap } else { 0 }
}

fn is_core_window(hwnd: HWND) -> bool {
    let mut buf = [0u16; 64];
    let n = unsafe { GetClassNameW(hwnd, &mut buf) } as usize;
    String::from_utf16_lossy(&buf[..n]) == "Windows.UI.Core.CoreWindow"
}

/// Whether the window belongs to ShellExperienceHost (the banners' host; the class alone is shared by every Store app).
fn is_shell_experience(hwnd: HWND) -> bool {
    let mut pid = 0u32;
    unsafe { windows::Win32::UI::WindowsAndMessaging::GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    static KNOWN: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    if pid != 0 && KNOWN.load(std::sync::atomic::Ordering::Relaxed) == pid {
        return true;
    }
    let yes = crate::tasklist::process_exe_path(pid).and_then(|p| p.file_name().map(|n| n.to_string_lossy().eq_ignore_ascii_case("ShellExperienceHost.exe"))).unwrap_or(false);
    if yes {
        KNOWN.store(pid, std::sync::atomic::Ordering::Relaxed);
    }
    yes
}

/// Whether a `ShellExperienceHost` `CoreWindow` has the window styles of a floating toast notification banner rather than an
/// interactive dialog such as Bluetooth / Add a device (`DevicesFlowUI`, issue 1911).
///
/// Toast banners are top-level (`!WS_CHILD`) non-activating topmost overlays (`WS_EX_NOACTIVATE | WS_EX_TOPMOST`), independent of
/// Windows display language. Interactive modals like `DevicesFlowUI` (initially `WS_POPUP` with `WS_EX_NOREDIRECTIONBITMAP` only,
/// then `WS_CHILD` inside `ApplicationFrameWindow`) lack those flags and must not be repositioned away from their modal frame.
pub fn is_toast_styles(style: u32, ex_style: u32) -> bool {
    let required_ex = WS_EX_NOACTIVATE.0 | WS_EX_TOPMOST.0;
    (style & WS_CHILD.0) == 0 && (ex_style & required_ex) == required_ex
}

fn place(hwnd: HWND) {
    if !is_core_window(hwnd) {
        return;
    }
    let style = unsafe { GetWindowLongW(hwnd, GWL_STYLE) } as u32;
    let ex_style = unsafe { GetWindowLongW(hwnd, GWL_EXSTYLE) } as u32;
    if !is_toast_styles(style, ex_style) || !is_shell_experience(hwnd) {
        return;
    }
    watch_clicks(hwnd);
    let mut win = RECT::default();
    if unsafe { GetWindowRect(hwnd, &mut win) }.is_err() {
        return;
    }
    let mon = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
    let mut info = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
    if !unsafe { GetMonitorInfoW(mon, &mut info) }.as_bool() {
        return;
    }
    let dy = lift_for(win, info.rcWork.bottom, info.rcMonitor.bottom);
    if dy != 0 {
        // (its own move comes back as a location change, which then finds it in place)
        let _ = unsafe { SetWindowPos(hwnd, None, win.left, win.top + dy, 0, 0, SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE) };
        log::debug!("dock: Windows' notification banner moved {} px {}, to stand above the dock", dy.abs(), if dy > 0 { "down" } else { "up" });
    }
}

unsafe extern "system" fn on_event(_h: HWINEVENTHOOK, _event: u32, hwnd: HWND, id_object: i32, id_child: i32, _thread: u32, _time: u32) {
    // whole windows only (the caret and the pointer move all the time)
    if id_object == 0 && id_child == 0 && !hwnd.is_invalid() {
        place(hwnd);
    }
}

/// Starts keeping Windows' banners above the dock, for the life of the process (once; later calls do nothing).
pub fn start() {
    static STARTED: OnceLock<()> = OnceLock::new();
    if STARTED.set(()).is_err() {
        return;
    }
    let spawned = std::thread::Builder::new().name("rf-dock-toasts".into()).spawn(|| unsafe {
        let a = SetWinEventHook(EVENT_OBJECT_SHOW, EVENT_OBJECT_SHOW, None, Some(on_event), 0, 0, WINEVENT_OUTOFCONTEXT);
        let b = SetWinEventHook(EVENT_OBJECT_LOCATIONCHANGE, EVENT_OBJECT_LOCATIONCHANGE, None, Some(on_event), 0, 0, WINEVENT_OUTOFCONTEXT);
        if a.is_invalid() && b.is_invalid() {
            log::warn!("dock: cannot watch Windows' notification banners");
            return;
        }
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    });
    if let Err(e) = spawned {
        log::warn!("dock: cannot watch Windows' notification banners: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(l: i32, t: i32, rr: i32, b: i32) -> RECT {
        RECT { left: l, top: t, right: rr, bottom: b }
    }

    #[test]
    fn a_click_on_the_banner_counts_and_one_on_its_x_or_beside_it_does_not() {
        let win = r(2164, 1240, 2560, 1392);
        assert!(on_body(win, 96, 2300, 1300));
        assert!(!on_body(win, 96, 2540, 1260), "the x");
        assert!(!on_body(win, 144, 2480, 1320), "the x at 150 %");
        assert!(!on_body(win, 96, 2100, 1300), "beside it");
        assert!(!on_body(win, 96, 2300, 1392), "below it");
    }

    #[test]
    fn a_banner_above_the_reserved_band_comes_down_to_it() {
        // measured on a real PC: the banner's window 2164,1184 - 2560,1336, the work area ending at 1392 on a 1440 screen
        assert_eq!(lift_for(r(2164, 1184, 2560, 1336), 1392, 1440), 56);
        assert_eq!(lift_for(r(2164, 1240, 2560, 1392), 1392, 1440), 0, "already in place: its own move is not moved again");
        assert_eq!(lift_for(r(2164, 1184, 2560, 1336), 1440, 1440), 0, "no reserved band: the banner would cover the dock");
        assert_eq!(lift_for(r(1900, 300, 2560, 1380), 1392, 1440), 0, "the notification centre is no banner");
        assert_eq!(lift_for(r(2164, 600, 2560, 900), 1392, 1440), 0, "far above: not a banner Windows put there");
    }

    /// A real banner: the banner's top 9 px above the dock's band, the rest under the dock and off the screen.
    #[test]
    fn a_banner_that_hangs_below_the_work_area_comes_up_to_it() {
        // its window while it opens: a sliver, which is not moved (moving it is what left the grown banner hanging)
        assert_eq!(lift_for(r(2164, 1327, 2560, 1336), 1392, 1440), 0, "9 px high: still opening");
        // grown downward from where the sliver had been put: 250 px from 1383
        assert_eq!(lift_for(r(2164, 1383, 2560, 1633), 1392, 1440), -241, "back up, to stand on the work area's bottom");
        assert_eq!(lift_for(r(2164, 1142, 2560, 1392), 1392, 1440), 0, "and then it is in place");
        assert_eq!(lift_for(r(2164, 1300, 2560, 1420), 1392, 1440), -28, "hanging into the dock's band only");
        assert_eq!(lift_for(r(2164, 1400, 2560, 1500), 1392, 1440), 0, "wholly in the band and below: nothing Windows shows as a banner");
        assert_eq!(lift_for(r(2164, 1383, 2560, 1633), 1440, 1440), 0, "no reserved band: left alone, as before");
    }

    #[test]
    fn only_non_activating_topmost_top_level_core_windows_are_treated_as_toasts() {
        // Measured live on Windows 10 for ShellExperienceHost's DevicesFlowUI ("Add Bluetooth or other device", issue 1911):
        // initially WS_POPUP with WS_EX_NOREDIRECTIONBITMAP only, then WS_CHILD inside ApplicationFrameWindow.
        assert!(!is_toast_styles(0x9400_0000, 0x0020_0000), "unparented DevicesFlowUI modal must be ignored");
        assert!(!is_toast_styles(0x5400_0000, 0x0028_0000), "parented DevicesFlowUI child CoreWindow must be ignored");
        assert!(!is_toast_styles(0x9400_0000, WS_EX_TOPMOST.0), "activating topmost flyouts must be ignored");
        assert!(!is_toast_styles(0x9400_0000 | WS_CHILD.0, WS_EX_NOACTIVATE.0 | WS_EX_TOPMOST.0), "child windows must be ignored");
        // Floating Windows toast banner: top-level WS_POPUP + WS_EX_NOACTIVATE | WS_EX_TOPMOST (plus WS_EX_TOOLWINDOW / NOREDIRECTIONBITMAP).
        assert!(is_toast_styles(0x9400_0000, 0x0820_0088));
    }
}
