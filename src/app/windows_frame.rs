use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use std::{mem::size_of, ptr::null_mut};
use windows_sys::{
    Wdk::System::SystemServices::RtlGetVersion,
    Win32::{
        Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM},
        System::SystemInformation::OSVERSIONINFOW,
        UI::{
            HiDpi::{GetDpiForWindow, GetSystemMetricsForDpi},
            Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass},
            WindowsAndMessaging::{
                GWL_STYLE, GetWindowInfo, GetWindowLongW, GetWindowRect, HTBOTTOM, HTBOTTOMLEFT,
                HTBOTTOMRIGHT, HTLEFT, HTRIGHT, HTTOP, HTTOPLEFT, HTTOPRIGHT, PostMessageW,
                SM_CXPADDEDBORDER, SM_CXSIZEFRAME, SM_CYSIZEFRAME, SWP_FRAMECHANGED,
                SWP_NOACTIVATE, SWP_NOZORDER, SetWindowPos, WINDOWINFO, WM_APP, WM_NCCALCSIZE,
                WM_NCDESTROY, WM_NCHITTEST, WS_MAXIMIZE, WS_MINIMIZE, WS_THICKFRAME,
            },
        },
    },
};

const REFRESH_FRAME: u32 = WM_APP + 1;
const FRAME_SUBCLASS: usize = 1;

pub(super) fn extend_client_area(window: &gpui::Window) {
    let mut version = OSVERSIONINFOW {
        dwOSVersionInfoSize: size_of::<OSVERSIONINFOW>() as u32,
        ..Default::default()
    };
    // GPUI uses acrylic starting at build 17763. Windows 11 uses a different window frame.
    if unsafe { RtlGetVersion(&mut version) } != 0
        || version.dwMajorVersion != 10
        || !(17763..22000).contains(&version.dwBuildNumber)
    {
        return;
    }

    let Ok(handle) = HasWindowHandle::window_handle(window) else {
        return;
    };
    let RawWindowHandle::Win32(handle) = handle.as_raw() else {
        return;
    };
    let hwnd = handle.hwnd.get() as HWND;

    // Post the refresh so resize callbacks run after GPUI has finished creating the window.
    unsafe {
        if SetWindowSubclass(hwnd, Some(frame_proc), FRAME_SUBCLASS, 0) != 0
            && PostMessageW(hwnd, REFRESH_FRAME, 0, 0) == 0
        {
            RemoveWindowSubclass(hwnd, Some(frame_proc), FRAME_SUBCLASS);
        }
    }
}

unsafe extern "system" fn frame_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    subclass_id: usize,
    _data: usize,
) -> LRESULT {
    match message {
        REFRESH_FRAME => {
            if is_restored_resizable(hwnd) && !refresh_frame(hwnd) {
                unsafe { RemoveWindowSubclass(hwnd, Some(frame_proc), subclass_id) };
            }
            return 0;
        }
        WM_NCDESTROY => {
            unsafe { RemoveWindowSubclass(hwnd, Some(frame_proc), subclass_id) };
        }
        WM_NCCALCSIZE | WM_NCHITTEST if is_restored_resizable(hwnd) => {
            if message == WM_NCCALCSIZE && wparam != 0 {
                // The proposed window bounds become the client bounds, covering the acrylic frame.
                return 0;
            }
            if message == WM_NCHITTEST
                && let Some(edge) = resize_edge(hwnd, lparam)
            {
                return edge;
            }
        }
        _ => {}
    }
    unsafe { DefSubclassProc(hwnd, message, wparam, lparam) }
}

fn is_restored_resizable(hwnd: HWND) -> bool {
    let style = unsafe { GetWindowLongW(hwnd, GWL_STYLE) } as u32;
    // Keep GPUI's native insets when maximized. GPUI removes WS_THICKFRAME in fullscreen.
    style & WS_THICKFRAME != 0 && style & (WS_MAXIMIZE | WS_MINIMIZE) == 0
}

fn refresh_frame(hwnd: HWND) -> bool {
    let mut info = WINDOWINFO {
        cbSize: size_of::<WINDOWINFO>() as u32,
        ..Default::default()
    };
    if unsafe { GetWindowInfo(hwnd, &mut info) } == 0 {
        return false;
    }
    // GPUI has already sized and positioned the client area. Keep those bounds so
    // the viewport (which is saved at exit) does not grow on each launch.
    let client = info.rcClient;
    unsafe {
        SetWindowPos(
            hwnd,
            null_mut(),
            client.left,
            client.top,
            client.right - client.left,
            client.bottom - client.top,
            SWP_FRAMECHANGED | SWP_NOACTIVATE | SWP_NOZORDER,
        ) != 0
    }
}

fn resize_edge(hwnd: HWND, position: LPARAM) -> Option<LRESULT> {
    let mut bounds = RECT::default();
    if unsafe { GetWindowRect(hwnd, &mut bounds) } == 0 {
        return None;
    }
    let x = position as i16 as i32;
    let y = (position >> 16) as i16 as i32;
    if !(bounds.left..bounds.right).contains(&x) || !(bounds.top..bounds.bottom).contains(&y) {
        return None;
    }

    let dpi = unsafe { GetDpiForWindow(hwnd) };
    let padding = unsafe { GetSystemMetricsForDpi(SM_CXPADDEDBORDER, dpi) };
    let frame_x = unsafe { GetSystemMetricsForDpi(SM_CXSIZEFRAME, dpi) } + padding;
    let frame_y = unsafe { GetSystemMetricsForDpi(SM_CYSIZEFRAME, dpi) } + padding;
    let left = x < bounds.left + frame_x;
    let right = x >= bounds.right - frame_x;
    let top = y < bounds.top + frame_y;
    let bottom = y >= bounds.bottom - frame_y;

    Some(match (left, right, top, bottom) {
        (true, _, true, _) => HTTOPLEFT,
        (_, true, true, _) => HTTOPRIGHT,
        (true, _, _, true) => HTBOTTOMLEFT,
        (_, true, _, true) => HTBOTTOMRIGHT,
        (true, _, _, _) => HTLEFT,
        (_, true, _, _) => HTRIGHT,
        (_, _, true, _) => HTTOP,
        (_, _, _, true) => HTBOTTOM,
        _ => return None,
    } as LRESULT)
}
