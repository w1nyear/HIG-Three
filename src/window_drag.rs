use std::collections::HashMap;
use windows::Win32::Foundation::{HWND, POINT, RECT};
use windows::Win32::UI::WindowsAndMessaging::{
    GetAncestor, GetClassNameW, GetCursorPos, GetSystemMetrics, GetWindowRect, GetWindowTextW,
    IsIconic, IsWindowVisible, IsZoomed, SetForegroundWindow, SetWindowPos, WindowFromPoint,
    GA_ROOT, HWND_NOTOPMOST, HWND_TOPMOST, SM_CXSCREEN, SM_CYSCREEN, SWP_NOACTIVATE, SWP_NOMOVE,
    SWP_NOSIZE, SWP_NOZORDER,
};

use crate::hid::Contact;

const DRAG_SENSITIVITY: f64 = 1.3;

pub struct DragSession {
    target_hwnd: HWND,
    start_rect: RECT,
    acc_dx: f64,
    acc_dy: f64,
    x_range: i32,
    y_range: i32,
    prev_contacts: HashMap<u32, (i32, i32)>,
    last_applied_dx: i32,
    last_applied_dy: i32,
}

impl DragSession {
    /// Starts a new drag session for the window currently under the mouse cursor.
    pub unsafe fn start_under_cursor(
        contacts: &[Contact],
        x_range: i32,
        y_range: i32,
    ) -> Option<Self> {
        let mut pt = POINT::default();
        if GetCursorPos(&mut pt).is_err() {
            return None;
        }

        let raw_hwnd = WindowFromPoint(pt);
        if raw_hwnd.0.is_null() {
            crate::log_msg("start_under_cursor: WindowFromPoint returned null");
            return None;
        }

        let target_hwnd = GetAncestor(raw_hwnd, GA_ROOT);
        if target_hwnd.0.is_null() {
            crate::log_msg("start_under_cursor: target_hwnd is null");
            return None;
        }

        let class_name = get_class_name(target_hwnd);
        let title = get_window_title(target_hwnd);

        if !is_draggable_window(target_hwnd, &class_name) {
            crate::log_msg(&format!(
                "start_under_cursor: skipped non-draggable hwnd={:?}, class='{}', title='{}'",
                target_hwnd.0, class_name, title
            ));
            return None;
        }

        let mut start_rect = RECT::default();
        if GetWindowRect(target_hwnd, &mut start_rect).is_err() {
            crate::log_msg("start_under_cursor: GetWindowRect failed");
            return None;
        }

        let _ = SetWindowPos(
            target_hwnd,
            HWND_TOPMOST,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE,
        );
        let _ = SetWindowPos(
            target_hwnd,
            HWND_NOTOPMOST,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE,
        );
        let _ = SetForegroundWindow(target_hwnd);

        crate::log_msg(&format!(
            "START DRAG: hwnd={:?}, class='{}', title='{}', rect={:?}, cursor=({}, {}), contacts={}",
            target_hwnd.0,
            class_name,
            title,
            start_rect,
            pt.x,
            pt.y,
            contacts.len()
        ));

        let mut prev_contacts = HashMap::new();
        for c in contacts {
            prev_contacts.insert(c.id, (c.x, c.y));
        }

        Some(Self {
            target_hwnd,
            start_rect,
            acc_dx: 0.0,
            acc_dy: 0.0,
            x_range: x_range.max(1),
            y_range: y_range.max(1),
            prev_contacts,
            last_applied_dx: 0,
            last_applied_dy: 0,
        })
    }

    /// Updates the dragged window position using average delta of matching Contact IDs.
    /// Returns `false` if the window can no longer be moved (e.g. elevated window).
    pub unsafe fn update(&mut self, contacts: &[Contact]) -> bool {
        let mut sum_dx: f64 = 0.0;
        let mut sum_dy: f64 = 0.0;
        let mut matched: usize = 0;

        for c in contacts {
            if let Some(&(px, py)) = self.prev_contacts.get(&c.id) {
                let dx = (c.x - px) as f64;
                let dy = (c.y - py) as f64;
                // Guard against single-frame spurious jumps (> 25% of pad in one packet)
                if dx.abs() < (self.x_range as f64 * 0.25)
                    && dy.abs() < (self.y_range as f64 * 0.25)
                {
                    sum_dx += dx;
                    sum_dy += dy;
                    matched += 1;
                }
            }
            self.prev_contacts.insert(c.id, (c.x, c.y));
        }

        if matched == 0 {
            return true;
        }

        self.acc_dx += sum_dx / matched as f64;
        self.acc_dy += sum_dy / matched as f64;

        let screen_w = GetSystemMetrics(SM_CXSCREEN) as f64;
        let screen_h = GetSystemMetrics(SM_CYSCREEN) as f64;

        let dx_px = ((self.acc_dx / self.x_range as f64) * screen_w * DRAG_SENSITIVITY).round() as i32;
        let dy_px = ((self.acc_dy / self.y_range as f64) * screen_h * DRAG_SENSITIVITY).round() as i32;

        if dx_px == self.last_applied_dx && dy_px == self.last_applied_dy {
            return true;
        }
        self.last_applied_dx = dx_px;
        self.last_applied_dy = dy_px;

        let new_x = self.start_rect.left + dx_px;
        let new_y = self.start_rect.top + dy_px;

        if let Err(e) = SetWindowPos(
            self.target_hwnd,
            None,
            new_x,
            new_y,
            0,
            0,
            SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
        ) {
            crate::log_msg(&format!("SetWindowPos FAILED: {e:?}"));
            return false;
        }
        true
    }
}

unsafe fn get_class_name(hwnd: HWND) -> String {
    let mut buf = [0u16; 128];
    let len = GetClassNameW(hwnd, &mut buf);
    String::from_utf16_lossy(&buf[..len as usize])
}

unsafe fn get_window_title(hwnd: HWND) -> String {
    let mut buf = [0u16; 128];
    let len = GetWindowTextW(hwnd, &mut buf);
    String::from_utf16_lossy(&buf[..len as usize])
}

unsafe fn is_draggable_window(hwnd: HWND, class_name: &str) -> bool {
    if !IsWindowVisible(hwnd).as_bool() {
        return false;
    }
    if IsIconic(hwnd).as_bool() || IsZoomed(hwnd).as_bool() {
        return false;
    }

    !matches!(
        class_name,
        "Progman"
            | "WorkerW"
            | "Shell_TrayWnd"
            | "Shell_SecondaryTrayWnd"
            | "Windows.UI.Core.CoreWindow"
            | "MultitaskingViewFrame"
            | "ForegroundStaging"
            | "TaskListThumbnailWnd"
    )
}
