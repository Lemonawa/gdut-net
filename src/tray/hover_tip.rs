//! Windows tracking tooltip: stays open and updates in place while the icon is hovered.

use anyhow::{ensure, Result};
use windows::core::{PCWSTR, PWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MonitorFromRect, MONITORINFO, MONITOR_DEFAULTTONEAREST,
};
use windows::Win32::UI::Controls::{
    InitCommonControlsEx, ICC_WIN95_CLASSES, INITCOMMONCONTROLSEX, TOOLTIPS_CLASSW, TTF_ABSOLUTE,
    TTF_IDISHWND, TTF_TRACK, TTM_ADDTOOLW, TTM_SETMAXTIPWIDTH, TTM_TRACKACTIVATE,
    TTM_TRACKPOSITION, TTM_UPDATE, TTM_UPDATETIPTEXTW, TTS_ALWAYSTIP, TTS_NOANIMATE, TTS_NOFADE,
    TTS_NOPREFIX, TTTOOLINFOW,
};
use windows::Win32::UI::HiDpi::{
    SetThreadDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, GetAncestor, GetClassNameW, GetPhysicalCursorPos,
    GetWindowRect, SendMessageW, SetWindowPos, WindowFromPhysicalPoint, GA_ROOT, SWP_NOACTIVATE,
    SWP_NOSIZE, SWP_NOZORDER, WINDOW_STYLE, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
    WS_POPUP,
};

pub(super) fn use_physical_screen_coords() {
    // Explorer reports the icon in physical screen pixels. Set this before creating
    // either Win32 window so the tooltip anchors correctly on a scaled taskbar.
    unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
}

pub(super) struct HoverTip {
    hwnd: HWND,
    owner: HWND,
    anchor: Option<RECT>,
    text: Vec<u16>,
}

