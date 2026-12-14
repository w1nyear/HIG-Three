#![windows_subsystem = "windows"]

mod hid;
mod window_drag;

use std::cell::RefCell;
use std::fs::OpenOptions;
use std::io::Write;
use std::time::{Duration, Instant};
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{
    SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::UI::Input::{RegisterRawInputDevices, RAWINPUTDEVICE, RIDEV_INPUTSINK};
use windows::Win32::UI::Shell::{IsUserAnAdmin, ShellExecuteW};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DispatchMessageW, GetMessageW, RegisterClassW,
    TranslateMessage, MSG, SW_SHOWNORMAL, WM_INPUT, WNDCLASSW, WS_OVERLAPPED,
};

use crate::hid::parse_touchpad_input;
use crate::window_drag::DragSession;

struct DragState {
    session: Option<DragSession>,
    last_3finger_packet: Instant,
    frame_expected_count: u32,
    frame_contacts: Vec<crate::hid::Contact>,
}

thread_local! {
    static STATE: RefCell<DragState> = RefCell::new(DragState {
        session: None,
        last_3finger_packet: Instant::now(),
        frame_expected_count: 0,
        frame_contacts: Vec::new(),
    });
}

pub fn log_msg(msg: &str) {
    let mut path = std::env::temp_dir();
    path.push("HIG-Three.log");
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(f, "{msg}");
    }
}

fn is_triangle_formation(contacts: &[crate::hid::Contact], x_range: i32, y_range: i32) -> bool {
    if contacts.len() != 3 {
        return false;
    }
    let mut sorted = [contacts[0], contacts[1], contacts[2]];
    // Sort by Y descending: sorted[0] is the bottom-most finger (thumb)
    sorted.sort_by(|a, b| b.y.cmp(&a.y));
    let bottom = sorted[0];
    let (top_left, top_right) = if sorted[1].x <= sorted[2].x {
        (sorted[1], sorted[2])
    } else {
        (sorted[2], sorted[1])
    };

    let min_y_gap = (y_range as f64 * 0.03) as i32;
    let min_x_gap = (x_range as f64 * 0.03) as i32;

    let thumb_below = bottom.y - top_left.y.max(top_right.y) >= min_y_gap;
    let top_spread = top_right.x - top_left.x >= min_x_gap;
    thumb_below && top_spread
}

unsafe fn ensure_elevated() -> bool {
    if IsUserAnAdmin().as_bool() {
        return true;
    }
    if let Ok(exe) = std::env::current_exe() {
        let mut wide: Vec<u16> = exe.as_os_str().to_string_lossy().encode_utf16().collect();
        wide.push(0);
        let res = ShellExecuteW(
            None,
            w!("runas"),
            PCWSTR(wide.as_ptr()),
            None,
            None,
            SW_SHOWNORMAL,
        );
        // If ShellExecuteW > 32, elevated instance was launched; exit this non-elevated one.
        if res.0 as isize > 32 {
            return false;
        }
    }
    true
}

fn main() {
    unsafe {
        if !ensure_elevated() {
            return;
        }
    }
    log_msg("=== Starting HIG-Three ===");
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);

        let hinstance = GetModuleHandleW(None).expect("Failed to get module handle");
        let class_name = w!("HIGThreeHiddenWindow");

        let wc = WNDCLASSW {
            lpfnWndProc: Some(wnd_proc),
            hInstance: hinstance.into(),
            lpszClassName: class_name,
            ..Default::default()
        };

        if RegisterClassW(&wc) == 0 {
            log_msg("RegisterClassW failed");
            return;
        }

        let hwnd = CreateWindowExW(
            Default::default(),
            class_name,
            w!("HIG-Three"),
            WS_OVERLAPPED,
            0,
            0,
            0,
            0,
            None,
            None,
            hinstance,
            None,
        )
        .expect("Failed to create hidden window");

        // Register for Precision Touchpad Raw Input in the background
        let rid = RAWINPUTDEVICE {
            usUsagePage: 0x0D, // HID_USAGE_PAGE_DIGITIZER
            usUsage: 0x05,     // HID_USAGE_DIGITIZER_TOUCH_PAD
            dwFlags: RIDEV_INPUTSINK,
            hwndTarget: hwnd,
        };

        if let Err(e) =
            RegisterRawInputDevices(&[rid], std::mem::size_of::<RAWINPUTDEVICE>() as u32)
        {
            log_msg(&format!("RegisterRawInputDevices failed: {e:?}"));
            return;
        }
        log_msg("RegisterRawInputDevices succeeded, entering message loop");

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_INPUT {
        if let Some(report) = parse_touchpad_input(lparam.0) {
            STATE.with(|cell| {
                let mut st = cell.borrow_mut();
                let now = Instant::now();

                if st.session.is_some()
                    && now.duration_since(st.last_3finger_packet) > Duration::from_millis(200)
                {
                    log_msg("END DRAG: timeout");
                    st.session = None;
                    st.frame_expected_count = 0;
                }

                // Update frame expected count if this packet is the start of a HID frame
                if report.contact_count > 0 {
                    st.frame_expected_count = report.contact_count;
                    st.frame_contacts.clear();
                }
                st.frame_contacts.extend_from_slice(&report.contacts);

                if st.frame_expected_count == 3 {
                    st.last_3finger_packet = now;
                    if st.frame_contacts.len() >= 3 {
                        let frame3 = [
                            st.frame_contacts[0],
                            st.frame_contacts[1],
                            st.frame_contacts[2],
                        ];
                        if let Some(ref mut session) = st.session {
                            if !session.update(&frame3) {
                                st.session = None;
                            }
                        } else if is_triangle_formation(
                            &frame3,
                            report.x_range,
                            report.y_range,
                        ) {
                            st.session = DragSession::start_under_cursor(
                                &frame3,
                                report.x_range,
                                report.y_range,
                            );
                        }
                    }
                } else if report.contact_count > 0 && st.session.is_some() {
                    log_msg(&format!("END DRAG: count={}", report.contact_count));
                    st.session = None;
                }
            });
        }
        return LRESULT(0);
    }

    DefWindowProcW(hwnd, msg, wparam, lparam)
}