impl HoverTip {
    pub fn new(owner: HWND) -> Result<Self> {
        let controls = INITCOMMONCONTROLSEX {
            dwSize: size_of::<INITCOMMONCONTROLSEX>() as u32,
            dwICC: ICC_WIN95_CLASSES,
        };
        ensure!(
            unsafe { InitCommonControlsEx(&controls) }.as_bool(),
            "Failed to initialize Windows tooltip controls"
        );
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
                TOOLTIPS_CLASSW,
                PCWSTR::null(),
                WS_POPUP | WINDOW_STYLE(TTS_ALWAYSTIP | TTS_NOPREFIX | TTS_NOANIMATE | TTS_NOFADE),
                0,
                0,
                0,
                0,
                Some(owner),
                None,
                None,
                None,
            )
        }?;
        let mut tip = Self {
            hwnd,
            owner,
            anchor: None,
            text: crate::win32::wide("GDUT Net"),
        };
        let tool = tip.tool();
        unsafe {
            // Enable multiline layout, including explicit newlines in the text.
            SendMessageW(hwnd, TTM_SETMAXTIPWIDTH, None, Some(LPARAM(480)));
        }
        ensure!(
            tip.send_tool(TTM_ADDTOOLW, 0, &tool) != 0,
            "Failed to register Windows tracking tooltip"
        );
        Ok(tip)
    }

    fn tool(&mut self) -> TTTOOLINFOW {
        TTTOOLINFOW {
            // TTTOOLINFOW_V2_SIZE also works without a Common Controls v6 manifest.
            cbSize: std::mem::offset_of!(TTTOOLINFOW, lpReserved) as u32,
            uFlags: TTF_IDISHWND | TTF_TRACK | TTF_ABSOLUTE,
            hwnd: self.owner,
            uId: self.owner.0 as usize,
            lpszText: PWSTR(self.text.as_mut_ptr()),
            ..Default::default()
        }
    }

    fn send_tool(&self, message: u32, value: usize, tool: &TTTOOLINFOW) -> isize {
        unsafe {
            SendMessageW(
                self.hwnd,
                message,
                Some(WPARAM(value)),
                Some(LPARAM(tool as *const TTTOOLINFOW as isize)),
            )
            .0
        }
    }

    pub fn show(&mut self, anchor: RECT, text: &str) {
        let changed = !self.text.iter().copied().eq(text.encode_utf16().chain([0]));
        if changed {
            let _previous = std::mem::replace(&mut self.text, crate::win32::wide(text));
            let tool = self.tool();
            self.send_tool(TTM_UPDATETIPTEXTW, 0, &tool);
            if self.anchor.is_some() {
                unsafe { SendMessageW(self.hwnd, TTM_UPDATE, None, None) };
            }
        }
        if self.anchor == Some(anchor) && !changed {
            return;
        }
        if self.anchor.is_none() {
            let coords = (anchor.left as u16 as u32) | ((anchor.top as u16 as u32) << 16);
            unsafe {
                SendMessageW(
                    self.hwnd,
                    TTM_TRACKPOSITION,
                    None,
                    Some(LPARAM(coords as isize)),
                );
            }
            let tool = self.tool();
            self.send_tool(TTM_TRACKACTIVATE, 1, &tool);
        }
        self.anchor = Some(anchor);
        self.place(anchor);
    }

    fn place(&self, anchor: RECT) {
        let mut monitor = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        let mut rect = RECT::default();
        unsafe {
            let display = MonitorFromRect(&anchor, MONITOR_DEFAULTTONEAREST);
            if !GetMonitorInfoW(display, &mut monitor).as_bool()
                || GetWindowRect(self.hwnd, &mut rect).is_err()
            {
                return;
            }
            let work = monitor.rcWork;
            let width = rect.right - rect.left;
            let height = rect.bottom - rect.top;
            let x = (anchor.right - width).clamp(work.left, (work.right - width).max(work.left));
            let above = anchor.top - height - 4;
            let y = if above >= work.top {
                above
            } else {
                anchor.bottom + 4
            }
            .clamp(work.top, (work.bottom - height).max(work.top));
            let _ = SetWindowPos(
                self.hwnd,
                None,
                x,
                y,
                0,
                0,
                SWP_NOACTIVATE | SWP_NOSIZE | SWP_NOZORDER,
            );
        }
    }

    pub fn hide(&mut self) {
        if self.anchor.take().is_some() {
            let tool = self.tool();
            self.send_tool(TTM_TRACKACTIVATE, 0, &tool);
        }
    }
}

impl Drop for HoverTip {
    fn drop(&mut self) {
        let _ = unsafe { DestroyWindow(self.hwnd) };
    }
}

pub(super) fn anchor_if_hovered(tray: &tray_icon::TrayIcon) -> Option<RECT> {
    let mut cursor = POINT::default();
    unsafe { GetPhysicalCursorPos(&mut cursor) }.ok()?;
    // Explorer can return the last rectangle of an icon in a closed overflow
    // panel. Require the cursor to actually be over a notification surface.
    if !matches!(
        root_class_at(cursor).as_str(),
        "Shell_TrayWnd"
            | "Shell_SecondaryTrayWnd"
            | "NotifyIconOverflowWindow"
            | "TopLevelWindowForOverflowXamlIsland"
    ) {
        return None;
    }
    let rect = tray.rect()?;
    let left = rect.position.x as i32;
    let top = rect.position.y as i32;
    let right = left + rect.size.width as i32;
    let bottom = top + rect.size.height as i32;
    ((left..right).contains(&cursor.x) && (top..bottom).contains(&cursor.y)).then_some(RECT {
        left,
        top,
        right,
        bottom,
    })
}

fn root_class_at(cursor: POINT) -> String {
    let mut name = [0_u16; 64];
    let length = unsafe {
        let window = WindowFromPhysicalPoint(cursor);
        GetClassNameW(GetAncestor(window, GA_ROOT), &mut name)
    };
    String::from_utf16_lossy(&name[..length.max(0) as usize])
}
